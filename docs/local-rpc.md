# 本地 NDJSON JSON-RPC（ox-local-rpc v1）

ox 在原有 TCP HTTP/SSE 入口之外提供一个**本机** NDJSON JSON-RPC 2.0 通道，供本机客户端使用。本文以当前实现为准，代码索引：`crates/ox-server/src/rpc/{server,protocol,methods,bridge,frame,stream}.rs`、`crates/ox-server/src/lib.rs`、`scripts/smoke-local-rpc.py`。

## 1. 通道与帧

- 默认 socket：`<home>/.ox/run/ox-rpc.sock`（`rpc_socket_path()`），文件权限 `0600`，父目录必须 `0700`；与 HTTP/SSE 的 `ox.sock` 分开。锁文件 `<home>/.ox/run/.ox-rpc.lock` 永不主动删除，避免两个进程先后锁到不同 inode。
- 绑定前先做 connect probe：仅当旧 socket 已死且 probe 前后 dev/inode 未变才替换；活 socket 或 inode 变化一律失败关闭（fail closed）。
- 每次 accept 校验 **peer uid** 与服务端 euid 相同（macOS `getpeereid`，Linux `SO_PEERCRED`；其他平台拒绝绑定）。不同 uid 或拿不到凭据的连接直接关掉。
- 帧：每行一个完整 JSON-RPC 2.0 对象，`\n` 分隔（行尾 `\r` 会剥掉）。半行不解析；支持一个 TCP/Unix chunk 内多行。单行上限 16 MiB；超限回一次 `-32700` 后关闭连接。不支持 batch（数组根回 `-32600`），非对象根回 `-32600`。
- 响应按 `id` 匹配，不保证按请求顺序返回；同一连接上可并发处理多个请求，通知与响应共用一个 writer。writer 是有界通道（64 帧），逐帧 `write_all` + `\n` + `flush`。
- 生命周期：`opencode-rs serve`（含 `--exit-when-idle`）随 HTTP 服务一起启动 RPC listener。退出顺序为停 accept → 给订阅发 `event.subscription.ended{reason:"shutdown"}` → 排空已接受连接（最多 2 秒 writer drain）→ unlink 本进程绑定的 socket。

## 2. 握手、版本与目录回显

`hello` 必须是第一个方法调用：目录缓存由它建立，握手前除 `hello` 外的所有 request 统一返回 `-32600`（不会因为参数缺失而返回 `-32602`）。握手前的通知（包括 `request.cancel`）静默忽略且不回任何帧。握手完成后行为不变，允许重复 `hello`。

请求：

```json
{"jsonrpc":"2.0","id":1,"method":"hello","params":{
  "protocol":"ox-local-rpc","version":1,
  "client":{"name":"my-client","version":"1"},
  "location":{"directory":"/abs/or/relative/path"}
}}
```

实际成功响应（`server.rs::Connection::hello`）：

```json
{"jsonrpc":"2.0","id":1,"result":{
  "protocol":"ox-local-rpc",
  "version":1,
  "server":{"version":"<CARGO_PKG_VERSION>"},
  "capabilities":{
    "methods":["hello","session.create","session.list", "..."],
    "event.resume":true,
    "request.cancel":"notification"
  },
  "location":{
    "directory":"/abs/or/relative/path",
    "canonical":"<resolve 后的规范路径>",
    "projectID":"<project id>"
  }
}}
```

- `capabilities.methods` 是 `protocol::METHODS` 去掉 `request.cancel` 后的 21 个可调用方法；通知、服务端事件不在其中。未知方法名按 `-32601` 处理，不要猜语义。
- `location.directory` **逐字回显请求的原始字符串**，canonical 路径与 projectID 另放字段；目录经 `resolve_project` + `activate_project` 校验，与 `GET /api/location` 同一路径。校验失败返回 `-32602`，`data.field = "params.location.directory"`；空字符串不会回退到服务端启动目录。该回显用于避免客户端按 location 缓存目录时键错配。
- `version` 是整数主版本，v1 只接受 `1`；其他值返回 `-32602`，`data = {"field":"params.version","supported":[1]}`。未知可选字段一律 `-32602` 并带 `data.field`。新增可选方法/通知必须进 `capabilities`；破坏性变更提升主版本并换 socket 名（如 `ox-rpc-v2.sock`），旧 socket 继续服务旧协议直到下线。
- 业务方法调用时目录通过 `x-opencode-directory` 头传给现有 HTTP handler（先 percent-encode，compat 层会 decode），不改写 handler 行为。

