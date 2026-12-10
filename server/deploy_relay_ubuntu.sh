#!/usr/bin/env bash
# RemotoControl 公网中继服务器（2核 2G 200Mbps 峰值，支持 3~5+ 人高画质并发）极限调优脚本
# 适用系统：Ubuntu 20.04/22.04/24.04 / Debian 11/12 / Alibaba Cloud Linux 3
set -euo pipefail

RELAY_PORT="${RELAY_PORT:-11010}"
RELAY_NET_NAME="${RELAY_NET_NAME:-rmctrl-relay-hub}"
RELAY_NET_SECRET="${RELAY_NET_SECRET:-$(head -c 24 /dev/urandom | base64 | tr -dc 'A-Za-z0-9' | head -c 24)}"
# RustDesk 风格服务器连接密钥（防白嫖）：客户端必须在「设置 -> 网络 -> 服务器密钥 Key」填写相同值才能中继！
RELAY_KEY="${RELAY_KEY:-$(head -c 24 /dev/urandom | base64 | tr -dc 'A-Za-z0-9' | head -c 20)}"
KEY_TAG="$(printf 'remoto-relay-key:%s' "${RELAY_KEY}" | sha256sum | cut -c1-12)"
RELAY_WHITELIST="rmctrl-${KEY_TAG}-*"
# 设为 0 表示关闭每日流量熔断（适合 200M 轻量不限流套餐）；按量计费可设为 50/100 等 GB 数
DAILY_TX_LIMIT_GB="${DAILY_TX_LIMIT_GB:-0}"
# 整机总出向软整形上限（Mbps）：3~5人并发时由 cake/htb 在 185Mbps 内按 IP 均分，避免撞 200M 硬限丢包
PEAK_RATE_MBIT="${PEAK_RATE_MBIT:-185}"
EASYTIER_BIN="${EASYTIER_BIN:-/usr/local/bin/easytier-core}"

if [[ $EUID -ne 0 ]]; then
  echo "请使用 root 或 sudo 运行此脚本！"
  exit 1
fi

if [[ ! -x "$EASYTIER_BIN" ]]; then
  FOUND_BIN="$(command -v easytier-core 2>/dev/null || find /usr/local/bin /opt /root -maxdepth 3 -name 'easytier-core' -type f 2>/dev/null | head -n 1 || true)"
  if [[ -n "$FOUND_BIN" ]]; then
    EASYTIER_BIN="$FOUND_BIN"
    chmod +x "$EASYTIER_BIN"
  fi
fi

WAN_IF="$(ip route get 1.1.1.1 2>/dev/null | awk '{for(i=1;i<=NF;i++) if($i=="dev"){print $(i+1); exit}}')"
WAN_IF="${WAN_IF:-eth0}"

echo "==> [1/5] 配置 2C2G 200Mbps 多人并发内核网络参数（BBR + RFS + 16MB 突发缓冲）..."
cat << 'EOF' > /etc/sysctl.d/99-remoto-relay.conf
# BBR + FQ 公平队列
net.core.default_qdisc = fq
net.ipv4.tcp_congestion_control = bbr

# 拉大收发缓冲以无丢包吞下多人并发 200Mbps I 帧突发
net.core.rmem_max = 16777216
net.core.wmem_max = 16777216
net.core.rmem_default = 1048576
net.core.wmem_default = 1048576
net.core.optmem_max = 65536
net.core.netdev_max_backlog = 16384
net.core.somaxconn = 4096

# 多核 RFS 软中断流表（配合网卡 RPS 均衡 2 核 CPU 网络负载）
net.core.rps_sock_flow_entries = 32768

# TCP/UDP 精细窗口调优
net.ipv4.tcp_rmem = 4096 262144 16777216
net.ipv4.tcp_wmem = 4096 262144 16777216
net.ipv4.udp_rmem_min = 65536
net.ipv4.udp_wmem_min = 65536

# 禁止空闲后退回慢启动（防止桌面静止省流几秒后一动鼠标就卡顿）
net.ipv4.tcp_slow_start_after_idle = 0
net.ipv4.tcp_notsent_lowat = 32768
net.ipv4.tcp_mtu_probing = 1
net.ipv4.tcp_fastopen = 3
net.ipv4.tcp_tw_reuse = 1

# 2G 内存尽量少 swap，避免转发进程抖动
vm.swappiness = 10
EOF
sysctl --system >/dev/null

echo "==> [2/5] 生成开机自动生效的网卡调优脚本（cake/htb 总带宽均分 + 多核 RPS 均衡）..."
cat << EOF > /usr/local/bin/remoto-net-tune.sh
#!/usr/bin/env bash
set -euo pipefail
IFACE="${WAN_IF}"
RATE="${PEAK_RATE_MBIT}mbit"

