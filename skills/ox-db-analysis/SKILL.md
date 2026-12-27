---
name: ox-db-analysis
description: Use when investigating ox.db contents, disk usage, missing subagents or shells, stale jobs, orphaned sessions, or session/job lifecycle anomalies in this ox project.
---

# ox.db analysis

Use this project-only skill for read-only forensic analysis of an ox database. The database can contain provider credentials, so never inspect or modify the production file directly.

## Run the bundled inspector

The reusable Rust inspector is `skills/ox-db-analysis/`. It depends on the current checkout's `crates/ox-db`, so it uses ox's actual Turso fork, FTS feature, schema migrations, and connection settings.

From the repository root, run it against a disposable copy. Prefer the installed `ox-db-analysis-inspect` binary on `PATH`; if it is unavailable, build the bundled helper as shown:

```sh
set -e
stamp=$(date +%Y%m%d-%H%M%S)
copy="$HOME/.ox/tmp/ox-db-analysis-$stamp"
mkdir -p "$copy"
cp -p "$HOME/.ox/ox.db" "$copy/ox.db"
for suffix in -wal -shm; do
  test ! -e "$HOME/.ox/ox.db$suffix" || cp -p "$HOME/.ox/ox.db$suffix" "$copy/ox.db$suffix"
done
if command -v ox-db-analysis-inspect >/dev/null 2>&1; then
  ox-db-analysis-inspect "$copy/ox.db" \
    --session-id 'session-id' \
    --from-ms 1760000000000 --to-ms 1760003600000 \
    'relevant-term' > "$copy/summary.tsv"
else
  checkout_root=$(pwd -P)
  digest=$(printf '%s' "$checkout_root" | shasum -a 256 | awk '{print $1}')
  target="/tmp/.cargo/ox/$digest/target"
  CARGO_TARGET_DIR="$target" CARGO_BUILD_BUILD_DIR="$target" \
    cargo run --manifest-path skills/ox-db-analysis/Cargo.toml --quiet -- \
    "$copy/ox.db" \
    --session-id 'session-id' \
    --from-ms 1760000000000 --to-ms 1760003600000 \
    'relevant-term' > "$copy/summary.tsv"
fi
```

The PATH binary must be built from this bundled source and the current checkout's `crates/ox-db`; do not substitute an unrelated system sqlite/Turso tool. `Db::open(path).await?` may apply migrations, so it is allowed only on the disposable copy and must be reported. The inspector prints stable TSV records (`META`, `TABLE`, `PAYLOAD`, `SESSION`, `MESSAGE`, `JOB`, `CHILD`, `EVENT`, `DELIVERY`) and redacts credential-like JSON keys. Payload searches require `--session-id <id>` or a closed time range using `--from-ms <milliseconds>` and `--to-ms <milliseconds>`; combine them when useful. An unscoped payload search is rejected. The helper scans only the selected indexed range, applies keyword matching on the Rust side, and stops after 1,000 total matching messages across all keywords; fixed inventory queries have their own output limits. Each range query has a Turso query timeout and fails closed on timeout or database errors rather than reporting partial success. Pass only bounded, relevant search terms; do not put secrets in command arguments because shell history may retain them.

## Safety boundary

1. Copy `~/.ox/ox.db` to a private temporary directory. Copy `ox.db-wal` and `ox.db-shm` too when present.
2. Open only the copy. Do not restart production ox.
3. Use the repository's Rust `ox-db` crate, not system `sqlite3`; Turso FTS internals are not portable to the system CLI.
4. The inspector uses `Db::open(path).await?` followed by `db.acquire().await?`; it rejects paths that are not exactly `<parent>/ox-db-analysis-<timestamp>/ox.db` before opening, but this naming guard is not proof that a file was copied. There is no `Db::connection()` API. `Db::open` may apply migrations, so this is allowed only on the disposable copy and must be reported.
5. After opening, keep queries read-only: `SELECT`/`PRAGMA` only. Never migrate production, `VACUUM`, delete, update, checkpoint, or change journal settings.
6. Never enumerate or query `__turso_internal_fts_*`; these Turso implementation details are not ordinary queryable tables. Do not add or use database FTS indexes for payload searches, and do not change the production schema.
7. Remove only temporary copies/helpers created for this investigation after extracting evidence.

## Minimum investigation

Record copy timestamp/bytes and `PRAGMA user_version`. List ordinary tables/indexes from `sqlite_master`, excluding `sqlite_%` and `__turso_internal_fts_*`; collect row counts. For payload attribution collect count, `sum(length(...))`, and maximum text/blob length for:

- `session_message.data`, `event.data`, `session_inbox.payload`, `session_pending.data`
- `mc_memory.content`, `mc_note.body`, `mc_compartments.facts/events`
- `job.metadata`, `automation.action/state`, `mc_dream_run.entries_json`

Text-byte sums are not exact page allocation: indexes, FTS segments, free pages, and WAL are separate contributors.

## Missing child / shell diagnosis

Find the session by ID or time first; payload keyword searches must use the bounded helper invocation above and cannot run without a session or time range. Correlate:

1. `session_v2`: parent and `parent_id` children.
2. `session_message`: chronological types, seq, and redacted payloads.
3. `event`: durable aggregate history.
4. `job`: session, kind (`subagent`/`shell`), status, times, generation, and metadata. Inspect `childSessionID` or `shellID`.
5. `session_inbox`/`session_pending`: queued or unsettled delivery.
6. `mc_tag`/`mc_drop` only when compaction matters.

Interpretation:

- Main message without child/job: never durably created, or evidence predates persistence; do not call it runner disappearance without runtime evidence.
- Child plus settled job: inspect completion message, inbox, and events for delivery loss.
- Running job but missing process/actor: stale durable state or recovery gap; compare logs/process list.
- Job metadata points to no child/session: inconsistent lifecycle.
- All records exist but UI lacks attachment: inspect UI/API attachment query and event delivery; do not create a second job owner.
- Recovery/backfill settling after parent moved on is not proof of the original wait bug.

## Reporting

Separate facts from hypotheses. Include copy path/time, production process untouched, exact IDs, timestamps, statuses, relevant redacted rows, and the smallest next diagnostic. Keep a stated time boundary (for example `15:10`) and separate post-boundary records. Never expose credentials, tokens, or large message bodies.
