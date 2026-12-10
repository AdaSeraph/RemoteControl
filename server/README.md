# RemotoControl 公网中继服务器极限榨干部署指南（2C2G 200Mbps · 支持 3~5+ 人并发）

针对 **2核 2G / 200Mbps 峰值公网带宽** 云服务器（`<YOUR_SERVER_IP>:11010`），本目录脚本已针对 **3~5+ 人同时中继并发** 与 **强制服务器 Key 鉴权防白嫖** 深度调优。

## 1. 多人并发核心优化
- **整机总带宽软整形 + 按 IP 公平均分 (`cake bandwidth 185mbit triple-isolate` / 自动兜底 `htb + fq_codel`)**：
  - 彻底防止 3~5 人并发总出向撞上 200Mbps 宿主机硬限速墙而触发全服暴烈丢包；
  - 1~3 人并发时每人可跑满 `50~60 Mbps`（2K/4K 120fps）；5 人同时并发时自动按 IP 均分每人 `~37 Mbps`（2K 120fps），不会出现一人占满导致他人卡顿。
- **双核 RPS/RFS 网络软中断均衡**：把网卡收包软中断均匀分摊到 2 颗 CPU 核心，避免 CPU 0 跑满 100% 而 CPU 1 闲置。
- **2C2G 资源拉满**：`CPUQuota=195%`、`MemoryMax=1400M`、`Nice=-10`、`LimitNOFILE=1048576`、16MB 收发缓冲、`tcp_slow_start_after_idle=0`。
- **客户端高速中继 ABR 协同**：中继起步 `6 Mbps / 60fps`，无拥塞时按 `+20%` 快速探测至 `60 Mbps / 120fps`；晚高峰丢包或多人抢占导致 RTT 抬升 `>28ms` 时毫秒级急刹并平稳收敛。

## 2. 一键部署命令（带强制服务器 Key 鉴权）

```bash
# 强烈建议自定义一个高强度 RELAY_KEY（不填则自动随机生成并在终端打印）
curl -fsSL https://raw.githubusercontent.com/AdaSeraph/RemoteControl/main/server/deploy_relay_ubuntu.sh | tr -d '\r' | sudo RELAY_KEY="你的强密钥" bash
```

部署完成后，在客户端 **设置 → 网络** 填入你的服务器地址 `<IP>:11010` 和相同的 **服务器密钥 Key** 即可连接；任何未配置正确 Key 的外部客户端都会被服务端直接拒绝中继。

> 安全组 / 轻量防火墙务必同时放行 **IPv4 与 IPv6 的 `UDP 11010` 和 `TCP 11010`**。


## UDP relay (replaces hbbr)

The modified RustDesk client/host first tries a **pure-UDP relay** on `21117/udp`
(KCP turbo end-to-end, no TCP head-of-line blocking) and falls back to TCP hbbr
only if the UDP relay does not answer within 2.5 s.

```bash
cargo build -p udp-relay --release
# open 21117/udp in the firewall / cloud security group
./target/release/udp-relay --listen 0.0.0.0:21117 -k <same key as hbbs -k>
```

hbbs (rendezvous, 21115/21116) is still required for ID registration and NAT punching.
