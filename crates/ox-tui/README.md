# ox-tui

fx-style inline/scrollback coding-agent client for ox, designed to run
inside a rex terminal. It attaches to a running ox server over the public
HTTP/SSE API and renders the conversation **inline** into the terminal's
real scrollback, so rex keeps it across restarts and `rex capture --format
vt` can read it back on another device.

## 用法

```text
ox-tui [--server <url>] [--session <id>] [--directory <dir>]
```

- `--server`：显式 HTTP(S) 地址（可带 Basic 凭据）；省略时按
  Unix socket（`~/.ox/run/ox.sock` lease）→ 配置里的 TCP 地址顺序发现。
- `--session`：附加/恢复的会话 id。
- `--directory`：发给服务端的项目目录；服务端回显的 `location.directory`
  会覆盖它，后续请求一律用回显值。

**不会启动或重启 ox server**：只连接已运行的实例，也不触碰生产 server。

## 终端协议

- 默认 inline：启动只发 `?2004h`（括号粘贴）、`?7l`（关自动换行）和可选
  的键盘增强序列；**不发** `?1049h`，不开鼠标追踪。对话直接进 scrollback。
- OSC 7501 程序状态：`working / blocked(kind=permission|question) / done /
  error / idle`，rex 会显示在 session picker 和 tab 状态上。
- OSC 7577 程序恢复：上报 pid、时间、argv（含 `--session <id>`）和 MAC。
  **Rex 内置规则里没有 ox**：恢复需要在用户 `init.lua` 配一条 trust/detect
  规则才会生效。最小示例：

```lua
-- ~/.config/rex/init.lua（示意；flag 过滤语义见 rex 文档 resume-rules）
rex.set("resume.trust.ox", {
  command = { "ox-tui", "--session" },
  dir = "~/projects",
})
```

规则会过滤不允许的 flag，并校验进程身份；不要依赖「上报了就会恢复」。
`rex config check` 可查看生效规则。

## 未确认项（待实测，不当作结论）

- Rex（libghostty core）对 `?2026h/l`、`?7l/h`、OSC 8、CPR `ESC[6n`、
  `?2004h` 等序列是否透传/改写，源码核对不到，需在真实 rex 会话里实测。
- 已知差异案例（来自 fx 源码而非本机）：tmux 在自动换行处结束 OSC 8；
  Ghostty 与 tmux 对 VS15 宽度判定不同。
- `terminal.ports_changed` / `session.restore` 等 rex 专有事件尚未接入；
  只读事件消费属未来工作。

## 模块边界

`transport`（SSE + HTTP）→ `vt`（shadow grid/diff）→ `model`（transcript）
→ `paint`（markdown/tool）→ `frame`（几何）→ `input`（键盘）→ `ui`（审批/
picker）→ `app`（唯一可变状态与 I/O 编排）→ `term`（唯一的字节发射点）。
仅 `app` 持有连接与 transcript 状态；服务端事件的历史真值始终以
`GET /api/session/{id}/message` 为准，客户端不重算 durable 状态。

## 验证

```text
cargo test -p ox-tui
cargo fmt -p ox-tui --check
cargo clippy -p ox-tui --all-targets -- -D warnings
```
