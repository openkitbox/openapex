# ox

**English** · [简体中文](README.zh-CN.md)

## Overview

ox is an independent, pure-Rust **opencode v2 compatible agent runtime**. It
implements the API OpenCode uses rather than reusing the Bun implementation:
OpenCode provides the user-facing conversation, while ox owns the agent
runtime, sessions, tools and provider access.

The root package builds two binaries:

- `opencode` — the terminal client: it attaches to the service the server
  registered, starts `opencode-rs serve --service` when nothing answers, and
  runs the embedded upstream TUI; and
- `opencode-rs` — the runtime: an **HTTP/SSE server** for OpenCode-compatible
  clients, listening on `127.0.0.1:8787` by default, plus an **ACP agent**
  over stdio for editor integrations.

`ox-tui` is a separate binary from another workspace crate; it still exists
alongside them.

ox keeps its database and configuration under `~/.ox`; it does not read or write
the Bun implementation's files.

## Features

- **Native provider routing:** `[providers.<name>]` defines endpoints and
  `[models.<id>]` defines ordered candidates. Transport and retryable HTTP
  failures can fail over before a stream opens; an established stream is never
  retried mid-turn.
- **MCP:** process-wide local stdio and remote MCP servers expose resources and
  namespaced tools.
- **Automations:** run a prompt, Code Mode script or shell command once, at an
  interval or on a cron schedule.
- **MCP Events:** receive events via push, poll or signed webhooks.
- **Magic context:** durable project memories, searchable notes, transcript
  compartments, context folding and background consolidation through the
  `ctx_*` tools.
- **Built-in agents:** `apex`, `general`, `explore`, `review`, `rust-expert` and
  `designer`, with explicit tool boundaries. `designer` is a read-only subagent
  for product, interaction, visual and graphic design direction and review —
  not a frontend framework or CSS styling specialist.
- **Editor integration:** ACP session creation, replay, listing, cancellation
  and tool updates, with unsupported setup rejected fail-closed.
- **Safety controls:** per-tool allow/ask/deny policies and invalid-config reloads
  that preserve the running generation.

## Requirements

- A Rust toolchain with edition 2024 support (Rust 1.85 or newer) to build.
- macOS or Linux. The server binds a private Unix socket, so Windows is not
  supported.
- A configured model provider for real model turns.
- OpenCode, if you want to use it as the UI; an ACP-capable editor, if you want
  editor integration.

## Quick start

```bash
cargo build --release   # builds both `opencode` and `opencode-rs`

./target/release/opencode-rs        # HTTP/SSE server on 127.0.0.1:8787 by default
./target/release/opencode-rs serve  # explicit server mode, same default
./target/release/opencode-rs acp    # ACP v1 agent over stdio

./target/release/opencode           # terminal client: attaches to (or starts) the local service
./target/release/opencode --server http://127.0.0.1:8787   # needs OPENCODE_PASSWORD
```

Building the client links the pinned OpenTUI native archive, which `opentui-sys`
never downloads: it has to sit in `.opentui/v0.9.18/host` (`libopentui.a` and
`opentui.h`). The Taskfile fetches it for you: `task build` installs the archive
from OpenTUI's release (sha256-checked, cached under
`$XDG_CACHE_HOME/opencode/opentui-native`) and then builds both binaries, and
`task client:native` refreshes that directory on its own. After an `opentui-sys`
bump, `task client:native-table` prints the sha256 table rows to add to
`scripts/opentui-native.sh`. The upstream `cli-rs`
crates are git dependencies on the repository's `dev` branch; `Cargo.lock` fixes
the resolved commit, and `task client:update` moves it forward. A server-only
build skips the archive entirely:
`cargo build --release --no-default-features --bin opencode-rs` (or
`task build:server`).

Copy [ox.example.toml](ox.example.toml) to `~/.ox/ox.toml`, replace the provider
placeholders and select a model before starting the server. The config file is
optional for startup; real model turns need at least one configured provider or
a built-in provider whose credential has resolved.

