# RemotoControl 公网中继服务器加固与部署指南

针对审核报告第三章服务端专项（`47.108.88.34:11010`），本目录提供一键抗 Bufferbloat + 防白嫖 + 每日流量熔断脚本。

## 1. 阿里云 ECS 带宽计费模式优化（性价比最高）
- 将 ECS 公网带宽从 **固定带宽（1~5Mbps）** 变配为 **按使用流量计费**，峰值带宽上限拉满至 **50 ~ 100 Mbps**。
- 配合客户端已完成升级的 **Opus 32~48kbps 音频 + 真实墙钟 PTS + ABR 动态码控 + IPv6 优先直连**：
  - 90% 家宽/移动网设备通过 IPv6 P2P 直连，**不消耗服务器中继流量**；
  - 纯中继模式下平均码率仅 `1.5 ~ 2.5 Mbps`（连续远控 1 小时约 `0.7 ~ 1.0 GB`），彻底消灭 1 人看视频导致全服延迟飙升 `1500ms+` 的令牌桶雪崩。
- 安全组务必放行 **IPv4 与 IPv6 的 `UDP 11010` 和 `TCP 11010`**。

## 2. 一键部署加固脚本
将 [deploy_relay_ubuntu.sh](deploy_relay_ubuntu.sh) 上传到服务器后执行：

```bash
chmod +x deploy_relay_ubuntu.sh
sudo DAILY_TX_LIMIT_GB=30 ./deploy_relay_ubuntu.sh
```

脚本会自动完成：
1. 开启 Linux 内核 **BBR + `fq` 公平队列 + `tcp_notsent_lowat = 16384`**；
2. 配置 `remoto-relay.service`（`--relay-network-whitelist "rmctrl-*"` 拒绝外部白嫖、`LimitNOFILE=65535`、`MemoryMax=512M`、双栈 IPv4/IPv6 监听）；
3. 配置每 5 分钟巡检的每日出向流量熔断脚本（默认 30 GB/天自动熔断停服防止恶意刷流量）。
