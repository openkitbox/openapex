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

## 2026-12-13（已完成，增量 + 客户端侧首次纳入）

- `upstream_head`: `f3c7736940a4996b40608ff394792f1153337856`
- 基线：`v2.4.1` = `6f0514052a3c859894ad01bb14cc14dda1e44b96`（**更正**：上一条记录的 `upstream_head` `b6410b91…` 在当前仓库 `git cat-file -t` 报 not a valid object name，无法作为基线解析，故本轮从 v2.4.1 重新起算；上一条的结论仍是 2026-12-01 时点的快照）
- `ox_head`: `e1fbf5fe0d89b6b6d0fe93be90361eb610470709`
- 对比范围：① server —— `packages/protocol/openapi.json` 的 `v2.4.1 → HEAD` 增量，加上 ox `crates/ox-server/src/api.rs` 全量路由（87 条字面量）与上游 173 条 path 的并差；② **client —— 首次评估 `packages/cli-rs` 18 个 crate 的能力面与 ox 的装配差异**
- 差异摘要（server）：`paths_added 28 / paths_removed 1 / operations_added 38 / operations_removed 1 / operations_changed 88 / schemas_added 89 / schemas_changed 27`。88 条 changed 中 72 条只是 `location` query 的 description 文字变化，无 wire 行为。
- 差异摘要（可用性）：92 条上游 path 无 ox 路由，其中 **24 个 operation / 11 个家族被内嵌 TUI 实际调用**，余 68 条只有 app/desktop/CLI 或无客户端。
- 逐项决策（TUI 可见，已核实调用点）：
  - **建议补（小）**：`POST /api/experimental/automation/{id}/run`（`tui/src/dialogs/automations/mod.rs:174` vs `crates/ox-server/src/api/automation.rs` 无 run）；`GET /api/websearch/provider`（`store/src/driver/requests.rs:875`；ox 无 websearch 工具，仅 `webfetch`，故影响为空）。
  - **建议补（中）**：`GET /api/session/{sid}/diff`（`tui/src/plugins/diffs/load.rs:54`、`feature-plugins/system/diff-viewer.tsx:152`；ox 只有语义不同的 `/api/vcs/diff`）。
  - **需决策（体量大，终端/媒体族）**：`/api/experimental/persistent-pty*`（`tui/src/terminal/mod.rs:308` 建终端）、`/api/experimental/session/{sid}/terminal`（`terminal/mod.rs:233`）、`/api/experimental/client-mcp`（`tui/src/app.rs:88`，agent 终端工具）、`GET /api/experimental/media/{hash}`（`tui/src/media/files.rs:217,429`；ox 的 `/ox/session/{sid}/media/{messageID}` 形状不同，不可替代）。这四条决定内嵌 TUI 的终端面板与图内图片预览能不能用。
  - **暂不做**：`/api/credential`×5 与 `/api/integration/{id}/connect/{oauth,command,external}`×8（integration 对话框；与记忆 #188 connect 暂停一致）、`POST /api/pair`（`tui/src/dialogs/pair.rs:74`）、`/api/plugin/{check,update}`（ox 无 npm 插件加载，`crates/ox-server/src/api/compat.rs:162` 的 plugin 目录恒空）。
  - **忽略（TUI 无调用）**：`/api/config/shell`、`/api/pty`×5、`/api/agent/{id}`、`/api/provider/{id}`、`PATCH /api/project/{id}`、`/api/debug/*`、`/api/session/{sid}/context`、`/auth/connect/{code}`，以及 artifacts/blob/generate/voice/space/push/machine/secret/flag/fs-watch/browser-tunnel/mcp-app/skill-file 共 47 条（仅 app/desktop/cli 调用）。