The first argument selects the mode. No argument, or an argument beginning with
`-`, starts the HTTP server.

## Files

| Path | Purpose |
|---|---|
| `~/.ox/ox.toml` | Optional TOML configuration |
| `~/.ox/ox.db` | Turso database (SQLite-compatible) |
| `~/.ox/ox.log.YYYY-MM-DD` | Daily server logs |
| `~/.ox/run/ox.sock` | Private Unix socket (`0600`) |
| `~/.ox/run/ox.lock` | Single-instance lock |
| `~/.ox/tmp/` | Scratch files and other temporary working data |

## Configuration

The complete commented reference is [ox.example.toml](ox.example.toml).
`~/.ox/ox.toml` is optional and sections have defaults where applicable, but
there is no implicit provider. Top-level keys such as `listen`, `db_path` and
`default_model` sit beside `[providers]`, `[models]`,
`[context_caps]`, `[roles]`, `[magic_context]`, `[mcp]`,
`[permissions]`, `[subagent]`, `[events]`, `[sessions]`, `[tmp]` and `[turn]`.

### Provider and model routing

Real model turns need at least one configured `[providers.<name>]` or a built-in
provider with a resolved credential. `[models.<id>]` is only needed for logical
routes (aliases and ordered candidate chains); there is no implicit default
provider. Native routing starts with:

```toml
default_model = "fast"

[providers.primary]
base_url = "https://gateway.example.com"
api_key = "REPLACE_WITH_KEY"
protocol = "chat_completions" # or "messages"

[providers.backup]
base_url = "https://backup.example.com"
api_key = "REPLACE_WITH_BACKUP_KEY"
protocol = "chat_completions"

[models.fast]
candidates = [
  { provider = "primary", model = "some-model" },
  { provider = "backup", model = "some-model" },
]
```

`base_url` is the part **before** the protocol's version suffix. ox appends
`/v1/chat/completions` for Chat Completions and `/v1/messages` for the Anthropic
Messages protocol. Candidates are tried in order; the first endpoint whose
stream opens serves the turn. Model ids in a candidate are the wire ids reported
by that endpoint. A single-endpoint model may instead use `provider/id`.

Without `[models]`, the catalogue shows every model reported by the configured
providers: those ids can be selected directly in the client, and `default_model`
may be `provider/wire-id` or a bare wire id present in the catalogue. Once
`[models]` is configured, the served surface is only the route keys (plus any
credential-resolved built-in provider models).

`default_model` should be written as `provider/route-id` (for example
`primary/fast`) to name a route explicitly, or as a bare route id that exists in
the model catalogue. An unknown name fails closed instead of selecting an
arbitrary endpoint.

A small built-in table supplies endpoints and protocols for known vendors, so a
section such as `[providers.deepseek]` may state only `api_key`. Built-in
providers appear only after a key resolves.

### Model roles

Auxiliary requests can use their own logical models:

```toml
[roles]
title = "slim"        # default: the logical model `slim`
# compaction = "big"  # default: the session's model (or a /slim turn's model)
```

Title generation falls back to the session model when `slim` is missing. A
`/slim` prompt runs one turn on `slim` without changing the session's selected
model. Role ids are logical, so `/slim` needs a catalogue entry named `slim`:
keep a `[models.slim]` route unless the provider itself reports a model with that id.

### MCP

Configure local and remote MCP servers in `~/.ox/ox.toml`:

```toml
[mcp.servers.local-example]
type = "local"
command = ["my-mcp-server", "--stdio"]
disabled = true

[mcp.servers.remote-example]
type = "remote"
url = "https://mcp.example.com/mcp"
disabled = true
```

`disabled` defaults to `false`. Disabled servers are skipped at startup and on
reload. A manual connection is a temporary override; the next successful reload
or server restart reapplies the configured value.

MCP connections and the tool registry are process-wide, not session-specific.
Connecting or disconnecting a server affects every session. Tools are exposed
under their server name as a prefix. MCP configuration changes are hot-reloaded;
they do not require a restart.

