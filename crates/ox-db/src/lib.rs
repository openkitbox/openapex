//! Storage layer: turso (SQLite-compatible, pure Rust, native async).
//!
//! [`Db`] owns the connection, its pragmas and the versioned schema; every
//! domain module owns the SQL for its own tables (see the crate's mctx/api
//! modules). Read with [`Db::acquire`], write with [`Db::acquire_write`] or
//! [`Db::begin`]. There is no query wrapper layer.
//!
//! The upstream-compatible table/column names are kept verbatim so the schema
//! stays recognisable against opencode v2's, but ox runs its own database file
//! and does not read or write the Bun server's.

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use tokio::sync::{Mutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};
use turso::{Builder, Connection};

/// The SQL driver, re-exported so domain crates can name its types
/// (`ox_db::turso::Row`, …) without declaring a dependency on it.
pub use turso;

#[cfg(test)]
mod tests;

/// Embedded upstream-compatible schema (opencode v2), migration version 1.
/// Idempotent within itself: every statement uses `IF NOT EXISTS` (so it is
/// safe to apply onto a DB the upstream Bun server already created).
const MIGRATION_V1: &str = r#"
CREATE TABLE IF NOT EXISTS event_sequence (
  aggregate_id text PRIMARY KEY,
  seq integer NOT NULL,
  owner_id text
);
CREATE TABLE IF NOT EXISTS event (
  id text PRIMARY KEY,
  aggregate_id text NOT NULL,
  seq integer NOT NULL,
  created integer DEFAULT 0 NOT NULL,
  type text NOT NULL,
  data text NOT NULL,
  FOREIGN KEY (aggregate_id) REFERENCES event_sequence(aggregate_id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS kv (
  key text PRIMARY KEY,
  value text NOT NULL,
  time_created integer NOT NULL,
  time_updated integer NOT NULL
);
-- Indexes verified against upstream packages/core/src/database/schema.gen.ts.
CREATE UNIQUE INDEX IF NOT EXISTS event_aggregate_seq_idx ON event (aggregate_id, seq);
CREATE INDEX IF NOT EXISTS event_aggregate_type_seq_idx ON event (aggregate_id, type, seq);
CREATE TABLE IF NOT EXISTS session_v2 (
  id text PRIMARY KEY,
  project_id text NOT NULL,
  workspace_id text,
  parent_id text,
  fork_session_id text,
  fork_boundary text,
  slug text NOT NULL,
  directory text NOT NULL,
  path text,
  title text,
  version text NOT NULL,
  share_url text,
  summary_additions integer,
  summary_deletions integer,
  summary_files integer,
  summary_diffs text,
  metadata text,
  cost real NOT NULL DEFAULT 0,
  tokens_input integer NOT NULL DEFAULT 0,
  tokens_output integer NOT NULL DEFAULT 0,
  tokens_reasoning integer NOT NULL DEFAULT 0,
  tokens_cache_read integer NOT NULL DEFAULT 0,
  tokens_cache_write integer NOT NULL DEFAULT 0,
  revert text,
  permission text,
  agent text,
  model text,
  time_created integer NOT NULL,
  time_updated integer NOT NULL,
  time_idle integer,
  time_viewed integer,
  idle_outcome text,
  time_compacting integer,
  time_archived integer,
  time_suspended integer,
  resume_attempts integer NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS session_v2_project_idx ON session_v2 (project_id);
CREATE INDEX IF NOT EXISTS session_v2_workspace_idx ON session_v2 (workspace_id);
CREATE INDEX IF NOT EXISTS session_v2_parent_idx ON session_v2 (parent_id);
CREATE INDEX IF NOT EXISTS session_v2_time_suspended_idx ON session_v2 (time_suspended) WHERE time_suspended IS NOT NULL;
CREATE TABLE IF NOT EXISTS session_message (
  id text PRIMARY KEY,
  session_id text NOT NULL REFERENCES session_v2(id) ON DELETE CASCADE,
  type text NOT NULL,
  seq integer NOT NULL,
  time_created integer NOT NULL,
  time_updated integer NOT NULL,
  data text NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS session_message_session_seq_idx ON session_message (session_id, seq);
CREATE INDEX IF NOT EXISTS session_message_session_type_seq_idx ON session_message (session_id, type, seq);
CREATE INDEX IF NOT EXISTS session_message_session_time_created_id_idx ON session_message (session_id, time_created, id);
CREATE INDEX IF NOT EXISTS session_message_time_created_idx ON session_message (time_created);
CREATE TABLE IF NOT EXISTS session_inbox (
  id text PRIMARY KEY,
  session_id text NOT NULL REFERENCES session_v2(id) ON DELETE CASCADE,
  type text NOT NULL,
  payload text NOT NULL,
  delivery text NOT NULL,
  enqueued_seq integer NOT NULL,
  time_created integer NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS session_inbox_session_enqueued_seq_idx ON session_inbox (session_id, enqueued_seq);
CREATE INDEX IF NOT EXISTS session_inbox_session_delivery_seq_idx ON session_inbox (session_id, delivery, enqueued_seq);
CREATE TABLE IF NOT EXISTS session_pending (
  id text PRIMARY KEY,
  session_id text NOT NULL REFERENCES session_v2(id) ON DELETE CASCADE,
  type text NOT NULL,
  data text NOT NULL,
  delivery text,
  admitted_seq integer NOT NULL,
  time_created integer NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS session_pending_session_admitted_seq_idx ON session_pending (session_id, admitted_seq);
CREATE INDEX IF NOT EXISTS session_pending_session_delivery_seq_idx ON session_pending (session_id, delivery, admitted_seq);
CREATE UNIQUE INDEX IF NOT EXISTS session_pending_session_compaction_idx ON session_pending (session_id) WHERE type = 'compaction';
"#;

/// magic-context tables (ox-owned, `mc_` prefix). JSON payloads are stored
/// as TEXT per project convention. Deliberately no foreign keys: rows are
/// keyed by session id and managed by the mctx layer itself, so deleting a
/// session must not silently depend on cascade order.
const MIGRATION_V2: &str = r#"
CREATE TABLE IF NOT EXISTS mc_frozen_state (
  session_id text PRIMARY KEY,
  state text NOT NULL,
  version integer NOT NULL
);
CREATE TABLE IF NOT EXISTS mc_compartments (
  id text PRIMARY KEY,
  session_id text NOT NULL,
  coverage_end text NOT NULL,
  importance real NOT NULL,
  tiers text NOT NULL,
  facts text NOT NULL,
  events text NOT NULL,
  created_at integer NOT NULL
);
CREATE TABLE IF NOT EXISTS mc_memory (
  id text PRIMARY KEY,
  project text NOT NULL,
  content text NOT NULL,
  category text NOT NULL,
  created_at integer NOT NULL,
  updated_at integer NOT NULL
);
CREATE TABLE IF NOT EXISTS mc_note (
  id text PRIMARY KEY,
  session_id text NOT NULL,
  title text NOT NULL,
  body text NOT NULL,
  status text NOT NULL,
  surface_condition text,
  created_at integer NOT NULL,
  updated_at integer NOT NULL
);
CREATE TABLE IF NOT EXISTS mc_historian_run (
  id text PRIMARY KEY,
  session_id text NOT NULL,
  state text NOT NULL,
  chunk_ref text,
  attempt integer NOT NULL,
  created_at integer NOT NULL
);
CREATE INDEX IF NOT EXISTS mc_compartments_session_idx ON mc_compartments (session_id);
CREATE INDEX IF NOT EXISTS mc_memory_project_idx ON mc_memory (project);
CREATE INDEX IF NOT EXISTS mc_note_session_idx ON mc_note (session_id);
CREATE INDEX IF NOT EXISTS mc_historian_run_session_idx ON mc_historian_run (session_id);
"#;

/// magic-context tag/drop tables (Task 3). `mc_tag` is the durable
/// §N§-tag ↔ message-part identity mapping: tags are per-session, minted in
/// arrival order, and STABLE across passes (the same item keeps its tag).
/// `digest` is the tagged content's FNV-1a hash as hex, so a re-tag can verify
/// identity cheaply (same content → same tag; changed content → the tag stays,
/// the digest is refreshed). `mc_drop` is the
/// ctx_reduce queue: rows start `state = 'queued'`, and `drain_drops` marks
/// them `'applied'` when the render pipeline consumes them (the rows are
/// kept so `ctx_expand` can report whether content is currently dropped).
const MIGRATION_V3: &str = r#"
CREATE TABLE IF NOT EXISTS mc_tag (
  session_id text NOT NULL,
  tag integer NOT NULL,
  message_id text NOT NULL,
  part_path text NOT NULL,
  digest text NOT NULL,
  PRIMARY KEY (session_id, tag)
);
CREATE TABLE IF NOT EXISTS mc_drop (
  session_id text NOT NULL,
  tag integer NOT NULL,
  reason text NOT NULL,
  state text NOT NULL DEFAULT 'queued',
  created_at integer NOT NULL,
  PRIMARY KEY (session_id, tag)
);
CREATE INDEX IF NOT EXISTS mc_tag_session_message_idx ON mc_tag (session_id, message_id);
"#;

/// magic-context memory lifecycle columns (Task 4). `mc_memory` gains the
/// archive lifecycle the reference has: archived rows stay `get`-able and
/// their `archive_reason` is kept (`"merged"` marks merge losers). Purely
/// additive (`ALTER TABLE ADD COLUMN`), so it applies onto any V3-stamped
/// database; fresh databases get the columns via V2 + this migration in
/// sequence — V2 itself stays byte-identical because it is already stamped
/// into existing databases.
const MIGRATION_V4: &str = r#"
ALTER TABLE mc_memory ADD COLUMN status text NOT NULL DEFAULT 'active';
ALTER TABLE mc_memory ADD COLUMN archive_reason text;
"#;

/// magic-context historian run lifecycle columns (Task 6a). `mc_historian_run`
/// gains the settle half the historian's durable "host" needs: `updated_at`
/// stamps the terminal transition (a run's duration is `updated_at -
/// created_at`, which no other column records) and `error` keeps the failure
/// text when a run settles `failed` (or is aborted at startup). Purely additive
/// (`ALTER TABLE ADD COLUMN`), so it applies onto any V4-stamped database; V4
/// itself stays byte-identical because it is already stamped.
const MIGRATION_V5: &str = r#"
ALTER TABLE mc_historian_run ADD COLUMN updated_at integer NOT NULL DEFAULT 0;
ALTER TABLE mc_historian_run ADD COLUMN error text;
"#;

/// magic-context side-channel columns (Task 6b). `mc_compartments` carried
/// `facts`/`events` columns from Task 1, but a compartment has no such fields in
/// the reference (`mc-store/src/lib.rs:583`) and the historian emits both
/// **once per run**, not per compartment: they are the run's memory-promotion
/// channel, so they belong on the run row that produced them. V6 therefore drops
/// the two dead columns and gives the run row the pair. The drops are safe on
/// any existing database: nothing ever wrote anything but the neutral `{}`/`[]`
/// placeholders into them.
///
/// `mc_compartments` is never empty in practice, so this is a real column drop,
/// not a table rewrite: SQLite drops a column in place when it is not indexed
/// and no view or partial index references it (neither column is).
const MIGRATION_V6: &str = r#"
ALTER TABLE mc_compartments DROP COLUMN facts;
ALTER TABLE mc_compartments DROP COLUMN events;
ALTER TABLE mc_historian_run ADD COLUMN facts text;
ALTER TABLE mc_historian_run ADD COLUMN events text;
"#;

/// The retrieval indexes behind `ctx_search` (Task 7), on turso.
///
/// turso indexes a *column* with a Tantivy-backed FTS index
/// (`CREATE INDEX … USING fts (cols)`), and the index follows every INSERT /
/// UPDATE / DELETE by itself. That is why there is no virtual table, no
/// trigger and no backfill-trigger maintenance here: the previous FTS5 design
/// needed nine triggers to keep a shadow table in step, and this needs none.
///
/// Sources are separated by indexing each source table, which replaces FTS5's
/// `UNINDEXED source` column. A compartment's searchable text is not a column
/// (`tiers` is JSON), so this migration adds one derived column, filled by the
/// single writer ([`crate::mctx::compartments`]) and backfilled here for rows
/// that predate it.
///
/// The backfill is an UPDATE, not an INSERT…SELECT: an upgraded database has
/// compartment rows whose new column is the empty default. `json_valid` guards
/// the malformed-JSON case, which raises in turso just as it does in SQLite.
const MIGRATION_V7: &str = r#"
ALTER TABLE mc_compartments ADD COLUMN search_text text NOT NULL DEFAULT '';
UPDATE mc_compartments SET search_text = CASE WHEN json_valid(tiers) THEN trim(
         COALESCE(json_extract(tiers, '$.title'), '') || ' ' ||
         COALESCE(json_extract(tiers, '$.p1'), '') || ' ' ||
         COALESCE(json_extract(tiers, '$.p2'), '') || ' ' ||
         COALESCE(json_extract(tiers, '$.p3'), '') || ' ' ||
         COALESCE(json_extract(tiers, '$.p4'), '')) ELSE '' END;
CREATE INDEX IF NOT EXISTS mc_memory_fts ON mc_memory USING fts (content);
CREATE INDEX IF NOT EXISTS mc_note_fts ON mc_note USING fts (title, body, surface_condition);
CREATE INDEX IF NOT EXISTS mc_compartments_fts ON mc_compartments USING fts (search_text);
"#;

/// The dreamer's per-`(project, task)` schedule state (Task 8). One row per
/// project and task — the same grain as the reference's
/// `task_schedule_state` (`storage-task-schedule.ts`) — holding everything the
/// interval scheduler needs to decide whether a task is due and to report how
/// its last run went:
///
/// - `last_run_at` is the START of the last *successful* run (the reference
///   stamps it from the start so work that lands during a run is not skipped;
///   see [`crate::mctx::dreamer`]). It is NULL until the first success, and a
///   failed or skipped run never moves it.
/// - `last_attempt_at` stamps every started run; together with
///   `consecutive_failures` it is the (simplified) retry bound: past
///   [`crate::mctx::dreamer::MAX_DREAM_FAILURES`] consecutive failures the row
///   is treated as the next interval slot rather than retried on every tick.
/// - `last_status`/`last_error` keep the terminal outcome and the failure
///   class plus message, so a failing task is diagnosable from the DB alone.
/// - `rotation_cursor` is the per-project category cursor for `curate`; it
///   lives here because it must survive restarts (a process-local cursor would
///   re-scan the same categories every boot).
///
/// The primary key is both the identity and the only index a lookup needs.
const MIGRATION_V8: &str = r#"
CREATE TABLE IF NOT EXISTS mc_dream_state (
  project text NOT NULL,
  task text NOT NULL,
  last_run_at integer,
  last_attempt_at integer NOT NULL DEFAULT 0,
  last_status text,
  last_error text,
  consecutive_failures integer NOT NULL DEFAULT 0,
  rotation_cursor integer NOT NULL DEFAULT 0,
  PRIMARY KEY (project, task)
);
"#;

/// The dreamer's own verification watermark (Task 8 follow-up). `updated_at`
/// answers "when was this memory written" and `verified_at` answers "when was
/// this memory last checked against the files it cites" — two different facts
/// that a single column cannot carry: banking a verification used to advance
/// `updated_at`, so a later content edit looked freshly verified, and a memory
/// that had never been checked looked checked.
///
/// `0` means never verified, which is what makes the verify task check a
/// memory's citations the first time it sees it. Additive, so it applies onto
/// any V8-stamped database.
const MIGRATION_V9: &str = r#"
ALTER TABLE mc_memory ADD COLUMN verified_at integer NOT NULL DEFAULT 0;
"#;

/// Stored memory vectors for semantic `ctx_search` (Task 10 follow-up).
///
/// Two columns, no timestamp: a row is "embedded for the current model" when
/// `embedding IS NOT NULL AND embedding_model = <identity>`, so a model change
/// (or a document prefix change, which is part of the identity) re-embeds by
/// the same test that fills a new row. Additive onto any V9 database.
const MIGRATION_V10: &str = r#"
ALTER TABLE mc_memory ADD COLUMN embedding BLOB;
ALTER TABLE mc_memory ADD COLUMN embedding_model TEXT;
"#;

/// The project-root `path` empty-string convention (session-list fix).
///
/// Upstream stores a root session's subpath as `''`, never NULL (`move.ts:89`
/// builds it with `path.relative`, which yields `''` at the root), and the TUI
/// lists sessions with `subpath=""` filters — so a NULL root path makes the
/// session list permanently empty. ox used to write NULL for roots; the
/// rewrite runs in [`Db::migrate`] after the static migrations because it
/// depends on whether a `project` table exists (a shared upstream DB narrows
/// the rewrite to rows whose directory equals the project worktree), and
/// SQLite raises "no such table" at prepare time, so static SQL cannot branch
/// on that.
const MIGRATION_V11: &str = r#""#;

/// One historian run per session, enforced by the database (context-budget
/// follow-up).
///
/// `claim_run` can then be a single `INSERT … ON CONFLICT DO NOTHING RETURNING
/// id`: no read-then-write window exists to lose, so two firings — in one
/// process or two over the same file — cannot both claim, and the constraint
/// survives any future caller that forgets the protocol.
///
/// The `UPDATE` comes first because the index cannot be built over duplicates,
/// and because a `running` row at migration time can only be a leftover: this
/// runs before the process serves anything, so no live run owns it.
const MIGRATION_V12: &str = r#"
UPDATE mc_historian_run
   SET state = 'aborted', error = 'superseded when the schema gained the claim index'
 WHERE state = 'running';
CREATE UNIQUE INDEX IF NOT EXISTS mc_historian_run_running_idx
    ON mc_historian_run (session_id) WHERE state = 'running';
"#;

/// V13: purge magic-context rows whose session no longer exists. The six
/// `mc_*` tables that carry a `session_id` and no foreign key were never
/// reached by the cascade from `session_v2`; deletions made before the
/// projector cleared them explicitly left orphans behind (28 `mc_tag` rows in
/// the production database). `mc_memory` is project-scoped and
/// `mc_dream_state` is (project, task)-scoped, so neither is touched.
///
/// The `event` index is part of the same retention pass: `event.created` is the
/// only key the replay-log sweep filters on, and without it the sweep scans the
/// whole log (114 MB in the production database).
const MIGRATION_V13: &str = r#"
DELETE FROM mc_compartments WHERE session_id NOT IN (SELECT id FROM session_v2);
DELETE FROM mc_tag WHERE session_id NOT IN (SELECT id FROM session_v2);
DELETE FROM mc_drop WHERE session_id NOT IN (SELECT id FROM session_v2);
DELETE FROM mc_historian_run WHERE session_id NOT IN (SELECT id FROM session_v2);
DELETE FROM mc_frozen_state WHERE session_id NOT IN (SELECT id FROM session_v2);
DELETE FROM mc_note WHERE session_id NOT IN (SELECT id FROM session_v2);
CREATE INDEX IF NOT EXISTS event_created_idx ON event (created);
"#;

/// V14: the memory selection weight (`importance`), fed by the dreamer's
/// classify task (see `.ox/plans/ox-context-management-backlog.md`, M1/M2).
///
/// The pinboard is a fixed prefix paid on every request, so which memories get
/// in is a budget decision; `importance` is the first sort key of that
/// decision (`ox-engine::mctx::memory::select_memories`). `0` is the
/// pre-classify value: every row ties, and selection falls back to the last
/// touch (`max(verified_at, updated_at)`). Purely additive, so it applies onto
/// any V13-stamped database.
const MIGRATION_V14: &str = r#"
ALTER TABLE mc_memory ADD COLUMN importance real NOT NULL DEFAULT 0;
"#;

/// V15: `session_v2.time_busy`, the start of the session's most recent
/// execution (upstream 2.2.3 `Session.Info.time.busy`, written by the
/// `session.execution.started` projection). Nullable and additive, so it applies
/// onto any V14-stamped database; sessions that never executed stay NULL.
const MIGRATION_V15: &str = r#"
ALTER TABLE session_v2 ADD COLUMN time_busy integer;
"#;

/// V16: provenance and dedup weight for `mc_memory`, written by the historian's
/// facts promotion (see `.ox/plans/2026-11-01-mctx-parity-gaps.md`, ③).
///
/// `seen_count` counts dedup hits: a promoted fact whose normalized form
/// matches an existing row bumps that row instead of inserting a duplicate.
/// `source` records where the row came from; the `'manual'` default describes
/// every pre-V16 row (written by hand or by the dreamer), and historian
/// promotion writes `'historian'`. Purely additive, so it applies onto any
/// V15-stamped database.
const MIGRATION_V16: &str = r#"
ALTER TABLE mc_memory ADD COLUMN seen_count integer NOT NULL DEFAULT 1;
ALTER TABLE mc_memory ADD COLUMN source text NOT NULL DEFAULT 'manual';
"#;

/// V17: rebuild the three mctx FTS indexes (V7) with turso's `ngram`
/// tokenizer so CJK text is searchable.
///
/// The default tokenizer splits on non-alphanumeric characters, and every Han
/// character is alphanumeric, so a whole Chinese run became one term; runs over
/// 40 bytes (about 13 characters) were dropped outright and a 2–4 character
/// query matched only a run equal to it. ngram(2, 3) indexes every 2- and
/// 3-character window, and queries pass through the same tokenizer.
///
/// Trade-offs, measured on a copy of the production database
/// (`.ox/plans/2026-11-01-mctx-parity-gaps.md`, R1/R2):
///
/// - ngram gives every gram position 0, so a quoted multi-gram query (what
///   `fts_match_expression` emits for each token) means "all of these grams
///   occur in the row", not strict adjacency. A phrase made of grams that
///   each occur but never side by side can match.
/// - `min_gram = 2` indexes no single characters, so a one-character query
///   (e.g. `锁`) recalls nothing; `min_gram = 1` would grow the index per
///   ASCII character too.
/// - English words are split into grams as well: BM25 still ranks whole-word
///   hits first, but the tail gains partial-word matches.
///
/// `DROP INDEX` + `CREATE INDEX … USING fts` is turso's rebuild path; the
/// CREATE backfills from the base table. Index names and columns are
/// unchanged, so an older binary still queries these indexes without error.
const MIGRATION_V17: &str = r#"
DROP INDEX IF EXISTS mc_memory_fts;
DROP INDEX IF EXISTS mc_note_fts;
DROP INDEX IF EXISTS mc_compartments_fts;
CREATE INDEX IF NOT EXISTS mc_memory_fts ON mc_memory USING fts (content) WITH (tokenizer = 'ngram', min_gram = 2, max_gram = 3);
CREATE INDEX IF NOT EXISTS mc_note_fts ON mc_note USING fts (title, body, surface_condition) WITH (tokenizer = 'ngram', min_gram = 2, max_gram = 3);
CREATE INDEX IF NOT EXISTS mc_compartments_fts ON mc_compartments USING fts (search_text) WITH (tokenizer = 'ngram', min_gram = 2, max_gram = 3);
"#;

/// V18: drop `mc_compartments_fts`; index `session_v2.directory`.
///
/// Every compartment query is scoped to one session (or one project
/// directory), but turso's FTS matches against the whole index before any
/// `WHERE` filter applies and keeps the index's segments resident across
/// statements. On a copy of the production database the warmed compartment
/// index held about 13 MB of heap and grew with every session ever folded,
/// while scanning one session's rows was faster (0.74 ms vs 1.53 ms warm) and
/// held nothing afterwards. The compartment lane of `ctx_search` therefore
/// reads its scope's rows through `mc_compartments_session_idx` (or the
/// directory index added here) and ranks them in Rust. `search_text` stays: it
/// is the scan's input. `mc_memory_fts` and `mc_note_fts` are unchanged.
///
/// Rollback: an older binary queries `fts_match(search_text, …)` and fails
/// without the index; recreate it with the `mc_compartments_fts` line of
/// `MIGRATION_V17` before running one.
const MIGRATION_V18: &str = r#"
DROP INDEX IF EXISTS mc_compartments_fts;
CREATE INDEX IF NOT EXISTS session_v2_directory_idx ON session_v2 (directory);
"#;

/// V19: `/connect`'s credential store, mirroring upstream opencode's
/// `credential` table (`packages/core/src/credential/sql.ts`, migration
/// `20260611192811_lush_chimera`) so a database written by either server stays
/// readable by the other. ox stores one active `key` row per integration.
/// No unique index on `integration_id`: upstream dropped that index in the
/// same migration, so adding one here would make upstream writes fail.
const MIGRATION_V19: &str = r#"
CREATE TABLE IF NOT EXISTS credential (
  id text PRIMARY KEY,
  integration_id text,
  label text NOT NULL,
  value text NOT NULL,
  connector_id text,
  method_id text,
  active integer,
  time_created integer NOT NULL,
  time_updated integer NOT NULL
);
"#;

/// V20: `mc_memory.last_used_at`, the last time a model retrieved the memory
/// through `ctx_search` or `ctx_memory get` (epoch ms, `0` = never; see
/// `.ox/plans/2026-11-06-mctx-usage-and-redaction.md`, D1/D2).
///
/// It is a selection tiebreak for the pinboard
/// (`ox-engine::mctx::memory::select_memories`), not a write and not a
/// verification: recording a use leaves `updated_at` and `verified_at`
/// untouched. Purely additive, so it applies onto any V19-stamped database.
const MIGRATION_V20: &str = r#"
ALTER TABLE mc_memory ADD COLUMN last_used_at integer NOT NULL DEFAULT 0;
"#;

/// V21: `mc_dream_state.fingerprints`, a JSON object of `key → fingerprint`
/// describing the input a task's last successful run saw (the dreamer's
/// dirty check; `curate` keys it by category). A task whose current input
/// fingerprints the same as the stored one skips its completion. `NULL` is
/// "nothing recorded" and reads as an empty object. Purely additive, so it
/// applies onto any V20-stamped database.
const MIGRATION_V21: &str = r#"
ALTER TABLE mc_dream_state ADD COLUMN fingerprints text;
"#;

/// V22: the upstream-compatible durable project identity table.
const MIGRATION_V22: &str = r#"
CREATE TABLE IF NOT EXISTS project (
  id text PRIMARY KEY,
  worktree text NOT NULL,
  vcs text,
  name text,
  icon_url text,
  icon_url_override text,
  icon_color text,
  time_created integer NOT NULL,
  time_updated integer NOT NULL,
  time_initialized integer,
  time_active integer NOT NULL DEFAULT 0,
  time_archived integer,
  sandboxes text NOT NULL,
  commands text
);
"#;

/// V23: durable background jobs owned by the tools layer.
const MIGRATION_V23: &str = r#"
CREATE TABLE IF NOT EXISTS job (
  id text PRIMARY KEY,
  session_id text NOT NULL,
  kind text NOT NULL,
  title text NOT NULL,
  status text NOT NULL,
  started integer NOT NULL,
  completed integer,
  metadata text NOT NULL DEFAULT '{}',
  generation integer NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS job_session_idx ON job (session_id, started);
CREATE INDEX IF NOT EXISTS job_status_idx ON job (status, started);
"#;

/// V24: unattended automations and their cross-process scheduler lease.
/// Columns mirror upstream `AutomationTable`; the lease is ox's SQLite
/// compare-and-swap replacement for the upstream leader doorbell.
const MIGRATION_V24: &str = r#"
CREATE TABLE IF NOT EXISTS automation (
  id text PRIMARY KEY,
  project_id text NOT NULL,
  session_id text,
  directory text NOT NULL,
  name text NOT NULL,
  trigger text NOT NULL,
  tz text NOT NULL,
  action text NOT NULL,
  status text NOT NULL DEFAULT 'active',
  next_due_at integer,
  expires_at integer,
  run_count integer NOT NULL DEFAULT 0,
  failures integer NOT NULL DEFAULT 0,
  last_run_at integer,
  last_message_id text,
  last_outcome text,
  last_output text,
  retry_at integer,
  state text,
  event_position text,
  time_created integer NOT NULL,
  time_updated integer NOT NULL
);
CREATE INDEX IF NOT EXISTS automation_project_idx ON automation (project_id);
CREATE INDEX IF NOT EXISTS automation_session_idx ON automation (session_id);
CREATE INDEX IF NOT EXISTS automation_active_idx ON automation (next_due_at) WHERE status = 'active';
CREATE TABLE IF NOT EXISTS automation_lease (
  name text PRIMARY KEY,
  owner text NOT NULL,
  token text NOT NULL,
  expires_at integer NOT NULL
);
"#;

/// V25: project-scoped saved permission approvals. Only `allow` is stored;
/// `action`/`resource` are the rule's matcher pair, and the uniqueness
/// constraint makes a repeated "always" an idempotent upsert.
const MIGRATION_V25: &str = r#"
CREATE TABLE IF NOT EXISTS permission_saved (
  id text PRIMARY KEY,
  project_id text NOT NULL,
  action text NOT NULL,
  resource text NOT NULL,
  time_created integer NOT NULL,
  time_updated integer NOT NULL,
  UNIQUE (project_id, action, resource)
);
CREATE INDEX IF NOT EXISTS permission_saved_project_idx ON permission_saved (project_id, action);
"#;

/// V26: supersession lineage for retired memories. `NULL` means the row was
/// not replaced; otherwise it holds the id of the memory that replaced it.
/// Purely additive: existing rows and read paths that do not select the
/// column are unchanged.
const MIGRATION_V26: &str = r#"
ALTER TABLE mc_memory ADD COLUMN superseded_by text;
"#;

/// V27: per-automation run timeout for code and shell actions. `NULL` means no
/// limit and existing rows keep that behavior.
const MIGRATION_V27: &str = r#"
ALTER TABLE automation ADD COLUMN timeout text;
"#;

/// V28: external ACP provider session bindings (`ox` session_id -> remote ACP
/// provider + session_id). Cascading delete keeps bindings clean when a local
/// session is removed.
const MIGRATION_V28: &str = r#"
CREATE TABLE IF NOT EXISTS acp_session (
  session_id text PRIMARY KEY REFERENCES session_v2(id) ON DELETE CASCADE,
  provider text NOT NULL,
  remote_session_id text NOT NULL,
  cwd text NOT NULL,
  remote_model text,
  remote_mode text,
  capabilities_json text,
  last_synced_seq integer NOT NULL DEFAULT 0,
  time_created integer NOT NULL,
  time_updated integer NOT NULL
);
CREATE INDEX IF NOT EXISTS acp_session_provider_idx ON acp_session (provider);
"#;

/// V29: archive retention lifecycle for `mc_memory` and dreamer run history.
///
/// `archived_at` records when a memory became archived (kept distinct from
/// `updated_at` so a post-archive bump does not reset retention). Historical
/// archived rows are backfilled from `updated_at` and have their `embedding`
/// BLOBs cleared immediately, because archived rows are never searched
/// semantically. `mc_dream_run` stores recent dreamer tick and manual runs for
/// observability and the HTTP control plane.
const MIGRATION_V29: &str = r#"
ALTER TABLE mc_memory ADD COLUMN archived_at integer;
UPDATE mc_memory
   SET archived_at = COALESCE(archived_at, updated_at),
       embedding = NULL,
       embedding_model = NULL
 WHERE status = 'archived';
CREATE TABLE IF NOT EXISTS mc_dream_run (
  id text PRIMARY KEY,
  trigger text NOT NULL,
  started_at integer NOT NULL,
  ended_at integer,
  status text NOT NULL,
  entries_json text NOT NULL DEFAULT '[]',
  merged integer NOT NULL DEFAULT 0,
  archived integer NOT NULL DEFAULT 0,
  purged integer NOT NULL DEFAULT 0,
  error text
);
CREATE INDEX IF NOT EXISTS mc_dream_run_started_idx ON mc_dream_run (started_at DESC);
"#;

/// V30: durable unattended authorization receipts. Missing receipts remain
/// fail-closed for rows created before this migration.
const MIGRATION_V30: &str = r#"
ALTER TABLE automation ADD COLUMN unattended_grant text;
"#;

/// V31: scheduler claim fencing. `NULL` identifies manual claims.
const MIGRATION_V31: &str = r#"
ALTER TABLE automation ADD COLUMN claim_lease_token text;
"#;

/// Versioned migrations, applied in order. `PRAGMA user_version` tracks how
/// far the database has been migrated; each migration runs in a transaction
/// that bumps `user_version` to its own version number.
const MIGRATIONS: &[(u32, &str)] = &[
    (1, MIGRATION_V1),
    (2, MIGRATION_V2),
    (3, MIGRATION_V3),
    (4, MIGRATION_V4),
    (5, MIGRATION_V5),
    (6, MIGRATION_V6),
    (7, MIGRATION_V7),
    (8, MIGRATION_V8),
    (9, MIGRATION_V9),
    (10, MIGRATION_V10),
    (11, MIGRATION_V11),
    (12, MIGRATION_V12),
    (13, MIGRATION_V13),
    (14, MIGRATION_V14),
    (15, MIGRATION_V15),
    (16, MIGRATION_V16),
    (17, MIGRATION_V17),
    (18, MIGRATION_V18),
    (19, MIGRATION_V19),
    (20, MIGRATION_V20),
    (21, MIGRATION_V21),
    (22, MIGRATION_V22),
    (23, MIGRATION_V23),
    (24, MIGRATION_V24),
    (25, MIGRATION_V25),
    (26, MIGRATION_V26),
    (27, MIGRATION_V27),
    (28, MIGRATION_V28),
    (29, MIGRATION_V29),
    (30, MIGRATION_V30),
    (31, MIGRATION_V31),
];

/// Async handle to the database.
///
/// Exclusive ownership invariant: at most one process has `ox.db` open for
/// writing at any moment. turso enforces this with an exclusive file lock
/// taken at open, and mctx crash recovery (`settle_running_runs`) plus the
/// startup migrations rely on it: both assume every run or row they find was
/// left by a process that is no longer running. Any switch that bypasses the
/// lock, including turning on `experimental_multiprocess_wal` in the future,
/// breaks mctx crash recovery and requires a redesign first, which is why
/// [`Db::open`] refuses to run with `LIMBO_DISABLE_FILE_LOCK` set.
#[derive(Clone)]
pub struct Db {
    database: turso::Database,
    /// Idle connections, ready to hand out. A pooled [`Connection`] serves one
    /// operation at a time: turso refuses concurrent use of a connection
    /// ("concurrent use forbidden" — a non-blocking check in its per-connection
    /// guard), so a connection cannot be shared the way a mutex-guarded
    /// `sqlite3*` can.
    idle: Arc<Mutex<Vec<Connection>>>,
    /// Caps live connections; each carries its own page cache.
    permits: Arc<Semaphore>,
    /// The ephemeral database file behind [`Db::open_in_memory`], deleted when
    /// the handle goes away.
    ephemeral: Option<Arc<EphemeralFile>>,
    /// Serialize autocommit writes and explicit transactions before checkout.
    write_gate: Arc<Mutex<()>>,
    cleanup: Arc<std::sync::Mutex<Cleanup>>,
}

#[derive(Default)]
struct Cleanup {
    handles: Vec<tokio::task::JoinHandle<Result<()>>>,
    completion: Option<tokio::sync::watch::Receiver<Option<Result<(), String>>>>,
}

/// Most connections ox will hold open at once.
const MAX_CONNECTIONS: usize = 8;

/// Connections kept for reuse after a burst. The rest are closed, releasing
/// their page caches: a single-user server's steady state is one reader plus
/// the occasional writer, and each idle connection costs memory (the reason
/// this server exists).
const MAX_IDLE: usize = 2;

/// Page-cache size in 4 KiB pages, per connection (`PRAGMA cache_size`).
///
/// turso's default is 2000 pages (8 MiB) per connection, and every pooled
/// connection carries its own copy — up to `MAX_CONNECTIONS` of them. Measured
/// on the real 671 MiB database replaying one turn's read set (11.9 MiB of
/// rows, sequential scan plus 500 point lookups): the default cost +12 MiB of
/// footprint, this value costs +4 MiB, and **the two are indistinguishable in
/// time** (21-25 ms for the scan, 4-5 ms for the lookups) because the pages
/// being read stay in the OS file cache either way. ox is a single-user agent
/// with a small working set, so the large cache buys nothing and costs
/// megabytes per connection.
///
/// This is turso's floor, not a preference: `update_cache_size` in
/// `turso_core/translate/pragma.rs` rewrites anything below
/// `CacheSize::MIN` (`MINIMUM_PAGE_CACHE_SIZE_IN_PAGES = 200`) to 200, so a
/// smaller number here would silently read back as 200 anyway.
pub const PAGE_CACHE_PAGES: i64 = 200;

/// turso_core's `ENV_DISABLE_FILE_LOCK` (io/common.rs): when set, turso opens
/// the database without its exclusive file lock.
const DISABLE_FILE_LOCK_ENV: &str = "LIMBO_DISABLE_FILE_LOCK";

/// Make the database file (and its `-wal` / `-shm` companions) owner-only.
///
/// The `credential` table holds provider API keys, so a world-readable
/// `ox.db` would hand them to every local user — a weaker posture than the
/// `0600` file this store replaced. A failure only warns: refusing to open a
/// database over a permission bit would cost the user their session, and the
/// warning names the file so it is fixable.
fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let mut targets = vec![path.to_path_buf()];
        for suffix in ["-wal", "-shm"] {
            targets.push(path.with_file_name(format!("{name}{suffix}")));
        }
        for target in targets {
            match std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => tracing::warn!(
                    path = %target.display(),
                    %error,
                    "could not restrict database permissions; provider keys may be readable by other users"
                ),
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

impl Db {
    /// Seal and await rollback cleanup after all database users have stopped.
    /// Callers must drop every borrowed connection before calling this method.
    pub async fn join_cleanup(&self) -> Result<()> {
        let mut completion = {
            let mut cleanup = self.cleanup.lock().unwrap_or_else(|p| p.into_inner());
            if cleanup.completion.is_none() {
                let handles = std::mem::take(&mut cleanup.handles);
                let (done, completion) = tokio::sync::watch::channel(None);
                // The supervisor retains handles even if a waiter is cancelled.
                tokio::spawn(async move {
                    let mut failure = None;
                    for handle in handles {
                        match handle.await {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => {
                                failure.get_or_insert_with(|| error.to_string());
                            }
                            Err(error) => {
                                failure.get_or_insert_with(|| error.to_string());
                            }
                        }
                    }
                    done.send_replace(Some(failure.map_or(Ok(()), Err)));
                });
                cleanup.completion = Some(completion);
            }
            cleanup
                .completion
                .as_ref()
                .expect("completion initialized above")
                .clone()
        };
        loop {
            if let Some(result) = completion.borrow_and_update().as_ref() {
                return result.clone().map_err(anyhow::Error::msg);
            }
            completion.changed().await?;
        }
    }

    /// Open (creating if needed) the database at `path` and apply migrations.
    /// Parent directories are created automatically.
    pub async fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // turso takes the path as a `&str`; a lossy conversion would silently
        // open a different file, so a non-UTF-8 path is an error.
        let Some(path_str) = path.to_str() else {
            anyhow::bail!("database path is not valid UTF-8: {}", path.display());
        };
        Self::open_path(path_str).await
    }

    /// Open a throwaway database (for tests and ephemeral runs).
    ///
    /// A file rather than `:memory:`: a turso in-memory database is one
    /// database *per connection*, so a pool of connections would each see an
    /// empty look-alike. The directory is removed when the handle drops.
    pub async fn open_in_memory() -> Result<Self> {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ox-db-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir)?;
        let ephemeral = Arc::new(EphemeralFile(dir.clone()));
        let mut db = Self::open_path(dir.join("ox.db").to_str().unwrap_or_default()).await?;
        db.ephemeral = Some(ephemeral);
        Ok(db)
    }

    async fn open_path(path: &str) -> Result<Self> {
        // turso skips its exclusive file lock whenever this variable is set
        // (`std::env::var(..).is_err()` gates `lock_file` in turso_core's
        // io/unix.rs). Checking `var_os` refuses even a non-UTF-8 value, so
        // the guard is at least as strict as turso's own test.
        if std::env::var_os(DISABLE_FILE_LOCK_ENV).is_some() {
            anyhow::bail!(
                "{DISABLE_FILE_LOCK_ENV} is set, refusing to open {path}: \
                 mctx crash recovery requires exclusive database ownership"
            );
        }
        // `experimental_index_method` is required for `CREATE INDEX … USING
        // fts`, which is how the search indexes are declared.
        let database = Builder::new_local(path)
            .experimental_index_method(true)
            .build()
            .await?;
        let db = Self {
            database,
            idle: Arc::new(Mutex::new(Vec::new())),
            permits: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            ephemeral: None,
            write_gate: Arc::new(Mutex::new(())),
            cleanup: Arc::new(std::sync::Mutex::new(Cleanup::default())),
        };
        db.migrate().await?;
        restrict_permissions(Path::new(path));
        Ok(db)
    }

    /// Borrow a connection for a read, without waiting for the write gate.
    ///
    /// The guard derefs to [`Connection`] and returns the connection to the
    /// pool on drop; holding it longer than a single operation is what makes
    /// concurrent use impossible.
    pub async fn acquire(&self) -> Result<Conn<'_>> {
        self.checkout(None).await
    }

    /// Borrow a connection for an autocommit write. Drop it before requesting
    /// another write or transaction: both wait for the same non-reentrant gate.
    pub async fn acquire_write(&self) -> Result<Conn<'_>> {
        // Queued writers must not consume the pool's read capacity.
        let gate = Arc::clone(&self.write_gate).lock_owned().await;
        self.checkout(Some(gate)).await
    }

    async fn checkout(&self, gate: Option<OwnedMutexGuard<()>>) -> Result<Conn<'_>> {
        let permit = Arc::clone(&self.permits)
            .acquire_owned()
            .await
            .map_err(|_| anyhow::anyhow!("connection pool closed"))?;
        let idle = {
            let mut idle = self.idle.lock().await;
            idle.pop()
        };
        let conn = match idle {
            Some(conn) => conn,
            None => self.connect().await?,
        };
        // A transaction left open by a writer that failed mid-way must not be
        // handed to the next user: statements would run inside it and either
        // commit with the next COMMIT or vanish with a later rollback.
        if !conn.is_autocommit()? {
            // `execute`, not `query`: turso answers a non-returning statement
            // sent through `query` with success and does nothing.
            conn.execute("ROLLBACK", ()).await?;
        }
        Ok(Conn {
            db: self,
            lease: Some(Lease {
                conn,
                _permit: permit,
                gate,
            }),
        })
    }

    /// One fresh connection with ox's pragmas. WAL is persistent in the file,
    /// but the busy timeout and foreign keys are per connection, so every
    /// connection sets them.
    async fn connect(&self) -> Result<Connection> {
        let conn = self.database.connect()?;
        conn.pragma_update("journal_mode", "'wal'").await?;
        // turso defaults to FULL (an fsync of the WAL on every COMMIT). The
        // event bus commits one transaction per durable event — around ten per
        // model step — so that fsync is the floor of every step's latency.
        // NORMAL syncs the WAL only at checkpoint: in WAL mode a power loss
        // can roll back the last few commits but never corrupts the file, and
        // every ox write is replayable (the next turn re-derives what a lost
        // event would have projected). Per connection, like the pragmas
        // around it.
        conn.pragma_update("synchronous", "NORMAL").await?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        conn.pragma_update("foreign_keys", "ON").await?;
        // Per connection, like the pragmas above: turso's 2000-page default is
        // 8 MiB that each pooled connection would otherwise keep resident.
        // See [`PAGE_CACHE_PAGES`] for the measurement.
        conn.pragma_update("cache_size", PAGE_CACHE_PAGES).await?;
        Ok(conn)
    }

    /// Begin a write transaction, waiting for any other writer.
    pub async fn begin(&self) -> Result<WriteTx<'_>> {
        let conn = self.acquire_write().await?;
        conn.execute("BEGIN IMMEDIATE", ()).await?;
        Ok(WriteTx { conn })
    }

    /// Apply pending migrations in version order. Each migration runs in a
    /// transaction that bumps `PRAGMA user_version`, so re-running is a no-op
    /// once the database is current. After the static migrations, the V11
    /// data rewrite runs (its SQL depends on whether a `project` table
    /// exists, which static migration SQL cannot branch on).
    pub async fn migrate(&self) -> Result<()> {
        let current = self.user_version().await?;
        for &(version, sql) in MIGRATIONS {
            if version <= current {
                continue;
            }
            let tx = self.begin().await?;
            tx.execute_batch(sql).await?;
            tx.pragma_update("user_version", version).await?;
            tx.commit().await?;
            tracing::info!(version, "applied db migration");
        }
        if current < 11 {
            self.backfill_root_paths().await?;
        }
        Ok(())
    }

    /// MIGRATION_V11's data rewrite: NULL root paths become `''` (see the
    /// constant's doc comment). Idempotent and bounded by the same
    /// `user_version < 11` gate as the static migrations.
    async fn backfill_root_paths(&self) -> Result<()> {
        let tx = self.begin().await?;
        // With a shared upstream `project` table, only a directory equal to
        // its project's worktree is a root; without one, every row's directory
        // is the synthetic project's root by construction. A subpath that
        // genuinely nests keeps its NULL (upstream also stores nested paths,
        // never NULL, so this branch is defensive for malformed rows only).
        if self.table_exists("project").await.unwrap_or(false) {
            tx.execute(
                "UPDATE session_v2 SET path = ''
                 WHERE path IS NULL
                   AND directory = (SELECT worktree FROM project WHERE project.id = session_v2.project_id)",
                (),
            )
            .await?;
        } else {
            tx.execute("UPDATE session_v2 SET path = '' WHERE path IS NULL", ())
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Current `PRAGMA user_version` (migration level).
    async fn user_version(&self) -> Result<u32> {
        let conn = self.acquire().await?;
        let mut stmt = conn.prepare("PRAGMA user_version").await?;
        let mut rows = stmt.query(()).await?;
        match rows.next().await? {
            Some(row) => Ok(row.get::<i64>(0)? as u32),
            None => Ok(0),
        }
    }

    /// Check whether a table exists.
    pub async fn table_exists(&self, name: &'static str) -> Result<bool> {
        let conn = self.acquire().await?;
        let mut stmt = conn
            .prepare("SELECT count(*) FROM sqlite_master WHERE type='table' AND name = ?1")
            .await?;
        let mut rows = stmt.query([name]).await?;
        match rows.next().await? {
            Some(row) => Ok(row.get::<i64>(0)? > 0),
            None => Ok(false),
        }
    }
}

/// Removes a throwaway database's directory on drop.
struct EphemeralFile(std::path::PathBuf);

impl Drop for EphemeralFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A pooled connection, borrowed for one operation.
pub struct Conn<'a> {
    db: &'a Db,
    lease: Option<Lease>,
}

// Move these together into cleanup. Field order closes the connection before
// releasing the permit and gate even if the task is cancelled before polling.
struct Lease {
    conn: Connection,
    _permit: OwnedSemaphorePermit,
    gate: Option<OwnedMutexGuard<()>>,
}

impl Lease {
    async fn rollback(
        self,
        idle: Arc<Mutex<Vec<Connection>>>,
        _ephemeral: Option<Arc<EphemeralFile>>,
    ) -> Result<()> {
        self.conn.execute("ROLLBACK", ()).await?;
        drop(self.gate);
        let mut idle = idle.lock().await;
        Self::recycle(self.conn, &mut idle);
        Ok(())
    }

    fn recycle(conn: Connection, idle: &mut Vec<Connection>) {
        if idle.len() < MAX_IDLE {
            idle.push(conn);
        }
    }
}

impl std::ops::Deref for Conn<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self
            .lease
            .as_ref()
            .expect("connection present until drop")
            .conn
    }
}

impl Drop for Conn<'_> {
    fn drop(&mut self) {
        let Some(lease) = self.lease.take() else {
            return;
        };
        let Ok(autocommit) = lease.conn.is_autocommit() else {
            // Never pool a connection whose transaction state is unknown.
            return;
        };
        if !autocommit {
            // The database lock outlives the caller on an error or cancellation.
            // Without a runtime, close the connection rather than pooling it.
            let Ok(handle) = tokio::runtime::Handle::try_current() else {
                return;
            };
            let task =
                handle.spawn(lease.rollback(Arc::clone(&self.db.idle), self.db.ephemeral.clone()));
            self.db
                .cleanup
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .handles
                .push(task);
            return;
        }
        // `try_lock` is enough: an idle slot is an optimisation.
        if let Ok(mut idle) = self.db.idle.try_lock() {
            Lease::recycle(lease.conn, &mut idle);
        }
    }
}

/// A write transaction. Its connection holds the gate through commit or rollback.
pub struct WriteTx<'a> {
    conn: Conn<'a>,
}

impl WriteTx<'_> {
    /// Commit and release the connection.
    pub async fn commit(self) -> Result<()> {
        self.conn.execute("COMMIT", ()).await?;
        Ok(())
    }

    /// Roll back and release the connection.
    pub async fn rollback(self) -> Result<()> {
        self.conn.execute("ROLLBACK", ()).await?;
        Ok(())
    }
}

impl std::ops::Deref for WriteTx<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.conn
    }
}

/// Read an optional row from a prepared statement.
///
/// turso reports "no rows" as an error variant rather than an empty stream, and
/// 33 rusqlite call sites used `OptionalExtension::optional` for exactly this
/// distinction. Keeping it in one place is what makes that distinction
/// impossible to get wrong: a real error must not be read as an absent row.
pub async fn optional(
    stmt: &mut turso::Statement,
    params: impl turso::IntoParams,
) -> Result<Option<turso::Row>> {
    match stmt.query_row(params).await {
        Ok(row) => Ok(Some(row)),
        Err(turso::Error::QueryReturnedNoRows) => Ok(None),
        Err(error) => Err(error.into()),
    }
}
