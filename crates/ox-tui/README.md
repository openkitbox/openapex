# ox-tui

fx-style inline/scrollback coding-agent client for ox, designed to run
inside a rex terminal. It is a **native local JSON-RPC client**: it does not
use ox's opencode-compatible HTTP/SSE API, does not bind TCP, and needs no
`--server` URL, Basic credentials, or HTTP unix lease.

## 启动

```text
ox-tui [--session <id>] [--directory <dir>]
```

- 不带参数：在当前目录新建会话（`session.create`），直接进入对话。
- `--session <id>`：恢复到已有会话，继续对话。
- `--directory <dir>`：覆盖 hello 握手使用的目录；默认 cwd。服务端回显的
  `location.directory` 是后续调用的唯一目录来源。
- 环境变量 `OX_SERVER_BIN`：显式指定要拉起的 `ox` 二进制路径。
- 首帧即画出 footer：divider 行 + 输入行 + hint 行
  （`type to reply · Ctrl-C twice to quit`），空 transcript / 空输入时也不空白。

启动顺序：

1. 探测 `~/.ox/run/ox-rpc.sock`（只有本机能连；socket 目录 0700、文件
   0600 + peer credential 校验）。
2. 连不上时按 `OX_SERVER_BIN` → 当前可执行文件同目录的 `ox` → PATH 中的
   `ox` 找一个二进制，spawn `ox serve`，有界等待 socket ready。
3. `hello` 握手（`protocol=ox-local-rpc`, `version=1`, `location.directory`）；
   服务端回显目录。
4. 无 `--session` 时 `session.create`（在当前目录），否则直接用给定 id。
5. `event.subscribe {session, after: -1}` live-only；历史真值始终在服务端，
   客户端不重算。
6. `catalog.list` 一次读取 model/agent/provider 列表（RPC-native synthetic
   方法，无 HTTP 路由，只读），供 inline picker 使用。

自己 spawn 的 server 子进程由 `ServerChildGuard` 在退出时 kill + wait；已有
server 永不重启，socket 永不 unlink。

## 终端协议

- 默认 inline：启动只发 `?2004h`（括号粘贴）、`?7l`（关自动换行）和可选
  键盘增强；**不发** `?1049h`，不开鼠标追踪。对话直接进 scrollback。
- 退出：双击 Ctrl-C（3 秒内按两次；单按不退出）。窗口尺寸在启动时读取，
  resize 时重读，footer 含 divider 与操作提示。
- OSC 7501 程序状态：`working / blocked(kind=permission|question) / done /
  error / idle`，rex 会显示在 session picker 和 tab 状态上。
- OSC 7577 程序恢复：上报 pid、时间、argv（含 `--session <id>`）和 MAC。
  **Rex 内置规则里没有 ox**：恢复需要在用户 `init.lua` 配一条 trust/detect
  规则才会生效。

## 未确认项（待实测，不当作结论）

- Rex（libghostty core）对 `?2026h/l`、`?7l/h`、OSC 8、CPR `ESC[6n`、
  `?2004h` 等序列是否透传/改写，源码核对不到，需在真实 rex 会话里实测。
- 「自动拉起 server」路径只能在隔离 HOME + 独立 socket 下验证；生产 server
  的 socket 不被触碰、也不重启。
- 服务端下发的 notice/description/title 尚未全部走 `sanitize_visible`。
- `catalog.list` 的结果已取到并存入 `App`，但当前 UI 的 `Picker` 尚未从该
  结果填充行；inline catalog 菜单的交互式选择仍需接线，不计为已交付功能。

## 模块边界

`transport`（RPC 帧 / hello / pending 表 / 事件订阅）→ `vt`（shadow grid /
diff）→ `model`（transcript）→ `paint`（markdown/tool）→ `frame`（几何）→
`input`（键盘）→ `ui`（审批/picker）→ `app`（唯一可变状态与 I/O 编排）→
`term`（唯一字节发射点）。仅 `app` 持有连接、session 与 transcript 状态。

## 验证

```text
cargo test -p ox-tui
cargo fmt --all --check
cargo clippy --workspace --all-targets --no-deps -- -D warnings
cargo test --workspace
```
