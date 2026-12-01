# opencode parity 对比台账

用途：固定每次对比的精确 commit 基线，下次只做增量对比。新对比追加在末尾，不重写历史条目。

- 上游源码：`/Users/john/github/opencode`
- ox：`/Users/john/Developer/openkitbox/ox`
- 条目字段：日期 / `upstream_head` / `ox_head` / 对比范围 / 差异摘要 / 逐项决策 / 未核实项

## 2026-12-01（已完成）

- `upstream_head`: `b605335893b91a67bf84b8037e2fbfbffdcb2a23`
- 上游参考 tag：`v2.3.2` = `c0ad18b402eb2827fc1ee71c171b1177b3fc02d1`，`v2.4.1` = `6f0514052a3c859894ad01bb14cc14dda1e44b96`
- `ox_head`: `fc237c1ab2c7617ef6a88a5cff49b32037db3c84`
- 对比范围：仅 server；`v2.3.2 → HEAD`、`v2.4.1 → HEAD` 的 `packages/protocol/openapi.json`，以及新增/变化 endpoint 的实现行为。
- 差异摘要：`v2.3.2 → HEAD` 新增 17 path / 22 operation，87 operation changed，43 schema added / 12 changed；`v2.4.1 → HEAD` 新增 13 path / 17 operation，85 operation changed，33 schema added / 5 changed。绝大多数新增项是 `/api/experimental/{space,push,machine,flag,browser/tunnel,skill file}`。
- 复现命令：从上述 hash `git show <sha>:packages/protocol/openapi.json` 导出到 `~/.ox/tmp/opencode-parity-2026-12-01/`，再运行 `python3 .ox/skills/opencode-parity/openapi_diff.py --old-file ... --new-file ...`。
- 逐项决策（server 端点簇，已核实）：
  - `/api/experimental/job/{id}/cancel`：ox 已具备，POST/204 一致（`crates/ox-server/src/api.rs:1071-1073`、`crates/ox-server/src/api/job.rs:60-71`；上游 `packages/server/src/handlers/job.ts:25-27`），无需跟进。
  - `/api/experimental/space/*`、`/api/experimental/push/*`、`/api/experimental/flag`、`/api/experimental/browser/tunnel`、`/api/experimental/machine*`、`/api/experimental/skill/{skillID}/file/*`：忽略。上游分别见 `packages/server/src/handlers/space.ts:13-52`、`push.ts:8-66`、`flag.ts:8-19`、`experimental/browser-tunnel.ts:121-185`、`machine.ts`、`skill.ts:14`；TUI 对这些路径 0 命中，只有 job cancel 被 TUI 调用（`packages/tui/src/routes/session/composer/scripts-tab.tsx:115`、`subagents-tab.tsx:198`），其余仅测试/生成客户端/CLI 多机或 app 文件浏览器调用；ox 单机 server 无对应用户可见行为。
- 逐项决策（session/prompt/message，已核实源码）：
  - **跟进**：skill 存在但加载/文件读取失败，上游返回 502 `SkillLoadError`（`packages/server/src/handlers/session.ts:321`、`session-error.ts:14-16`、`packages/protocol/src/errors.ts:184-190`；仅“不存在”才是 400）；ox 一律 `skill_not_found` → 404（`crates/ox-server/src/api/session/prompting.rs:170-175`、`response.rs:40-48`）。体量小：区分未知 id 与加载失败 + 502 构造器。
  - **跟进**：`session.shell` 命令无法启动时上游为 503 `ServiceUnavailableError{service:"shell"}`（`packages/core/src/session/session.ts:220`、`error.ts:97-99`、`packages/server/src/handlers/session.ts:417-419`、`packages/protocol/src/errors.ts:65-71`）；ox 走 `unknown_error` → 500（`crates/ox-server/src/api/session/user_shell.rs:83-102`、`response.rs:80-87`）。体量小。
  - 忽略：自动解除归档净行为已对齐。上游 f8fc24ea5c 加入、eed3c2b723 又全部删除，HEAD `packages/server/src/handlers/session.ts:293-326,411-422` 不再 unarchive；ox 仅显式 `PATCH {archived}` 切状态（`crates/ox-server/src/api/session/lifecycle.rs:325-344`）。
  - 忽略：prompt/session.create/command 的请求体描述文字变化是 `docs(protocol)` 性质（`packages/protocol/src/groups/session.ts:209-211,385-399`），ox 字段与语义相同（`prompting.rs:25-43`、`lifecycle.rs:238-250`）。
  - 更正：协议 diff 中 502 加在 `prompt` 与 `skill`，503 加在 `shell`/fs/pty；`synthetic` 只有描述变化，没有 502。
- 逐项决策（核心 schema/状态码，已核实源码）：全部忽略。唯一有 TUI 展示含义的是 `Model.Info.experimental.speed`（上游 `packages/schema/src/model.ts:123-131,148`、TUI `packages/tui/src/context/local.tsx:67,189,278,570,580,595` 与 `util/model.ts:29-30`），但 ox 静态 `[models]` 没有 fast/flex 变体可填（`crates/ox-server/src/api.rs:692-708`），若要做是独立功能立项。`Agent.Info.instructions` 是 core 提示词注入而非 TUI 字段（`packages/schema/src/agent.ts:35-37`、`packages/core/src/instructions/agent.ts:16-49`；ox `crates/ox-server/src/api.rs:945-953`、`crates/ox-tools/src/agent.rs:69`）。`supportsSystemUpdates`、`Model.Type`、Blob `expiresAt` 移除、fs/pty/shell 503、新 V2Event、`Config.automations`、`Job.Kind` codemode、VoiceModel、`flag`、generate/video 403 移除均无 TUI 按字段/状态码分支或 ox 无该特性，忽略。
- 冲突裁决（skill 502）：上游 `Skill.LoadError` 的实际产生点是 MCP skill 读取（`packages/core/src/plugin/mcp-skill.ts:34-71`、`packages/core/src/skill.ts:58-72`），ox 不加载 MCP skills；本地不可读 skill 由 discover 跳过并 fail-closed 404（`crates/ox-server/src/api/session/prompting.rs:55-57`、`crates/ox-tools/src/skills.rs:104-108`）。裁决：非本次增量必改；若将来引入 MCP skills 再补 502。
- 优先级裁决（shell 503）：上游 `packages/server/src/handlers/session.ts:417-419` + `packages/protocol/src/errors.ts:65-71` vs ox `user_shell.rs:100` + `response.rs:80-87`。体量小、TUI 不按状态码分支，作为低优先级可选跟进，不阻断对齐。
- 未核实项：原对比为静态核查；未逐一确认每个字段的引入版本，未验证 TUI 通用事件 reducer 或检查所有 SDK 消费方。ox 无 `POST /session/{id}/skill` 属既存差距，不属本次增量。

### 实施回填：`session.shell` 启动失败

- 修复依据仍为上游 `b605335893b91a67bf84b8037e2fbfbffdcb2a23`；ox 对比时的基线 `fc237c1ab2c7617ef6a88a5cff49b32037db3c84` 不变。
- `crates/ox-server/src/api/session/user_shell.rs:83-107`：仅进程启动失败改为 HTTP 503 `ServiceUnavailableError`，`service: shell`。沿用 ox 不公开底层错误的边界：HTTP 返回固定文案，诊断仍写入日志和原有 synthetic 记录。
- 临时路由测试：命令启动后 `exit 7` 仍为 204；删除会话工作目录后启动失败，修复前实得 500，修复后断言 503、错误类型、服务名和固定文案通过。临时用例已移除；fmt、ox-server 严格 clippy 与 ox-server 59 项现有测试通过。