- 逐项决策（已有端点的行为差异）：
  - `GET /api/provider`：上游 `Provider.Info` 新增 `experimental`，ox 不出（`crates/ox-server/src/api.rs:906-961`）→ TUI `rich_media` flag 取不到（`media/mod.rs:471`），该 flag release 默认关（`local/src/flag.rs:44-72`），影响低，记为可忽略。
  - `GET /api/config`：同 payload 缺 `experimental`/`shell`/`model`/`identities`，TUI 只在 experiments 对话框读，无失败面。
  - `GET /api/event`：`types` 枚举 +3，ox 只读 `session`/`after`（`api/event.rs:92-122`），无影响。
  - `Session.Message.Assistant +credentialID`、`ToolState.Running +data`：仅请求侧/渲染未读取，非用户可见。
  - 503（fs/pty/shell 关闭中）对应 ox 的 `reject_when_closing`（`api.rs:1034,1049`）；`prompt` 的 502 `SkillLoadError` 无 ox 对应路径（ox 不加载 MCP skill），沿用 2026-12-01 的裁决。
- 逐项决策（client / cli-rs，台账首次记录）：
  - ox 只依赖 `opencode-{api,latex,local,mermaid,store,tui}`（`crates/ox-client/Cargo.toml:20-25`，tui 为 `default-features = false`）；`tui` 的默认特性 `["ts","script"]` 因此全关（`packages/cli-rs/crates/tui/Cargo.toml:44-49`），外部 TS/脚本插件的 loader 对每个 target 直接 skipped；`/api/plugin` 恒返回空数组（`crates/ox-server/src/api/compat.rs:162`）。
  - 入口层自研：`opencode-rs` 只有 `serve|acp`（`src/main.rs:63-88`），`opencode` 只有 `--server/--directory/-h/-V`（`src/bin/opencode.rs:28`）；上游 cli 的 27 个子命令与 `-c/-s/-m/--agent/--prompt/--auto` 在 ox 无入口，但对应 HTTP 端点多数已在 ox server 实现（缺的是壳）。
  - `Deps.route` 恒 `Route::Home`、`Deps.continue_` 恒 `false`（`crates/ox-client/src/lib.rs`），`Args.flags` 未透传。
  - ACP：ox 用 `crates/ox-acp` 替代上游 `packages/cli-rs/crates/acp`；上游 `session/fork` 与 `_session/steering` 无对应。
  - 可忽略：parity（测试工具）、auth/login（凭据即 `ox.toml`）、upgrade/uninstall、debug heap-dump、`--standalone`、`--no-plugins`。
- 证据文件：`~/.ox/tmp/parity-2026-12-13/{old.json,new.json,diff.txt,server-gaps.md,cli-rs-gaps.md}`。
- 未核实项：终端族是否经隐藏路径被调用（`persistent_pty_remove` 全局无命中）；`ToolState.Running.data` 是否进渲染；ox `session/{id}/shell` 的 409 触发条件未逐 handler 核对；上游 `serve/uninstall/plugin` 子命令是 `delegate::forward` 到 TS 二进制（`cli/src/commands/serve.rs:10`），其真实行为未核对；未跑任何服务冒烟，结论均来自源码与生成客户端对照。

## 2026-12-20 — command.list / session.command

- upstream_head（Cargo.lock 对应 TUI）：ceec970db4dec5aea54def2dd3781f237eefa47d；ox 基线：95b3b4e221148fa520fb301ac12d9170cab27081。
- 缺口 | 上游 file:line | ox file:line | 用户可见 | 体量 | 决策
- 命令名多一个斜杠 | packages/protocol/openapi.json:11054,2253；packages/cli-rs/crates/tui/src/prompt/autocomplete/mod.rs:1278、submit.rs:116、dialogs/automations/mod.rs:29,103 | crates/ox-server/src/api/compat.rs:142、session/control.rs:488（修改前） | //automation，创建入口不识别 | 小 | 目录和提交共享裸名 automation；仅入站兼容旧 /automation，不改 /automations。
- 本地模拟 HTTP 回归先复现 //automation，改后 GET 目录名称拼接为 /automation 且 POST 原名返回 204。未验证运行中 TUI。

## 2026-12-20（第二次，升版 + cli-rs 全量复审）