## 3. 方法目录

全部为 JSON-RPC 请求，除 `request.cancel` 外都要回响应。`params` 中路径参数用于拼 URI，不许含 `[A-Za-z0-9_-]` 之外的字符；其余字段作为 JSON body。下表是 `methods.rs::METHODS` 中实际暴露的 22 个名字（含通知）。

| 方法 | 对应 HTTP | 说明 |
|---|---|---|
| `hello` | 无（合成） | 握手、能力协商、目录校验，见上节。 |
| `session.create` | POST `/api/session` | 支持 `id`、`parentID` 等；返回完整 session 对象。 |
| `session.list` | GET `/api/session` | 无参数。 |
| `session.get` | GET `/api/session/{sessionID}` | 需要 `sessionID`。 |
| `session.delete` | DELETE `/api/session/{sessionID}` | 需要 `sessionID`。 |
| `session.update` | PATCH `/api/session/{sessionID}` | `title`/`metadata`/`permissions`/`archived`。 |
| `session.agent` | POST `/api/session/{sessionID}/agent` | `sessionID` + `agent`。 |
| `session.model` | POST `/api/session/{sessionID}/model` | 只设置；当前路由表没有 GET `/model`。 |
| `session.generate` | POST `/api/session/{sessionID}/generate` | `sessionID` + `prompt`；只读，结果含 `text`、`tokens`（input/output/reasoning/cache.read/cache.write）、`cost`，不落盘 CAS、不应用 queued drops。 |
| `session.submit` | POST `/api/session/{sessionID}/prompt` | 入队，返回 `inboxID` 与 `info`；**只代表入队成功**，不代表 turn 完成。 |
| `session.inbox.list` | GET `/api/session/{sessionID}/inbox` | 查看待投递输入。 |
| `session.inbox.cancel` | DELETE `/api/session/{sessionID}/inbox/{inboxID}` | 取消尚未投递条目。 |
| `session.interrupt` | POST `/api/session/{sessionID}/interrupt` | 停当前 busy period 的请求/响应；成功 ack 为 `{"interrupted": true/false}`，空闲 session 返回 `false`，不是错误码。 |
| `request.cancel` | 无（通知） | 见第 5 节；无 `id`、不回包、不在 `capabilities.methods`。 |
| `event.subscribe` | GET `/api/event`（共用 feed） | 见第 5 节。 |
| `event.unsubscribe` | 无（合成） | 参数 `subscriptionID`，返回 ack 并删除该订阅缓冲。 |
| `permission.list` | GET `/api/permission/request` | 计划简写 `/api/permission` 与真实路由不同，以本表为准。 |
| `permission.saved.list` | GET `/api/permission/saved` | 无参数。 |
| `permission.saved.clear` | DELETE `/api/permission/saved/{id}` | 按单条 `id` 删除；没有 bulk DELETE。 |
| `permission.reply` | POST `/api/session/{sessionID}/permission/{requestID}/reply` | 只回答事件携带的 `requestID`，不自动授权。 |
| `form.list` | GET `/api/form` | 无参数。 |
| `form.reply` | POST `/api/session/{sessionID}/form/{formID}/reply` | 失败也要 settle，不留 pending form。 |

其他 HTTP 路由（如 `/api/session/{id}/message`、`/api/model`、`/api/config`、automation、compat mount）在 `methods.rs` 中明确标为未暴露；需要它们时走第 7 节的 TCP HTTP 兼容入口。未知字段返回 `-32602`（`data.field` 通常形如 `params.xxx`）。

## 4. 错误码

错误对象形状为 `{"code":<int>,"message":"<固定短语>","data":{...}}`（无 data 时不带 `data`）。

| code | message | 含义 |
|---|---|---|
| `-32700` | `parse error` | JSON 解析失败；16 MiB 超限回码后关连接。 |
| `-32600` | `invalid request` | 包络错误：非对象根、batch、缺/错 `jsonrpc`、缺/错 `method`、缺/非法 `id`。 |
| `-32601` | `method not found` | 未知或已隐藏的方法名。 |
| `-32602` | `invalid params` | 参数/字段/版本/目录错误；通常带 `data.field`。 |
| `-32603` | `internal error` | 内部序列化、replay 报告或响应解析失败。 |
| `-32001` | `session not found` | session 类方法收到 HTTP 404。 |
| `-32002` | `permission or form not found` | `permission.*` / `form.*` 收到 HTTP 404。 |
| `-32003` | `conflict` | HTTP 409（幂等键已用、版本冲突）。 |