### Permissions

Every tool call — built-in, `ctx_*` or MCP — is checked before it runs. Rules
are grouped by layers (built-in agent defaults, `[permissions.rules]`, session
rules); within and across those layers the **last** matching rule wins, and a
`deny` short-circuits. Saved approvals are consulted only when a rule asks —
they never override an `allow` or `deny`. `[permissions] default` is `ask`, not
`allow`. Built-in agents seed upstream's base rules (`*/*` allow, `read *.env`
and `read *.env.*` ask, `read *.env.example` allow), so ordinary reads/globs
run without a prompt while `.env` files ask.

```toml
[permissions]
default = "ask"                    # ask | allow | deny

[[permissions.rules]]
action = "shell"
resource = "git push*"
effect = "ask"                     # allow | ask | deny

[[permissions.rules]]             # permanent refusal; there is no always_deny
action = "edit"
resource = "*.pem"
effect = "deny"

[permissions.tools]                # ox-specific floor; only tightens results
shell = { ask_if = ["rm -rf", "git push", "sudo"] }
webfetch = "ask"
```

`action` and `resource` are required: a blank value is rejected when the
config is loaded. `ask_if` holds regular expressions matched against the call
arguments (command text for `shell`, compact JSON otherwise); a match can only
escalate `allow` to `ask`, never relax a policy. MCP tools use their prefixed
names.

An `ask` opens a `permission.asked` request. The three replies are `once`
(this call only), `always` (persist an allow rule in the project-scoped
`permission_saved` table in `ox.db`; delete the saved row to revoke it, and
same-session/same-project pending requests are re-evaluated against the new
rule) and `reject` (fail only this call; an optional message is returned to
the model). Session-scoped grants are not offered. A child session's
request uses its own session ID plus `metadata.parentID` so the parent can
display it. No answer within 300 seconds, an interrupt or a disconnect counts
as a rejection. Automation/unattended sessions never wait: rules are settled
and only `allow` proceeds; anything else is denied.

Clients can read and manage permissions through `/api/config` (permissions and
agents), `GET /api/permission/request`, `GET /api/permission/saved`,
`PATCH`/`DELETE /api/permission/saved/{id}`,
`GET /api/session/{id}/permission[/{requestID}]` and
`POST /api/session/{id}/permission/{requestID}/reply`.

### Environment variables

| Variable | Effect |
|---|---|
| `OX_DB_PATH` | Overrides the database file path. |
| `OX_LISTEN` | Overrides the HTTP server listen address. |
| `OX_SUBAGENT_DEPTH` | Overrides `[subagent].depth`; invalid values are ignored with a warning. |
| `OX_DEFAULT_MODEL` | Overrides `default_model`. |
| `DEEPSEEK_API_KEY` | Supplies the built-in DeepSeek provider key when no configured or stored key is present. |

### Hot reload and restart-only keys

ox watches the config file's directory and reloads when the config content
changes; it does not poll. A valid edit rebuilds hot-swappable services,
including providers, model routes, model roles, permissions, agents and MCP.

An invalid TOML document or a reload that cannot initialize its services leaves
the previous running configuration in place. The automatic file watcher also
keeps the current configuration when the file is missing or unreadable. A manual
`POST /api/location/reload` with a missing config file loads the default
configuration.

The following values are pinned to their running generation and require a
server restart to change:

- `listen`
- `db_path`
- `event_heartbeat_ms`
- `[events]`
- `[sessions]`
- `[tmp]`
- `[turn]`
- `[subagent]`
- `[magic_context]`

## OpenCode integration

Start the ox server, then point your OpenCode-compatible client at
`http://127.0.0.1:8787`. OpenCode owns conversation presentation; ox serves the
opencode v2 HTTP/SSE API and owns execution, persistence, tools and provider
routing.