- `upstream_head`: `d98ec70494ec5fa27cc2a19f5cb49606c9aeccf0`（dev，`perf(desktop)` 批次 + `chore(release): v2.6.5`；`git describe` = process-daemon-v0.6.1-6536-gd98ec70494）。`git pull --ff-only` 从 `38aa04f9` 快进，共 104 commit，其中仅 6 个触及 protocol/server/cli-rs/core（`ef2f9ae179` release、`5baea483fd` desktop GUI plugin 加载、`398c960b27` core 空 stop 后继续、`5f11fd99a1` revert、`6d62256fea` Code Mode llm() 重构 + 1）。
- `ox_head`: `416746dc0de6195740c0492f868902cd60ba2426`。**关键**：ox 的 `Cargo.lock:2785,2813,2826,2841,2851` 仍把 cli-rs 客户端 crate pin 在 `ceec970db4dec5aea54def2dd3781f237eefa47d`（`crates/ox-client/Cargo.toml:14-25`，需 `task client:update` 才前移），故本次 pull 的变化尚未进入 ox 构建。
- 对比范围：① server —— 从台账已记录的 `5310e42203`（146 path/178 op/527 schema）和 `ceec970db4`（175/217/633）两个基线做增量到新 HEAD（175/217/634）；② client —— 全量复审 `packages/cli-rs` 17 个 crate 与 ox 的装配差异。证据文件 `~/.ox/tmp/parity-2026-12-20/{old-5310e4,old-ceec97,new}.json` 与 `{diff-5310e4,diff-ceec97}.txt`。
- 差异摘要：`5310e4 → HEAD` = +30 path / +40 op / −1 path+op / 92 op changed（72+ 条只是 `location` query 的 description 文字变化）；`ceec97 → HEAD` = 0 path/op 变化，仅 `GET /api/plugin/gui` 加 query `include`/`revision`、新增 schema `Plugin.GuiFile`、`Plugin.GuiBundle` 加 `files`/`filesError`。
- 逐项决策（本次 pull 真实增量，已核实源码调用点）：
  - 忽略：`/api/plugin/gui` +include/+revision、GuiFile/GuiBundle.files/filesError —— 唯一调用方是 desktop crate（`packages/desktop/crates/opencode-kit/src/client/plugins.rs:176-218`），TUI/src 与 CLI 0 命中；ox 的 `/api/plugin` 目录恒空（`crates/ox-server/src/api/compat.rs:165`）。desktop sidecar 明示 remote server 只提示、Never fetches（`…/plugin_host/runtime/sidecar.rs:277-279`）。
  - 忽略：`session-asset.ts` / `media.ts` / `shell-persistent.ts` / `middleware/etag.ts` / `terminal-wasm` / `jobs-tab.tsx`（原 scripts-tab）/ `prompt/reference-completion.ts` / `storybook/composer-jobs.tsx` —— 均不在本区间协议 diff 内，或为纯工具函数/desktop-only/既有缺口（etag 仅加缓存头不改请求响应 schema；terminal-wasm 限定 wasm32，`compile_error!`；jobs-tab 复用既有 `data.job.list`/`client.api.experimental.job.cancel`，reference-completion 复用既有 `/api/fs/list`）。