HTTP → RPC 映射：400 → `-32602`，404 → `-32001`/`-32002`，409 → `-32003`，其他非 2xx → `-32603`；HTTP body 的 `message` 放进 `data.message`。当前实现**没有** `-32004`：`session.interrupt` 对空闲 session 返回 `{"interrupted": false}`，取消失败不用专用错误码表达。

## 5. 取消、终局与 stopReason

### request.cancel

- 形状：`{"jsonrpc":"2.0","method":"request.cancel","params":{"id":<原请求 id>,"reason":"user"}}`。顶层不得有 `id`；`params.id` 必须是字符串或数字；`reason` 可选且须为字符串。
- 语义采用 MCP cancellation：服务端尽最大努力停止该调用。目标是 pending 调用时取消其 token，该调用**不再回包**；已完成或未知 id 静默忽略（已完成的 id 保存在每连接 1024 条的有界 FIFO 中，避免无限增长）；同一 id 的重复并发请求返回 `-32602`。
- 取消通知本身不回响应；非法通知帧仍可能收到错误响应（该帧的顶层 `id`，没有则为 `null`）。不要等待取消的 ack，也不要把 `-32800` 当取消结果。
- `request.cancel` 只影响某次 RPC 调用，不改 runner 状态；停 turn 请用 `session.interrupt`。取消 `event.subscribe` 请用 `event.unsubscribe`。

### turn 终局

`session.submit` 只返回 `inboxID`。一次提交的结果按以下顺序判定：

1. `session.inbox.delivered`（`data.inboxID` 等于 submit 的 `inboxID`）表示输入已被取走；`session.inbox.cancelled` 表示该输入终止。
2. `session.step.*`、`session.text.*`、`session.tool.*`、`session.reasoning.*`、`session.usage.*` 是过程事件；`session.step.ended` 是消息级完成点（finish/tokens/cost）。
3. busy period 终局只有一个，服务端在 `event.emit.params.stopReason` 上附带：

| 终局事件 | `stopReason` |
|---|---|
| `session.execution.succeeded` | `end_turn` |
| `session.execution.failed` | `error` |
| `session.execution.interrupted` | `cancelled` |

`stopReason` 只挂在这三种终局事件上，`session.step.ended` 没有。终局事件是 session 级、不携带 `inboxID`：先用 delivered/cancelled 关联输入，再等相同 session 的下一个 `session.execution.*`。多个 submit 合并进一个 busy period 时共享同一终局，这是合法语义。

## 6. 事件订阅、背压与重连

`event.subscribe` 参数：`after`（可选，exclusive cursor）、`session` 或 `filter.session`（二选一，重复给返回 `-32602`）、`filter.types`（可选事件类型数组）。`after` 非负时必须指定 session；小于 `-1` 返回 `-32602`（`data.field = "params.after"`）。没给 `after` 等于从 live 开始：仍按 session 过滤 live 事件，但不回放 durable 日志，`replayed=0`、`latestSeq=0`。响应为：

```json
{"jsonrpc":"2.0","id":2,"result":{
  "subscriptionID":"sub_<millis>_<seq>",
  "latestSeq":12,
  "replayed":3
}}
```

`replayed` 是本次实际回放的 durable 事件数，`latestSeq` 是回放到的最大 seq（没有回放时为 0），不是凭空生成的数字。

通知形状：

```json
{"jsonrpc":"2.0","method":"event.emit","params":{
  "subscriptionID":"sub_...","seq":1234,
  "event":{ "...": "现有 SessionEvent wire JSON，原样透传" },
  "stopReason":"end_turn"
}}
```

`stopReason` 字段仅在终局事件上出现。空闲时每 15 秒发 `event.heartbeat`，`params = {subscriptionID, lastSeq}`；heartbeat 不带事件、不推进 cursor。`server.connected` 只属于 SSE，RPC 不发。replay 与 live 之间先订阅 bus 再读 log，重复的事件会被抑制。bus `Lagged` 时服务端关闭该流，让客户端用 cursor 重新对齐。

