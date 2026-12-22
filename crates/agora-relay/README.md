# `agora-relay` — Agora 轻量端到端加密盲转发中继

用于 **R-14 路线 A**（无公网 IP、对称 NAT、公司禁 UDP / 只放行 TCP 443 / 强制 HTTP 代理 / 拦 WebSocket Upgrade）。

## 安全特性
- **零落盘、零明文日志**：仅按随机派生 `rendezvous_id` 盲转发密文帧（应用层 X25519 + HKDF-SHA256 + ChaCha20-Poly1305 端到端加密）。
- **双协议同端口**：
  - `GET /relay?ch=<64-hex>&role=<host|client>`（WebSocket 优先）
  - `POST /relay/send` + `GET /relay/poll`（禁 WS Upgrade 时自动降级纯 HTTPS 长轮询）
- **可选鉴权防白嫖**：`--auth-key <secret>` 或环境变量 `AGORA_RELAY_AUTH_KEY`。

## 一键构建与运行

```bash
cargo build --release -p agora-relay
./agora-relay --bind 127.0.0.1:19421 --auth-key "你的随机密钥"
```

## Caddy 反向代理示例（自动 HTTPS）

```caddy
relay.yourdomain.com {
    reverse_proxy 127.0.0.1:19421
}
```

然后在 Agora 客户端 `跨机协作 → 设置 → 中继模式 → 自建 agora-relay` 填入：
- 地址：`https://relay.yourdomain.com`
- 中继密钥：`你的随机密钥`（若启动时未设 `--auth-key` 可留空）