- 逐项决策（仍开放的用户可见缺口，已核实调用点，沿用/收紧台账既有裁决）：
  - **跟进（小）**：`POST /api/experimental/automation/{id}/run` —— TUI `dialogs/automations/mod.rs:176`（`.experimental_automation_run()`）、`:395`（ctrl+r "run now"）直接调用；ox `crates/ox-server/src/api/automation.rs:30-42` 仅 6 路由（list/create/get/delete/pause/resume），无 run。网关侧生成客户端 `api-types/src/client.rs:1888` 有符号。
  - **跟进（中）**：`GET /api/session/{sid}/diff` —— TUI `plugins/diffs/load.rs:54` 调用（`api-types/src/client.rs:387`）；ox 只有语义不同的 `/api/vcs/diff`（`api.rs:1082`）。
  - **需决策（中）**：`GET /api/experimental/media/{hash}` —— TUI `media/files.rs:217,429`、`dialogs/image_preview.rs:145`；ox 只有 `/ox/session/{sid}/media/{messageID}`（`api.rs:1046`），形状不同，图内图片预览受影响。
  - **需决策（大）**：terminal/persistent-pty×11（`tui/src/terminal/mod.rs:235,310`、pane.rs:303）与 client-mcp（`tui/src/client_mcp/mod.rs:108-111`）—— ox 无路由且 `api.rs:275` 自报 `persistentPty:false`，当前被能力开关遮蔽，用户尚不可见；一旦开能力即成硬缺口。
  - 忽略/暂不做：credential×5 + integration connect×8（connect 暂停，记忆 #188）、pair、plugin check/update、automation.update（TUI 只用 run/pause/resume）、session.context/raw/usage/asset/instructions/skill/fs.write/watch/skill.file（TUI/src 0 命中，仅生成客户端）、generate/voice/blob/artifacts/machine/push/space/secret/flag/config.shells/update/debug/mcp.add/app.call/location.scratch/pty 等（TUI 0 命中）。provider 无 `experimental`、config 缺字段、skill 502 vs 404 沿用既有裁决（低优先级/暂不补）。shell 503 已解决（`user_shell.rs:101-106`）。
- 逐项决策（client / cli-rs，全量复审）：
  - 17 个 crate（`packages/cli-rs/Cargo.toml:2`，台账旧记 18 为本轮更正）：ox 直接依赖 6（`ox-client/Cargo.toml:20-25`：api/latex/local/mermaid/store/tui，tui `default-features=false` 关掉 `ts`/`script`）、替换 1（acp→`crates/ox-acp`）、经 tui/api 传递使用 6（api-types/ui/plugin/plugin-abi/drive/util）、无任何对应 4（cli shell 壳 / mini / service / parity）。
  - 最大缺口：**CLI 子命令壳** —— 上游 19 个子命令（`cli/src/commands/mod.rs:35-56`、`args.rs:314-418`）除默认 TUI/serve/acp 外 ox 无入口（入口仅 `src/main.rs:63-88` 的 serve|acp + `src/bin/opencode.rs:28` 的 --server/--directory/-h/-V；全局 flag -c/-s/-m/--agent/--prompt/--auto 均无）。其中 api/models/stats/session list/delete/export/import/run/debug/reload 等后端 HTTP 端点多数已在 ox `api.rs` 实现，缺的只是壳；debug heap-dump、mcp add/auth/logout、plugin 增改查、machine、pair、auth login、upgrade/uninstall 完全无后端。
  - 保持：`Deps.route=Home`、`continue_=false`（`ox-client/src/lib.rs:115-116`）、TS/脚本插件 loader 跳过且 `/api/plugin` 恒空（`compat.rs:165`）、`rpc.call` 恒 unavailable（`compat.rs:173-182`）。acp 缺 `session/fork`、`_session/steering`。mini（headless 一次性 prompt 客户端）与 `terminal-wasm`（desktop 浏览器 VT 引擎）对 ox server/TUI 无影响。
  - 未发现自 2026-12-13 ledger 以来新增的 cli-rs crate 或新预览 tag（最新 `cli-rs-v0.1.0-preview.6` = `b1232dda957549f35ad31a5012b1f4ea25302f31`，无 `.7`）。
- 未核实项：未跑任何 HTTP 冒烟或运行中新 TUI 验证，结论均来自源码 + openapi/生成客户端对照；122 无路由 operation 与 93 缺失 path 的差额假定由多方法 path 造成，未逐 handler 复核；`session.permission.create`（POST，ox 仅 GET `api.rs:1193-1195`）是否用户可见未确认；上游 TS 版 serve/uninstall/plugin 的真实行为未运行；本轮 6 个非 desktop 提交的行为差异（core 空 stop 后继续、Code Mode llm() 等）未逐项评估对 ox 的影响。
