# RemotoControl Pure-UDP 服务端部署指南

RemotoControl 使用 **`hbbs`（ID / 信令服务器）+ `udp-relay`（纯 UDP 无重传中继）** 架构，客户端默认支持 P2P 直连并在 NAT 穿透失败时自动走纯 UDP KCP 中继（带 HMAC-SHA256 鉴权与 16MB 内核 Socket 缓冲）。

## 一键部署（Ubuntu / Debian x86_64）

```bash
sudo bash server/deploy_remoto_server.sh
```

可选参数：
- `--host <IP或域名>`：显式指定公网 IP 或域名（默认自动探测本机公网 IPv4）
- `--key <自定义密钥>`：指定通信 Key（默认自动复用/生成 `hbbs` 的 `id_ed25519.pub`）
- `--relay-port <端口>`：指定 `udp-relay` 监听端口（默认 `21117`）
- `--allow-legacy-key`：允许旧版明文 Key 握手客户端平滑过渡（默认关闭，仅接受 HMAC-SHA256 鉴权）

## 防火墙放行端口

| 端口 | 协议 | 用途 |
| :--- | :--- | :--- |
| `21115` | TCP | `hbbs` NAT 类型探测 |
| `21116` | TCP + UDP | `hbbs` ID 注册与心跳 |
| `21118` | TCP | `hbbs` 扩展端口 |
| `21117` | **UDP** | `udp-relay` 纯 UDP 数据中继 |

## 客户端配置

部署脚本执行完毕后会输出三项参数，直接填入 RemotoControl 客户端「设置 -> 网络」：
- **ID 服务器**：`<公网 IP 或域名>`
- **中继服务器**：`<公网 IP 或域名>:21117`
- **Key**：脚本输出的公钥字符串