| Mode | Command | Behaviour |
|---|---|---|
| Server | `opencode-rs [flags]` or `opencode-rs serve [--stdout\|--no-stdout] [--log-file PATH] [--service] [--exit-when-idle]` | Runs the HTTP/SSE API and session engine. Logs go to daily `~/.ox/ox.log` files by default; `--stdout` additionally enables stdout. One server per home takes the instance lock and binds the private Unix socket. `--exit-when-idle` exits once no client holds a lease. |
| ACP agent | `opencode-rs acp [--server URL] [--log-file PATH] [--no-stdout]` | Speaks ACP v1 over stdio. Without `--server`, tries the local Unix socket, then the configured TCP address, then starts a server in-process. With `--server`, only that endpoint is used. Logs go to stderr or `--log-file`. |

### Dedicated development data directory

`opencode-rs serve --home /absolute/dev-dir` selects a separate ordinary configuration
root: `ox.toml`, `ox.db`, daily `ox.log` files and `run/{ox.sock,ox-rpc.sock,ox.lock}`.
The database path and TCP listen address are forced to the selected root's
`ox.db` and `127.0.0.1:0`, respectively, overriding config and environment values
for those two settings. Other environment overrides still apply.
The parent directory must exist. OX creates a private directory or reuses an
owned mode-0700 directory with its versioned `.ox-development-home` marker.
Unmarked directories, default-root overlaps, and existing symlink or file
hard-link aliases are rejected. `--service`, `--log-file` and ACP mode cannot
be combined with `--home`.

This is ordinary path separation, **not a security sandbox**. Do not copy
production data or credentials into it. External references, environment,
tools and concurrent filesystem changes are not isolated by this option.
Running-instance isolation and the cause of `session.list` failures have not
been verified by the path tests.

## ACP integration

Point an ACP-capable editor (Zed, JetBrains, …) at `opencode-rs acp` as its agent command.
The editor supplies the working directory per session; ox maps ACP sessions
one-to-one onto ox sessions, exposes its agents as ACP modes, and streams
assistant text, reasoning and tool calls back as session updates.

Unlike a plain CLI shim, `session/load` replays the stored transcript, including
the magic-context dropped-content overlay, so the editor shows what the model
actually saw. MCP servers are configured process-wide under
`[mcp.servers.<name>]`; an editor cannot add one per session.

### ACP v1 stable capability matrix

`opencode-rs acp` is a stdio ACP v1 agent. Its stable wire surface is deliberately
smaller than the full SDK schema. No `unstable` ACP feature is enabled or
negotiated; the SDK's own transitive `unstable_proxy_chains` schema feature is
not an ox capability.

**Implemented**

| Area | Stable surface |
|---|---|
| Initialization | `initialize`; replies with ACP v1, advertises `session/load` and session listing, deletion, resumption and close capabilities. |
| Session lifecycle | `session/new`, `session/load`, `session/resume`, `session/list`, `session/delete`, and `session/close`. |
| Session control | `session/prompt`, `session/cancel`, `session/set_config_option`, and `session/set_mode`. |
| Selection | `configOptions` for model, mode and thought level; `session/set_model` is not implemented. |
| Prompt content | Text, images, and text embedded resources. Binary embedded resources, audio, and resource-link prompts are rejected rather than fetched implicitly. |
| Session updates | `content/tool/update` mappings for assistant text and thought deltas, user-message replay, tool calls and tool progress/results, resource links in tool output, `usage_update` only when the upstream event supplies a real `used`/`size`, and capability-gated notice/compaction updates. |
| Client interactions | Permission requests are bridged to the client. Elicitation is used only when the client advertises the stable form-elicitation capability; otherwise the form is cancelled and the request fails closed. |

**Fail-closed (requested setup ox cannot honour)**