### backpressure

- 每个订阅的有界队列：最多 **1024 帧 / 32 MiB**，两者独立生效；writer 另有 64 帧的有界通道。慢读者先填满 writer，再填满订阅队列，然后触发背压。
- 溢出时丢弃整个队列，只保留一条 `event.subscription.ended`，`params = {"subscriptionID":id,"reason":"backpressure","lastSeq":<最后成功交给 writer 的 seq>}`；连这条都排不进去就直接关连接。
- 服务端关闭时尽力发同一通知，`reason = "shutdown"`；关连接会保留已排队的终局帧。客户端收到 `event.subscription.ended` 后应以 `lastSeq` 为 `after` 重新 `event.subscribe`（同一连接或重连均可），不要丢掉 cursor。

### 断线重建步骤

1. 记下最后成功消费的 `seq`，或 `event.subscription.ended.lastSeq`。
2. 重新连接并 `hello`，再 `event.subscribe` 传 `{session, after: lastSeq}`（`after >= 0` 必须带 session）；`replayed` 告知本次补了多少事件。
3. durable 真相由回放的 `session.execution.*`（busy period 终局）、`session.step.ended`（消息级 finish/tokens/cost）给出；待投递输入用 `session.inbox.list`。RPC **未暴露** `session.message.get/list`，完整消息请用 TCP HTTP 的 `GET /api/session/{sessionID}/message`。
4. `session.text.delta`、`session.tool.input.delta`、`session.step.streamed` 等增量是渲染用 ephemeral 数据，断线期间不要求重放；从上述 durable 数据重建视图即可。
5. 权限/表单事件是 ephemeral，重连后做 `permission.list` + `form.list` 对账，未 settle 的项继续用 `permission.reply` / `form.reply`；未见过的 id 一律拒绝，不按“看起来像”放行。

## 7. 威胁模型与 TCP 兼容入口

- UDS **不是安全沙箱**：`0600` + peer uid 只挡其他用户，**同用户进程拥有完整能力**。v1 采用受信本机客户端模型，一条连接拥有全部 RPC 能力，不做 per-client 能力裁剪；调用 session/permission/form 与现有 TUI 等价。所有用户输入仍进入现有 handler 与权限规则，RPC 不绕过 permission、不自动放行 form。
- 某些沙箱客户端（例如 macOS Seatbelt）访问不到 UDS；TCP HTTP 入口仍是兼容/逃生路径，不会因新增 RPC 而移除。OpenCode 兼容的 `/api/*`、`/ox/event`、`/api/event` 走 `config.listen`（默认 `127.0.0.1:8787`），线上字节行为不变；远程/LAN 客户端也仍走 HTTP 与既有鉴权。不要把 UDS 当成远程协议或安全边界。

## 8. 隔离冒烟

`scripts/smoke-local-rpc.py` 在 `~/.ox/tmp/local-rpc-smoke-<pid>-<rand>/` 下创建全新 HOME、独立 `ox.db`、随机 HTTP 端口和随机 mock LLM 端口，并起一个进程内 mock OpenAI-compatible LLM；子进程用该 HOME 设置 `HOME`、`OX_DB_PATH`、`OX_LISTEN`。它**不会**碰生产 14090 端口、`~/.ox/ox.db` 或 `~/.ox/run/ox.sock`，退出时删除自己创建的临时 HOME。不要手动改成指向生产 HOME/端口/DB。

```bash
cargo build -p ox --bin opencode-rs                    # 生成的二进制: target/debug/opencode-rs
python3 scripts/smoke-local-rpc.py smoke-1             # chain: hello → submit → delivered → step.ended → succeeded
python3 scripts/smoke-local-rpc.py --case=cancel smoke-2
python3 scripts/smoke-local-rpc.py --case=permission-form smoke-3
python3 scripts/smoke-local-rpc.py --case=generate smoke-4
# 二进制不在默认位置时：OX_BIN=/path/to/opencode-rs python3 scripts/smoke-local-rpc.py --case=cancel smoke-2
```

四个 case 都要求一个 sessionID 参数；`permission-form` 会配置 ask 权限并验证重复 reply 失败，`generate` 会验证调用前后 transcript 与消息事件数量不变。脚本使用 `SMOKE_DEBUG=1` 可打开调试输出。
