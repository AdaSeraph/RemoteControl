#!/usr/bin/env bash
# RemotoControl Pure-UDP Server One-Click Deployment Script (Ubuntu/Debian x86_64)
# Deploys:
#   1. hbbs      (ID / Rendezvous Signaling Server: TCP 21115, 21116, 21118 / UDP 21116)
#   2. udp-relay (Pure-UDP KCP Relay with HMAC-SHA256 auth: UDP 21117)
#
# Usage:
#   curl -fsSL <raw-url>/server/deploy_remoto_server.sh | sudo bash
#   # or with explicit options:
#   sudo bash deploy_remoto_server.sh --host <PUBLIC_IP_OR_DOMAIN> --key <CUSTOM_KEY>

set -euo pipefail

INSTALL_DIR="/opt/remoto-server"
REPO="AdaSeraph/RemoteControl"
RUSTDESK_SERVER_VER="1.1.14"
PUBLIC_HOST=""
CUSTOM_KEY=""
RELAY_PORT="21117"
ALLOW_LEGACY_KEY="false"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --host) PUBLIC_HOST="$2"; shift 2 ;;
    --key) CUSTOM_KEY="$2"; shift 2 ;;
    --relay-port) RELAY_PORT="$2"; shift 2 ;;
    --allow-legacy-key) ALLOW_LEGACY_KEY="true"; shift ;;
    *) echo "Unknown option: $1" >&2; exit 1 ;;
  esac
done

if [[ $EUID -ne 0 ]]; then
  echo "Please run as root (sudo bash $0)" >&2
  exit 1
fi

echo "==> [1/6] Installing prerequisites..."
apt-get update -qq
apt-get install -y -qq curl unzip ca-certificates jq >/dev/null

mkdir -p "${INSTALL_DIR}"
cd "${INSTALL_DIR}"

if [[ -z "${PUBLIC_HOST}" ]]; then
  PUBLIC_HOST="$(curl -4 -fsSL --max-time 5 https://api.ipify.org 2>/dev/null || hostname -I | awk '{print $1}')"
fi

echo "==> [2/6] Downloading hbbs (RustDesk signaling server v${RUSTDESK_SERVER_VER})..."
HBBS_URL="https://github.com/rustdesk/rustdesk-server/releases/download/${RUSTDESK_SERVER_VER}/rustdesk-server-linux-amd64.zip"
curl -fL "${HBBS_URL}" -o /tmp/rustdesk-server.zip
unzip -oq /tmp/rustdesk-server.zip -d /tmp/rustdesk-server-extract
install -m 0755 /tmp/rustdesk-server-extract/amd64/hbbs "${INSTALL_DIR}/hbbs"
rm -rf /tmp/rustdesk-server.zip /tmp/rustdesk-server-extract

echo "==> [3/6] Downloading udp-relay (RemotoControl pure-UDP relay)..."
LATEST_JSON="$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest")"
RELAY_URL="$(echo "${LATEST_JSON}" | jq -r '.assets[] | select(.name | test("^udp-relay-.*-linux-x64$")) | .browser_download_url' | head -n1)"
if [[ -z "${RELAY_URL}" || "${RELAY_URL}" == "null" ]]; then
  echo "ERROR: Could not find udp-relay-*-linux-x64 asset in latest release of ${REPO}." >&2
  echo "You can build it manually with: cargo build --release -p udp-relay --target x86_64-unknown-linux-musl" >&2
  exit 1
fi
curl -fL "${RELAY_URL}" -o "${INSTALL_DIR}/udp-relay"
chmod 0755 "${INSTALL_DIR}/udp-relay"

echo "==> [4/6] Configuring signaling keypair..."
if [[ -n "${CUSTOM_KEY}" ]]; then
  KEY_VALUE="${CUSTOM_KEY}"
  echo "${KEY_VALUE}" > "${INSTALL_DIR}/id_ed25519.pub"
else
  if [[ ! -f "${INSTALL_DIR}/id_ed25519.pub" ]]; then
    # Run hbbs briefly to generate Ed25519 keypair automatically
    timeout 3 "${INSTALL_DIR}/hbbs" -r "${PUBLIC_HOST}:${RELAY_PORT}" -k _ >/dev/null 2>&1 || true
  fi
  if [[ ! -f "${INSTALL_DIR}/id_ed25519.pub" ]]; then
    echo "ERROR: Failed to generate id_ed25519.pub" >&2
    exit 1
  fi
  KEY_VALUE="$(tr -d '\r\n' < "${INSTALL_DIR}/id_ed25519.pub")"
fi

echo "==> [5/6] Creating systemd services & tuning UDP kernel buffers..."
cat >/etc/sysctl.d/99-remoto-udp.conf <<'EOF'
net.core.rmem_max = 33554432
net.core.wmem_max = 33554432
net.core.rmem_default = 4194304
net.core.wmem_default = 4194304
EOF
sysctl -p /etc/sysctl.d/99-remoto-udp.conf >/dev/null 2>&1 || true

LEGACY_FLAG=""
if [[ "${ALLOW_LEGACY_KEY}" == "true" ]]; then
  LEGACY_FLAG=" --allow-legacy-key"
fi

ENV_FILE="${INSTALL_DIR}/udp-relay.env"
ESCAPED_KEY="${KEY_VALUE//\\/\\\\}"
ESCAPED_KEY="${ESCAPED_KEY//\"/\\\"}"
(
  umask 077
  printf 'UDP_RELAY_KEY="%s"\n' "${ESCAPED_KEY}" > "${ENV_FILE}"
)
chmod 0600 "${ENV_FILE}"
chown root:root "${ENV_FILE}"

cat >/etc/systemd/system/remoto-hbbs.service <<EOF
[Unit]
Description=RemotoControl Signaling Server (hbbs)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory=${INSTALL_DIR}
ExecStart=${INSTALL_DIR}/hbbs -r ${PUBLIC_HOST}:${RELAY_PORT} -k _
Restart=always
RestartSec=2
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
EOF

cat >/etc/systemd/system/remoto-udp-relay.service <<EOF
[Unit]
Description=RemotoControl Pure-UDP Relay (udp-relay)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory=${INSTALL_DIR}
EnvironmentFile=${ENV_FILE}
ExecStart=${INSTALL_DIR}/udp-relay --listen [::]:${RELAY_PORT} --idle 60${LEGACY_FLAG}
Restart=always
RestartSec=2
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
EOF

systemctl daemon-reload
systemctl enable --now remoto-hbbs.service remoto-udp-relay.service

echo "==> [6/6] Configuring firewall (if ufw is active)..."
if command -v ufw >/dev/null 2>&1 && ufw status | grep -q "Status: active"; then
  ufw allow 21115/tcp comment "RemotoControl hbbs NAT"
  ufw allow 21116/tcp comment "RemotoControl hbbs ID"
  ufw allow 21116/udp comment "RemotoControl hbbs Heartbeat"
  ufw allow 21118/tcp comment "RemotoControl hbbs Web"
  ufw allow "${RELAY_PORT}/udp" comment "RemotoControl Pure-UDP Relay"
fi

echo ""
echo "=============================================================="
echo " RemotoControl Pure-UDP Server deployed successfully!"
echo "=============================================================="
echo " ID Server (hbbs)     : ${PUBLIC_HOST}"
echo " Relay Server (UDP)   : ${PUBLIC_HOST}:${RELAY_PORT}"
echo " Key (Public Key)     : ${KEY_VALUE}"
echo "--------------------------------------------------------------"
echo " Service Status:"
echo "   systemctl status remoto-hbbs remoto-udp-relay"
echo "=============================================================="
