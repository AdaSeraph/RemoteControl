#!/usr/bin/env bash
# RemotoControl 公网中继服务器（2核 2G 200Mbps 峰值轻量/ECS）极限榨干 + 抗高峰丢包加固脚本
# 适用系统：Ubuntu 20.04/22.04/24.04 / Debian 11/12 / Alibaba Cloud Linux 3
set -euo pipefail

RELAY_PORT="${RELAY_PORT:-11010}"
RELAY_NET_NAME="${RELAY_NET_NAME:-rmctrl-relay-hub}"
RELAY_NET_SECRET="${RELAY_NET_SECRET:-$(head -c 24 /dev/urandom | base64 | tr -dc 'A-Za-z0-9' | head -c 24)}"
# 设为 0 表示关闭每日流量熔断（适合 200M 轻量不限流套餐）；按量计费可设为 50/100 等 GB 数
DAILY_TX_LIMIT_GB="${DAILY_TX_LIMIT_GB:-0}"
# 主动软整形上限（Mbps）：略低于 200Mbps 峰值硬限，避免撞上阿里云宿主机令牌桶引发暴烈丢包
PEAK_RATE_MBIT="${PEAK_RATE_MBIT:-185}"
EASYTIER_BIN="${EASYTIER_BIN:-/usr/local/bin/easytier-core}"

if [[ $EUID -ne 0 ]]; then
  echo "请使用 root 或 sudo 运行此脚本！"
  exit 1
fi

WAN_IF="$(ip route get 1.1.1.1 2>/dev/null | awk '{for(i=1;i<=NF;i++) if($i=="dev"){print $(i+1); exit}}')"
WAN_IF="${WAN_IF:-eth0}"

echo "==> [1/5] 配置 2C2G 200Mbps 极限网络内核参数（BBR + fq + 16MB 突发缓冲 + 禁空闲慢启动）..."
cat << 'EOF' > /etc/sysctl.d/99-remoto-relay.conf
# BBR + FQ 公平队列（200Mbps 高并发低延迟转发核心）
net.core.default_qdisc = fq
net.ipv4.tcp_congestion_control = bbr

# 拉大收发缓冲以无丢包吞下 200Mbps 高码率 I 帧突发
net.core.rmem_max = 16777216
net.core.wmem_max = 16777216
net.core.rmem_default = 1048576
net.core.wmem_default = 1048576
net.core.optmem_max = 65536
net.core.netdev_max_backlog = 16384
net.core.somaxconn = 4096

# TCP/UDP 精细窗口调优
net.ipv4.tcp_rmem = 4096 262144 16777216
net.ipv4.tcp_wmem = 4096 262144 16777216
net.ipv4.udp_rmem_min = 65536
net.ipv4.udp_wmem_min = 65536

# 关键：禁止空闲后退回慢启动（防止桌面静态省流几秒后一动鼠标就卡顿）
net.ipv4.tcp_slow_start_after_idle = 0
net.ipv4.tcp_notsent_lowat = 32768
net.ipv4.tcp_mtu_probing = 1
net.ipv4.tcp_fastopen = 3
net.ipv4.tcp_tw_reuse = 1

# 2G 内存尽量少 swap，避免转发进程抖动
vm.swappiness = 10
EOF
sysctl --system >/dev/null

echo "==> [2/5] 配置网卡 ${WAN_IF} 软整形（fq maxrate ${PEAK_RATE_MBIT}mbit，防撞 200M 硬限丢包）..."
if command -v tc >/dev/null 2>&1; then
  tc qdisc replace dev "${WAN_IF}" root fq maxrate "${PEAK_RATE_MBIT}mbit" 2>/dev/null || \
    tc qdisc replace dev "${WAN_IF}" root fq 2>/dev/null || true
fi

echo "==> [3/5] 生成极限榨干 2C2G 资源的 systemd 服务单元（CPU 195% / 内存 1.4G / Nice -10）..."
if [[ ! -x "$EASYTIER_BIN" ]]; then
  echo "⚠️  未在 $EASYTIER_BIN 找到 easytier-core，请先放置 easytier-core 二进制或通过 EASYTIER_BIN=... 指定路径。"
fi

cat << EOF > /etc/systemd/system/remoto-relay.service
[Unit]
Description=RemotoControl High-Throughput EasyTier Relay Hub (2C2G 200Mbps)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStartPre=-/sbin/tc qdisc replace dev ${WAN_IF} root fq maxrate ${PEAK_RATE_MBIT}mbit
ExecStart=${EASYTIER_BIN} \\
  --no-tun \\
  --network-name "${RELAY_NET_NAME}" \\
  --network-secret "${RELAY_NET_SECRET}" \\
  --listeners "udp://0.0.0.0:${RELAY_PORT}" "udp://[::]:${RELAY_PORT}" "tcp://0.0.0.0:${RELAY_PORT}" \\
  --relay-network-whitelist "rmctrl-*" \\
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

echo "==> [5/5] 部署摘要..."
echo "------------------------------------------------------------------"
echo "✅ 2C2G 200Mbps 极限榨干配置完成！"
echo "   - 监听端口: UDP/TCP ${RELAY_PORT} (IPv4 + IPv6 双栈)"
echo "   - 中继白名单: rmctrl-*（拒绝外部野生网络白嫖）"
echo "   - 内核与网卡: BBR + fq(maxrate ${PEAK_RATE_MBIT}mbit) + 16MB 缓冲 + tcp_slow_start_after_idle=0"
echo "   - 资源配额: CPUQuota=195% / MemoryMax=1400M / Nice=-10 / LimitNOFILE=1048576"
echo "   - 每日出向熔断: ${DAILY_TX_LIMIT_GB} GB (0=关闭，网卡: ${WAN_IF})"
echo "   - 请确保阿里云防火墙/安全组放行 IPv4 & IPv6 的 UDP ${RELAY_PORT} 与 TCP ${RELAY_PORT}！"
echo "------------------------------------------------------------------"