| Request | Behaviour |
|---|---|
| `systemPrompt`, `additionalDirectories` on `session/new` / `session/load` / `session/resume` | Rejected with invalid params before any HTTP session work; never silently dropped. |
| Per-session `mcpServers` on those same three methods | Rejected with invalid params before any session is created, loaded or resumed: ox cannot prove session-local tool isolation. |
| Elicitation when the client did not advertise form elicitation | Pending form cancelled and request fails closed; never auto-approved. |
| Client filesystem (`fs`) / terminal callbacks | Not advertised and never issued by ox. |

**Explicitly excluded**

- ACP v2 and all `unstable` ACP capability families (proxy chains, fork,
  archive/unarchive, set_title, status, …).
- MCP-over-ACP and HTTP/SSE MCP; `mcpCapabilities.http`/`sse`/`acp` are not
  advertised. MCP configured in `~/.ox/ox.toml` is process-wide only.
- HTTP/SSE ACP transports: the HTTP/SSE server behind `opencode-rs acp` is an
  implementation detail, not an ACP transport.
- provider/connect.
- Binary embedded resources, audio and resource-link prompts are rejected,
  not fetched implicitly.

### Codex app-server provider

Codex CLI uses its own app-server protocol. Configure it with
`protocol = "codex"` and `command = ["codex", "app-server", "--stdio"]`.
ox adapts Codex `thread/*` and `turn/*` messages at the process boundary into
the same internal session/update contract used by ACP providers. The existing
prompt assembly is sent as Codex `developerInstructions`, including the ox
workflow, project `AGENTS.md`, `system_prompt`, and `instruction_files`.

The adapter supports thread creation and resume, model discovery, streaming
assistant/reasoning deltas, cancellation, and Codex approval requests. MCP
servers remain managed by Codex app-server itself because its protocol does
not expose ACP's per-session MCP contract.

## Automations and MCP Events

Automations are **enabled by default**. Set the top-level `automations = false`
when unattended execution is not wanted. Use `timezone` for a default IANA zone
for wall-clock triggers:

```toml
automations = true
timezone = "UTC" # optional; UTC is used when no zone is configured
```

An automation combines one trigger with one action:

- **Triggers:** `at` for a one-shot time, `every` for an interval, or `cron` for
  a five-field cron expression with an IANA timezone (`tz`). Neither the tools
  nor the HTTP API can create MCP event triggers.
- **Actions:** `prompt` for a model turn, `code` for a resource-limited Code Mode
  JavaScript program, or `shell` for a command.

Manage automations through the OpenCode `/automation` command, the HTTP API at
`/api/experimental/automation` (`POST` create, `GET` list and get, `PATCH`
update, `DELETE`, `POST .../{id}/pause`, `POST .../{id}/resume` and
`POST .../{id}/run`), or the `automation_create`, `automation_update`,
`automation_list`, `automation_pause`, `automation_resume` and
`automation_delete` tools. The HTTP create path accepts scheduled prompt actions;
MCP event triggers are not accepted by either creation path, and unattended
code/shell actions must be created through a local tool call so ox can obtain an
interactive permission grant. Every unattended automation, including an HTTP
prompt automation, requires a persisted `Always` permission receipt before it
is stored. Unsupported or unauthorized setup fails closed.

Create requests accept optional `directory`, `timeout` and `state` fields;
updates accept optional `name`, `trigger`, `action`, `expires`, `timeout` and
`state` fields. `timeout` is a positive duration string (for example
`"10 minutes"`) and is allowed only for `code` and `shell` actions; an update
clears it with `timeout: false`. `state` is arbitrary JSON carried with the
automation and is cleared on update with `state: null`. The HTTP API can also
set an absolute `directory` for the automation; relative paths are rejected and
tool calls use the calling session's directory.

`POST /api/experimental/automation/{id}/run` (the TUI "run now" action) triggers
a manual run. Only active timer automations can run, and each automation allows
at most one concurrent execution. A manual run keeps the existing schedule unless
the automation reaches a terminal state, and an update made during a run applies
to later runs without being overwritten when the current run finishes.

