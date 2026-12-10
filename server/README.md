# RemotoControl 公网中继服务器极限榨干部署指南（2C2G 200Mbps 峰值）

针对 **阿里云 2核 2G / 200Mbps 峰值公网带宽**（如轻量应用服务器 `47.108.88.34:11010`），本目录脚本已从「1~4Mbps 保守省流」升级为 **极限吞吐 + 抗高峰争抢丢包** 模式。

## 1. 200Mbps 共享峰值带宽的特性与应对策略
阿里云 200Mbps 峰值带宽的特点是：**平时可稳定跑满 100~185Mbps，但晚高峰宿主机资源争抢时会突发限速与丢包**。因此端到端采用协同策略：
- **服务端主动软整形 (`fq maxrate 185mbit`)**：把出向速率平滑控制在 185Mbps，避免撞上 200Mbps 硬限令牌桶造成整批丢包。
- **服务端 2C2G 资源拉满**：`CPUQuota=195%`（留 5% 给 SSH/内核中断防失联）、`MemoryMax=1400M`、`Nice=-10`、16MB 收发缓冲、`tcp_slow_start_after_idle=0`（桌面静止几秒后恢复操作零慢启动卡顿）。
- **客户端高速中继 ABR**：中继起步 `6 Mbps / 60fps`，无拥塞时按 `+20%`（最高 `+4Mbps/1.5s`）快速冲刺至最高 `60 Mbps / 120fps / 原生 2K·4K`；一旦高峰期 RTT 抬升 `>28ms` 立即乘性急刹并锁定当前可用上限，高峰退去 15 秒后自动重新榨干带宽。

## 2. 一键部署脚本
将 [deploy_relay_ubuntu.sh](deploy_relay_ubuntu.sh) 上传到服务器后执行：

```bash
chmod +x deploy_relay_ubuntu.sh
# 默认关闭流量熔断（适合 200M 轻量不限流套餐），软整形 185Mbps
sudo ./deploy_relay_ubuntu.sh

# 若为按量计费 ECS，可按需开启每日流量熔断（例如 100GB/天）
# sudo DAILY_TX_LIMIT_GB=100 PEAK_RATE_MBIT=185 ./deploy_relay_ubuntu.sh
```

> 安全组 / 轻量防火墙务必同时放行 **IPv4 与 IPv6 的 `UDP 11010` 和 `TCP 11010`**。
