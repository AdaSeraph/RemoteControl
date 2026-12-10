#!/usr/bin/env bash
# RemotoControl 公网中继服务器（如阿里云 47.108.88.34:11010）一键抗 Bufferbloat + 防白嫖加固脚本
# 适用系统：Ubuntu 20.04/22.04/24.04 / Debian 11/12 / Alibaba Cloud Linux 3
set -euo pipefail

RELAY_PORT="${RELAY_PORT:-11010}"
RELAY_NET_NAME="${RELAY_NET_NAME:-rmctrl-relay-hub}"
RELAY_NET_SECRET="${RELAY_NET_SECRET:-$(head -c 24 /dev/urandom | base64 | tr -dc 'A-Za-z0-9' | head -c 24)}"
DAILY_TX_LIMIT_GB="${DAILY_TX_LIMIT_GB:-30}"
EASYTIER_BIN="${EASYTIER_BIN:-/usr/local/bin/easytier-core}"

if [[ $EUID -ne 0 ]]; then
  echo "请使用 root 或 sudo 运行此脚本！"
  exit 1
fi

echo "==> [1/4] 配置 Linux 内核 BBR + fq 公平队列调度（消除中继 Bufferbloat）..."
cat << 'EOF' > /etc/sysctl.d/99-remoto-relay.conf
net.core.default_qdisc = fq
net.ipv4.tcp_congestion_control = bbr
net.ipv4.tcp_notsent_lowat = 16384
net.core.rmem_max = 4194304
net.core.wmem_max = 4194304
net.core.netdev_max_backlog = 4096
EOF
sysctl --system >/dev/null

echo "==> [2/4] 生成带网络白名单隔离与资源上限的 systemd 服务单元..."
if [[ ! -x "$EASYTIER_BIN" ]]; then
  echo "⚠️  未在 $EASYTIER_BIN 找到 easytier-core，请先放置 easytier-core 二进制或通过 EASYTIER_BIN=... 指定路径。"
fi

cat << EOF > /etc/systemd/system/remoto-relay.service
[Unit]
Description=RemotoControl Isolated EasyTier Relay Hub
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=${EASYTIER_BIN} \\
  --no-tun \\
  --network-name "${RELAY_NET_NAME}" \\
  --network-secret "${RELAY_NET_SECRET}" \\
  --listeners "udp://0.0.0.0:${RELAY_PORT}" "udp://[::]:${RELAY_PORT}" "tcp://0.0.0.0:${RELAY_PORT}" \\
  --relay-network-whitelist "rmctrl-*" \\
  --rpc-portal "127.0.0.1:15889" \\
  --multi-thread
Restart=always
RestartSec=3
LimitNOFILE=65535
MemoryMax=512M
CPUQuota=150%

[Install]
WantedBy=multi-user.target
EOF

systemctl daemon-reload
if [[ -x "$EASYTIER_BIN" ]]; then
  systemctl enable --now remoto-relay.service
fi

echo "==> [3/4] 部署每日出向流量熔断脚本（默认阈值: ${DAILY_TX_LIMIT_GB} GB/天）..."
WAN_IF="$(ip route get 1.1.1.1 2>/dev/null | awk '{for(i=1;i<=NF;i++) if($i=="dev"){print $(i+1); exit}}')"
WAN_IF="${WAN_IF:-eth0}"

cat << EOF > /usr/local/bin/remoto-traffic-guard.sh
#!/usr/bin/env bash
set -euo pipefail
IFACE="${WAN_IF}"
LIMIT_BYTES=\$(( ${DAILY_TX_LIMIT_GB} * 1024 * 1024 * 1024 ))
STATE_FILE="/var/run/remoto-tx-baseline"
TODAY="\$(date +%Y-%m-%d)"
CUR_TX="\$(cat /sys/class/net/\${IFACE}/statistics/tx_bytes 2>/dev/null || echo 0)"

if [[ ! -f "\$STATE_FILE" ]] || [[ "\$(awk '{print \$1}' "\$STATE_FILE")" != "\$TODAY" ]]; then
  echo "\$TODAY \$CUR_TX" > "\$STATE_FILE"
  exit 0
fi

BASE_TX="\$(awk '{print \$2}' "\$STATE_FILE")"
DELTA=\$(( CUR_TX - BASE_TX ))
if (( DELTA > LIMIT_BYTES )); then
  logger -t remoto-guard "每日出向流量已超阈值 (${DAILY_TX_LIMIT_GB}GB)，自动暂停 remoto-relay.service 防止超额扣费！"
  systemctl stop remoto-relay.service || true
fi
EOF
chmod +x /usr/local/bin/remoto-traffic-guard.sh

cat << 'EOF' > /etc/cron.d/remoto-traffic-guard
*/5 * * * * root /usr/local/bin/remoto-traffic-guard.sh
EOF

echo "==> [4/4] 检查防火墙 / 安全组提示..."
echo "------------------------------------------------------------------"
echo "✅ 部署完成！"
echo "   - 监听端口: UDP/TCP ${RELAY_PORT} (IPv4 + IPv6 双栈)"
echo "   - 中继白名单: rmctrl-*（拒绝外部野生网络白嫖）"
echo "   - 内核队列: BBR + fq + tcp_notsent_lowat=16384"
echo "   - 每日出向熔断: ${DAILY_TX_LIMIT_GB} GB (网卡: ${WAN_IF})"
echo "   - 请确保阿里云安全组同时放行 IPv4 & IPv6 的 UDP ${RELAY_PORT} 与 TCP ${RELAY_PORT}！"
echo "   - 建议将 ECS 公网计费切换为【按使用流量计费】并把峰值带宽拉至 50~100 Mbps。"
echo "------------------------------------------------------------------"
