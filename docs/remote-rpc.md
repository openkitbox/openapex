# 远端 WebSocket JSON-RPC

ox 的远端控制通道是在 HTTP 服务上的 `/rpc` WebSocket endpoint。它承载与本地 NDJSON RPC 相同的 JSON-RPC 2.0 方法和事件语义；业务 dispatcher、session producer 和 event bus 仍由服务端现有实现负责。远端通道不是另一套 session API。

## 启用与认证

远端 RPC 默认关闭。只有配置了显式 TCP 地址的 `remote_rpc_listen` 才会启动独立 listener；它不会因为普通 HTTP listener 已经开启而自动出现在 HTTP 端口上：

```toml
# ox.toml
remote_rpc_listen = "127.0.0.1:49375"
```

`remote_rpc_listen` 必须是 `host:port`，绑定失败会使服务启动失败。远端 RPC 只能在 managed service 模式启用，因为它必须有 managed-service password；没有 password 的配置会 fail closed，而不是开放匿名 RPC。managed service 的 password 存在 ox 的私有 `service.json` / registration 中，由服务启动时传入 `AppState`；客户端不应从日志或普通 RPC 参数中传递它。

每次 WebSocket upgrade 在执行 `hello` 或任何业务 handler 之前检查 HTTP Basic authentication：

- 用户名固定为 `opencode`；密码是 managed-service password。
- 缺少、错误或格式不正确的 credential 返回 HTTP `401` 和 `WWW-Authenticate`，不会建立 WebSocket，也不会执行 RPC。
- 正确的 header 形状为 `Authorization: Basic <base64(opencode:<password>)>`。
- 在 TLS 终止于 reverse proxy 的部署中，客户端使用 `wss://`；Basic credential 必须只通过 TLS 传送。

## URL 与 WebSocket 帧

直连 URL 是：

```text
ws://<remote_rpc_listen-host>:<port>/rpc
```

例如 `remote_rpc_listen = "127.0.0.1:49375"` 时为 `ws://127.0.0.1:49375/rpc`。反向代理提供 TLS 时对应 `wss://.../rpc`。`/rpc` 只注册在 `remote_rpc_listen` 上；普通 `listen` 端口不会提供该 route。

一个 WebSocket **text message** 是一个 JSON-RPC frame。客户端应每个 message 发送一个 JSON object，不要发送 NDJSON 换行、JSON batch 或 binary message。服务端只接受 text；binary、malformed JSON、非 object 根和超过 16 MiB 的 message fail closed，沿用本地 RPC 的 JSON-RPC error / close 语义。响应按 `id` 匹配，通知没有顶层 `id`。

## hello 与服务器目录

`hello` 必须是连接上的第一个 RPC method；握手前的业务 request 会以 `-32600` 拒绝。协议名称仍是 `ox-local-rpc`，因为远端与本地通道共享 v1 wire contract：

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "hello",
  "params": {
    "protocol": "ox-local-rpc",
    "version": 1,
    "client": {"name": "remote-client", "version": "1"},
    "location": {"directory": "/workspace/project"}
  }
}
```

成功 response 的关键字段如下：

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "result": {
    "protocol": "ox-local-rpc",
    "version": 1,
    "capabilities": {"methods": ["hello", "session.list", "..."], "event.resume": true},
    "location": {
      "directory": "/workspace/project",
      "canonical": "/workspace/project",
      "projectID": "<project-id>"
    }
  }
}
```

`location.directory` 是**客户端请求的服务器目录**，按原始字符串回显；它不是客户端机器的 cwd，也不是服务器启动目录。服务端用该目录执行同现有 HTTP/RPC 的 project resolve/activate 校验，并在业务调用中使用这个已建立的目录上下文。远程客户端应发送服务器可访问的路径；本机不存在或不可解析的客户端路径不能用来代表服务器项目。

## 契约测试

`crates/ox-server/tests/remote_rpc.rs` 以隔离 HOME 和两个独立 TCP listener 运行 raw WebSocket contract：

- binary frame 立即返回 `-32600` 并关闭连接；
- malformed JSON 返回 `-32700`，不进入业务 dispatcher；
- 未完成 `hello` 前的业务 request 返回 `-32600`，不执行该方法；
- 普通 HTTP listener 上的 `/rpc` 返回 `404`，只有 `remote_rpc_listen` listener 提供 WebSocket upgrade。

这些检查与正常的认证、`hello`、session、event subscribe 和重连 cursor contract 一起运行；另外，超过 16 MiB 的 text message 会在 WebSocket 层被拒绝并关闭连接，测试不会使用生产 HOME、数据库、Unix socket 或 registration。

## session 与 event 示例

握手完成后，调用既有 RPC 方法。例如创建并列出 session：

```json
{"jsonrpc":"2.0","id":2,"method":"session.create","params":{"id":"s_remote","title":"remote control"}}
{"jsonrpc":"2.0","id":3,"method":"session.list","params":{}}
```

订阅某个 session 的事件：

```json
{"jsonrpc":"2.0","id":4,"method":"event.subscribe","params":{"session":"s_remote"}}
```

response 中的 `replayed` 是本次真正回放的 durable event 数量，`latestSeq` 是本次回放的最大 seq：

```json
{"jsonrpc":"2.0","id":4,"result":{"subscriptionID":"sub_...","latestSeq":12,"replayed":3}}
```

实时事件是 server notification，不带顶层 `id`：

```json
{
  "jsonrpc": "2.0",
  "method": "event.emit",
  "params": {
    "subscriptionID": "sub_...",
    "seq": 13,
    "event": {"...": "existing SessionEvent wire JSON"}
  }
}
```

`request.cancel` 是 notification，顶层不带 `id`，只取消该连接上的某一次 pending RPC；停止 session turn 使用 `session.interrupt`。取消订阅使用 `event.unsubscribe`。

## shutdown、断线与 cursor

`event.subscribe.params.after` 是 **exclusive** cursor；非负 `after` 必须同时提供 `session`。当服务关闭或订阅因背压结束时，服务端尽力发送：

```json
{
  "jsonrpc": "2.0",
  "method": "event.subscription.ended",
  "params": {"subscriptionID":"sub_...", "reason":"shutdown", "lastSeq":13}
}
```

客户端应保存最后成功消费的 `seq`（或 `lastSeq`），重新连接后重新 `hello`，再用 `{"session":"s_remote","after":13}` 订阅。`after` 不包含该 seq，response 的 `replayed` 告诉客户端补回了多少 durable event。重连不会保证重放 ephemeral 增量（例如 text/tool input delta）；视图应以 durable execution/step 事件和 `session.inbox.list` 重建。权限和表单是 ephemeral 状态，重连后应通过 `permission.list` / `form.list` 对账。

`event.subscription.ended` 是连接清理前的终局通知；测试还覆盖 SIGTERM shutdown 时订阅收到 `reason: "shutdown"` 并在连接结束后服务进程退出。