Failed scheduled runs record the failure and retry with exponential backoff up to
a fixed attempt limit, after which the automation ends as done/failed. A failed
`at` automation that actually started also ends as done/failed without retry.
Missed or expired slots are recorded as diagnostics and do not count as failures.
Automations can be disabled explicitly with `automations = false`; otherwise the
scheduler and automation tools are live.

MCP Events are a separate integration and do not create automations in this
phase; the automation tools and HTTP API support timer triggers only.

```toml
[mcp.events]
enabled = true
poll_interval = 5000 # milliseconds; must be positive
```

For each advertised event type, ox uses the first delivery mode offered by the
server in this order: **push**, **poll**, then **webhook**. Polling re-reads the
event log no more often than `poll_interval`. Webhook subscriptions additionally
require a public callback URL and signing secret:

```toml
[mcp.events.webhook]
public_url = "https://example.com/ox/mcp-events"
secret = "REPLACE_WITH_A_LONG_RANDOM_SECRET"
```

Webhook subscriptions fail closed without both values. Incoming webhook bodies
must carry a valid signature; rejected deliveries are not published as MCP
events.

## Built-in agents

| Agent | Mode | Responsibility and tool boundary |
|---|---|---|
| `apex` | Primary, default | General implementation and orchestration with the full registered toolset. Uses the session's persisted model. |
| `general` | Subagent, default | General delegated work with all registered tools except `question`; inherits the parent model. |
| `explore` | Subagent | Read-only codebase and web exploration with context search; no shell, structured writers, subagents or MCP tools. |
| `review` | Subagent | Reviews work it did not perform using read/search tools plus shell for verification. Structured writers, context writers, subagents and MCP tools are absent. |
| `rust-expert` | Subagent | Applies a strict Rust review lens with the same review toolset as `review`. |
| `designer` | Subagent | Read-only product, interaction, visual and graphic design direction and review using file, context and web reading tools; writes no code and is not a frontend framework or CSS styling specialist. |

The review toolset is read-constrained, not sandboxed: shell can execute build
scripts or tests from the tree under review. A hard read-only boundary requires
a sandbox.

## Repository layout

| Crate | Responsibility |
|---|---|
| `ox` (root) | The `opencode` client and `opencode-rs` runtime binaries, plus an integration-test façade re-exporting the assembled runtime. |
| `ox-schema` | Serde models for the opencode v2 wire protocol and shared paths. |
| `ox-db` | Turso storage, pragmas, versioned schema and the single-writer gate. |
| `ox-llm` | Provider configuration, endpoints, credentials, model catalogue, Chat Completions/Messages clients and SSE framing. |
| `ox-core` | Configuration, credential storage, the event bus and its projector. |
| `ox-engine` | Per-session runner, magic context and system-prompt composition. |
| `ox-tools` | Built-in file, shell and web tools plus subagents, todos, skills, automation and context tools. |
| `ox-mcp` | MCP client hub and MCP Events protocol client. |
| `ox-server` | HTTP API, hot reload, automation scheduling, ACP endpoint discovery, instance lock and lifecycle. |
| `ox-acp` | ACP v1 translator for editors. |
| `ox-automation` | Automation triggers/actions, cron and due-time decisions, durable storage, leasing and scheduler. |
| `ox-codemode` | Static JavaScript/tool scanning and a resource-limited QuickJS execution runtime. |

## Development

Run all four gates from the repository root:

```bash
cargo fmt --all -- --check
cargo test --workspace --locked
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release
```

The workspace has automated unit and integration tests. `cargo test` covers
configuration, routing, protocol behavior and runtime services; formatting,
tests, warning-free clippy and the release build are all required before
submitting changes.

## Docs

- [Local NDJSON RPC](docs/local-rpc.md) — local Unix-socket JSON-RPC methods, errors, reconnect and isolation smoke.
- [Skills](skills/README.md) — project skill layout and loading.
- [Local evaluation](tools/local-eval/README.md) — auditable ACP runner and
  smoke harness.
- [简体中文](README.zh-CN.md) — Chinese project guide.