# 1. 多核 RPS/RFS：把网络软中断均摊到所有 CPU 核心，防止单核 100% 瓶颈
CPUS="\$(nproc 2>/dev/null || echo 2)"
MASK="\$(printf '%x' \$(( (1 << CPUS) - 1 )))"
for q in /sys/class/net/\${IFACE}/queues/rx-*; do
  [[ -d "\$q" ]] || continue
  echo "\$MASK" > "\$q/rps_cpus" 2>/dev/null || true
  echo 4096 > "\$q/rps_flow_cnt" 2>/dev/null || true
done

# 2. 整机总带宽软整形 + 多用户按 IP 绝对均分：
#    优先使用 sch_cake (triple-isolate + ack-filter)，老内核自动回退到 htb + fq_codel
if command -v tc >/dev/null 2>&1; then
  modprobe sch_cake 2>/dev/null || true
  if tc qdisc replace dev "\${IFACE}" root cake bandwidth "\${RATE}" besteffort triple-isolate nat nowash ack-filter 2>/dev/null; then
    echo "qdisc=cake bandwidth=\${RATE} (triple-isolate)"
  else
    tc qdisc del dev "\${IFACE}" root 2>/dev/null || true
    if tc qdisc add dev "\${IFACE}" root handle 1: htb default 10 2>/dev/null && \
       tc class add dev "\${IFACE}" parent 1: classid 1:10 htb rate "\${RATE}" ceil "\${RATE}" burst 256k 2>/dev/null && \
       tc qdisc add dev "\${IFACE}" parent 1:10 handle 10: fq_codel target 5ms interval 100ms ecn 2>/dev/null; then
      echo "qdisc=htb+fq_codel bandwidth=\${RATE}"
    else
      tc qdisc replace dev "\${IFACE}" root fq 2>/dev/null || true
      echo "qdisc=fq (fallback)"
    fi
  fi
fi
EOF
chmod +x /usr/local/bin/remoto-net-tune.sh
/usr/local/bin/remoto-net-tune.sh || true

echo "==> [3/5] 生成极限榨干 2C2G 资源的 systemd 服务单元（CPU 195% / 内存 1.4G / Nice -10）..."
if [[ ! -x "$EASYTIER_BIN" ]]; then
  echo "⚠️  未在 $EASYTIER_BIN 找到 easytier-core，请先放置 easytier-core 二进制或通过 EASYTIER_BIN=... 指定路径。"
fi

cat << EOF > /etc/systemd/system/remoto-relay.service
[Unit]
Description=RemotoControl Multi-User High-Throughput EasyTier Relay Hub (2C2G 200Mbps)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStartPre=-/usr/local/bin/remoto-net-tune.sh
ExecStart=${EASYTIER_BIN} \\
  --no-tun \\
  --network-name "${RELAY_NET_NAME}" \\
  --network-secret "${RELAY_NET_SECRET}" \\
  --listeners "udp://0.0.0.0:${RELAY_PORT}" "udp://[::]:${RELAY_PORT}" "tcp://0.0.0.0:${RELAY_PORT}" \\
  --relay-network-whitelist "${RELAY_WHITELIST}" \\
  --rpc-portal "127.0.0.1:15889" \\
  --multi-thread
Restart=always
RestartSec=2
Nice=-10
LimitNOFILE=1048576
MemoryMax=1400M
CPUQuota=195%

[Install]
WantedBy=multi-user.target
EOF

pkill -f "easytier-core.*${RELAY_PORT}" 2>/dev/null || true
systemctl daemon-reload
if [[ -x "$EASYTIER_BIN" ]]; then
  systemctl enable --now remoto-relay.service
fi

echo "==> [4/5] 配置每日出向流量熔断（当前设置: ${DAILY_TX_LIMIT_GB} GB/天，0=关闭）..."
if (( DAILY_TX_LIMIT_GB > 0 )); then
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
else
  rm -f /etc/cron.d/remoto-traffic-guard /usr/local/bin/remoto-traffic-guard.sh
fi

echo "==> [5/5] 部署摘要与状态验证..."
echo "------------------------------------------------------------------"
echo "✅ 2C2G 200Mbps 多人并发（3~5+人）极限配置完成！"
echo "   - 监听端口: UDP/TCP ${RELAY_PORT} (IPv4 + IPv6 双栈)"
echo "   - 🔑 服务器密钥 (客户端需填写此 Key): ${RELAY_KEY}"
echo "   - 🛡️ 中继白名单: ${RELAY_WHITELIST}（无 Key 客户端一律拒绝中继，杜绝裸奔白嫖）"
echo "   - 总带宽均分: cake triple-isolate / htb+fq_codel (${PEAK_RATE_MBIT}mbit，防撞 200M 丢包墙)"
echo "   - 双核均衡: RPS/RFS 已开启（2核共担软中断）+ BBR + 16MB 缓冲"
echo "   - 资源配额: CPUQuota=195% / MemoryMax=1400M / Nice=-10 / LimitNOFILE=1048576"
echo "   - 每日出向熔断: ${DAILY_TX_LIMIT_GB} GB (0=关闭，网卡: ${WAN_IF})"
tc qdisc show dev "${WAN_IF}" | head -n 3 || true
ss -tulnp | grep ":${RELAY_PORT}" || true
echo "------------------------------------------------------------------"
