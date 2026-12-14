//! Pure keyed-instruction state core (upstream `instructions/index.ts` +
//! `session/instruction-state.ts`), ox shape: the baseline is persisted per
//! session in the `kv` table under `instruction_baseline:{session_id}` so a
//! restart replays the original system[1] bytes, while the wire window is
//! folded from system-row metadata each step (a compacted-away delta
//! re-delivers).

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use anyhow::Context as _;
use ox_db::{Db, optional};
use ox_schema::id::now_millis;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::lock;
use crate::prompt::{self, Observed, ObservedValue, SourceValue};
use ox_schema::message::Message;

/// sha256 hex of the value's canonical JSON (`"null"` when absent). The hash
/// is persisted in delta-row metadata, so the algorithm must stay stable.
pub(crate) fn hash(value: Option<&SourceValue>) -> String {
    use sha2::Digest;
    let canonical = serde_json::to_string(&value).expect("SourceValue is serializable");
    digest_hex(&sha2::Sha256::digest(canonical.as_bytes()))
}

/// Lowercase hex of a SHA-256 digest. sha2 0.11's output type no longer
/// implements `LowerHex`, so the encoding is spelled out here; the digest
/// itself is unchanged and the persisted delta rows stay comparable.
pub(crate) fn digest_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What the model is believed to hold for one source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SourceState {
    /// Frozen at baseline creation — these bytes are what system[1] shows.
    pub initial_hash: String,
    pub initial_value: Option<SourceValue>,
    /// What the latest emitted delta asserts (starts equal to the initial state).
    pub delivered_hash: String,
    pub delivered_value: Option<SourceValue>,
}

/// Per-session frozen initial render + per-source state, persisted in `kv`
/// under [`baseline_key`]. The frozen render is replayed byte-for-byte after
/// a restart; only observed source changes produce a delta.
pub(crate) struct Baseline {
    /// Frozen system[1] bytes.
    pub initial_render: Arc<str>,
    pub sources: BTreeMap<String, SourceState>,
}

pub(crate) fn baseline(observed: &[Observed]) -> Baseline {
    let mut sources = BTreeMap::new();
    for source in observed {
        let value = observed_value_to_option(&source.value);
        let hash = hash(value);
        sources.insert(
            source.key.to_owned(),
            SourceState {
                initial_hash: hash.clone(),
                initial_value: value.cloned(),
                delivered_hash: hash,
                delivered_value: value.cloned(),
            },
        );
    }
    Baseline {
        initial_render: Arc::from(prompt::render_initial(observed)),
        sources,
    }
}

const BASELINE_VERSION: u32 = 1;

fn baseline_key(session_id: &str) -> String {
    format!("instruction_baseline:{session_id}")
}

/// Borrowing encoding view: seeding and delta persistence never copy the
/// frozen render text just to serialize it.
#[derive(Serialize)]
struct BaselineDtoRef<'a> {
    version: u32,
    initial_render: &'a str,
    sources: &'a BTreeMap<String, SourceState>,
}

#[derive(Deserialize)]
struct BaselineDto {
    version: u32,
    initial_render: String,
    sources: BTreeMap<String, SourceState>,
}

fn encode(baseline: &Baseline) -> anyhow::Result<String> {
    serde_json::to_string(&BaselineDtoRef {
        version: BASELINE_VERSION,
        initial_render: baseline.initial_render.as_ref(),
        sources: &baseline.sources,
    })
    .context("encode instruction baseline")
}

fn decode(raw: &str) -> anyhow::Result<Baseline> {
    let dto: BaselineDto = serde_json::from_str(raw).context("decode instruction baseline json")?;
    if dto.version != BASELINE_VERSION {
        anyhow::bail!(
            "unsupported instruction baseline version {} (expected {BASELINE_VERSION})",
            dto.version
        );
    }
    Ok(Baseline {
        initial_render: Arc::from(dto.initial_render),
        sources: dto.sources,
    })
}

async fn read_persisted(db: &Db, session_id: &str) -> anyhow::Result<Option<Baseline>> {
    let key = baseline_key(session_id);
    let conn = db
        .acquire()
        .await
        .context("acquire db for instruction baseline")?;
    let mut stmt = conn
        .prepare("SELECT value FROM kv WHERE key = ?1")
        .await
        .context("load instruction baseline")?;
    let row = optional(&mut stmt, [key.as_str()])
        .await
        .context("load instruction baseline")?;
    let Some(row) = row else {
        return Ok(None);
    };
    let raw: String = row
        .get::<String>(0)
        .context("read instruction baseline row")?;
    decode(&raw).map(Some)
}

async fn write_persisted(db: &Db, session_id: &str, encoded: &str) -> anyhow::Result<()> {
    let key = baseline_key(session_id);
    let now = now_millis();
    let conn = db
        .acquire()
        .await
        .context("acquire db for instruction baseline")?;
    conn.execute(
        "INSERT INTO kv (key, value, time_created, time_updated) VALUES (?1, ?2, ?3, ?3)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, time_updated = ?3",
        (key.as_str(), encoded, now),
    )
    .await
    .context("persist instruction baseline")?;
    Ok(())
}

pub(crate) fn cached_initial(
    baselines: &Mutex<HashMap<String, Baseline>>,
    session_id: &str,
) -> Option<Arc<str>> {
    let map = lock(baselines);
    map.get(session_id)
        .map(|baseline| Arc::clone(&baseline.initial_render))
}

/// Make sure the session has a baseline, loading the persisted snapshot into
/// the process map or seeding and persisting a fresh one from `observed`. An
/// unreadable or corrupt row is warned about and replaced by a fresh baseline:
/// this state is not a security gate, so failing open with a re-baseline is
/// required.
pub(crate) async fn ensure(
    db: &Db,
    baselines: &Mutex<HashMap<String, Baseline>>,
    session_id: &str,
    observed: &[Observed],
) -> Arc<str> {
    if let Some(initial) = cached_initial(baselines, session_id) {
        return initial;
    }
    let loaded = match read_persisted(db, session_id).await {
        Ok(loaded) => loaded,
        Err(error) => {
            tracing::warn!(
                session = %session_id,
                %error,
                "instruction baseline load failed; rebuilding"
            );
            None
        }
    };
    if let Some(baseline) = loaded {
        let initial = Arc::clone(&baseline.initial_render);
        let mut map = lock(baselines);
        if let Some(existing) = map.get(session_id) {
            return Arc::clone(&existing.initial_render);
        }
        map.insert(session_id.to_owned(), baseline);
        return initial;
    }
    let fresh = baseline(observed);
    let encoded = match encode(&fresh) {
        Ok(encoded) => Some(encoded),
        Err(error) => {
            tracing::warn!(
                session = %session_id,
                %error,
                "instruction baseline encode failed"
            );
            None
        }
    };
    let initial = Arc::clone(&fresh.initial_render);
    {
        let mut map = lock(baselines);
        if let Some(existing) = map.get(session_id) {
            return Arc::clone(&existing.initial_render);
        }
        map.insert(session_id.to_owned(), fresh);
    }
    if let Some(encoded) = encoded
        && let Err(error) = write_persisted(db, session_id, &encoded).await
    {
        tracing::warn!(
            session = %session_id,
            %error,
            "instruction baseline persist failed"
        );
    }
    initial
}

/// Read-only path (session generate): reuse the process baseline when present,
/// otherwise load a persisted snapshot into the map without writing the DB or
/// publishing events. A missing row leaves preview to render a fresh baseline.
pub(crate) async fn load_for_read(
    db: &Db,
    baselines: &Mutex<HashMap<String, Baseline>>,
    session_id: &str,
) {
    if lock(baselines).contains_key(session_id) {
        return;
    }
    match read_persisted(db, session_id).await {
        Ok(Some(baseline)) => {
            let mut map = lock(baselines);
            if !map.contains_key(session_id) {
                map.insert(session_id.to_owned(), baseline);
            }
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(
                session = %session_id,
                %error,
                "instruction baseline load failed; using fresh preview"
            );
        }
    }
}

/// Serialize the current baseline and write it to `kv` outside the baseline
/// lock; persistence failures only warn (the in-memory baseline stays valid).
///
/// Persistence assumes per-session serial application: the snapshot is taken
/// under the lock but written after releasing it, so concurrent updates to the
/// same session could persist an older snapshot over a newer one.
pub(crate) async fn persist(
    db: &Db,
    baselines: &Mutex<HashMap<String, Baseline>>,
    session_id: &str,
) {
    let encoded = {
        let map = lock(baselines);
        let Some(baseline) = map.get(session_id) else {
            return;
        };
        encode(baseline)
    };
    let encoded = match encoded {
        Ok(encoded) => encoded,
        Err(error) => {
            tracing::warn!(
                session = %session_id,
                %error,
                "instruction baseline encode failed"
            );
            return;
        }
    };
    if let Err(error) = write_persisted(db, session_id, &encoded).await {
        tracing::warn!(
            session = %session_id,
            %error,
            "instruction baseline persist failed"
        );
    }
}

/// `Present` → the value; `Removed`/`Unavailable` → absent for state purposes.
fn observed_value_to_option(value: &ObservedValue) -> Option<&SourceValue> {
    match value {
        ObservedValue::Present(v) => Some(v),
        ObservedValue::Removed | ObservedValue::Unavailable => None,
    }
}

/// Fold the visible window's system-row metadata into key → delivered hash
/// (`None` = removed). `boundary` is the compaction boundary index shared
/// with `build_chat_messages`; later rows win.
pub(crate) fn fold(messages: &[Message], boundary: usize) -> BTreeMap<String, Option<String>> {
    let mut folded = BTreeMap::new();
    for message in messages.iter().skip(boundary) {
        if let Message::System {
            metadata: Some(metadata),
            ..
        } = message
            && let Some(Value::Object(delta)) = metadata.get("instructions")
        {
            for (key, value) in delta {
                // `"removed"` is upstream's sentinel; a legacy `null` decodes
                // the same way. Anything that is not a string is a malformed
                // row, treated as removed.
                let decoded = match value.as_str() {
                    Some(REMOVED_SENTINEL) | None => None,
                    Some(hash) => Some(hash.to_owned()),
                };
                folded.insert(key.clone(), decoded);
            }
        }
    }
    folded
}

/// One pending instruction delta.
pub(crate) struct Delta {
    pub key: &'static str,
    /// New hash; `None` = the source is removed (upstream `Instruction.removed`).
    pub hash: Option<String>,
    pub value: Option<SourceValue>,
    pub text: String,
}

pub(crate) fn diff(
    observed: &[Observed],
    wire: &BTreeMap<String, Option<String>>,
    baseline: &Baseline,
) -> Vec<Delta> {
    let mut deltas = Vec::new();
    for source in observed {
        // A transient read failure says nothing about the source: keep what
        // the model already has (upstream `Unavailable`).
        if matches!(source.value, ObservedValue::Unavailable) {
            continue;
        }
        let current = observed_value_to_option(&source.value);
        let current_hash = hash(current);
        let state = baseline.sources.get(source.key);
        // What the model is believed to hold: the visible wire delta when one
        // survives in the window, else the frozen initial render.
        let believed_hash = match wire.get(source.key) {
            Some(Some(wire_hash)) => Cow::Borrowed(wire_hash.as_str()),
            Some(None) => Cow::Owned(hash(None)),
            None => match state {
                Some(state) => Cow::Borrowed(state.initial_hash.as_str()),
                None => Cow::Owned(hash(None)),
            },
        };
        if current_hash.as_str() == believed_hash.as_ref() {
            continue;
        }
        let (text, hash) = match &current {
            None => match prompt::removed_text(source.key) {
                // Removal text depends only on the source kind — deliverable even when
                // the baseline never held content (a restart after the file vanished).
                Some(text) => (text, None),
                None => continue, // date/env cannot be removed
            },
            Some(value) => {
                // Best-known previous content for the diff form: only a
                // surviving row that matches what we delivered tells us what
                // the model actually saw. Anything else (the delta was
                // compacted away, or a stale row survived a restart) falls
                // back to the frozen initial value / a full restatement, so
                // the model never gets a diff against content it may not hold.
                let previous = match wire.get(source.key) {
                    // The surviving row is exactly what we delivered: we know its content.
                    Some(w) if w.as_deref() == state.map(|s| s.delivered_hash.as_str()) => {
                        state.and_then(|s| s.delivered_value.as_ref())
                    }
                    // A stale row (e.g. after a restart): we cannot reconstruct what the
                    // model saw, so restate the current content in full.
                    Some(_) => None,
                    None => state.and_then(|s| s.initial_value.as_ref()),
                };
                (prompt::changed_text(value, previous), Some(current_hash))
            }
        };
        deltas.push(Delta {
            key: source.key,
            hash,
            value: current.cloned(),
            text,
        });
    }
    deltas
}

/// Read-only instruction decision for a fixed observation/history snapshot.
/// A missing baseline is local only; callers own publication and state changes.
pub(crate) struct Preview {
    pub initial: Arc<str>,
    pub deltas: Vec<Delta>,
}

pub(crate) fn preview(
    observed: &[Observed],
    rows: &[Message],
    existing: Option<&Baseline>,
) -> Result<Preview, prompt::BudgetExceeded> {
    let fresh;
    let baseline = match existing {
        Some(existing) => existing,
        None => {
            fresh = baseline(observed);
            &fresh
        }
    };
    let wire = fold(rows, super::step::compaction_boundary(rows.iter()));
    let deltas = diff(observed, &wire, baseline);
    for delta in &deltas {
        prompt::admit_rendered(delta.key, &delta.text)?;
    }
    Ok(Preview {
        initial: Arc::clone(&baseline.initial_render),
        deltas,
    })
}

/// Insert an update before the trailing user prompt, or after tool output.
/// Shared by live assembly and read-only generate; never writes a row.
pub(crate) fn insert_update(
    messages: &mut Vec<ox_llm::chat_completions::wire::ChatMessage>,
    text: Option<String>,
) {
    use ox_llm::chat_completions::wire::ChatMessage;
    if let Some(text) = text {
        let at = if matches!(messages.last(), Some(ChatMessage::User { .. })) {
            messages.len() - 1
        } else {
            messages.len()
        };
        messages.insert(at, ChatMessage::System { content: text });
    }
}

/// Delta texts joined for the wire (upstream `render`: `"\n\n"`).
pub(crate) fn render_updates(deltas: &[Delta]) -> String {
    deltas
        .iter()
        .map(|d| d.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Upstream `Instruction.removed` wire sentinel (`schema/src/instruction.ts:20`).
pub(crate) const REMOVED_SENTINEL: &str = "removed";

/// Encode deltas as the event/metadata `delta` record: source key → hash, or
/// `"removed"` (upstream `Instruction.Delta`).
pub(crate) fn delta_record(
    deltas: &[Delta],
) -> std::collections::BTreeMap<String, serde_json::Value> {
    deltas
        .iter()
        .map(|d| {
            (
                d.key.to_owned(),
                serde_json::Value::String(
                    d.hash
                        .clone()
                        .unwrap_or_else(|| REMOVED_SENTINEL.to_owned()),
                ),
            )
        })
        .collect()
}

/// The machine-readable source entries behind one delta (batch I / L6): the
/// projected system row's `instructionSources` metadata carries one entry per
/// instruction file (`global` = home file, `project` = ancestor chain) and
/// one `config` entry per non-file source, so replay/audit tooling never
/// string-matches paths. Removed sources carry no files: one key-only entry.
pub(crate) fn source_records(deltas: &[Delta]) -> Vec<ox_schema::event::InstructionSource> {
    deltas
        .iter()
        .flat_map(|delta| match &delta.value {
            Some(SourceValue::Files { files }) => files
                .iter()
                .map(|file| ox_schema::event::InstructionSource {
                    key: delta.key.to_owned(),
                    path: Some(file.path.clone()),
                    kind: Some(file.kind),
                })
                .collect::<Vec<_>>(),
            _ => {
                vec![ox_schema::event::InstructionSource {
                    key: delta.key.to_owned(),
                    path: None,
                    kind: Some(ox_schema::event::InstructionSourceKind::Config),
                }]
            }
        })
        .collect()
}

/// Record the emitted deltas into the baseline (delivered only; the frozen
/// initial state never moves).
pub(crate) fn apply(deltas: Vec<Delta>, baseline: &mut Baseline) {
    for delta in deltas {
        let state = baseline
            .sources
            .entry(delta.key.to_owned())
            .or_insert_with(|| SourceState {
                initial_hash: hash(None),
                initial_value: None,
                delivered_hash: hash(None),
                delivered_value: None,
            });
        state.delivered_hash = delta.hash.unwrap_or_else(|| hash(None));
        state.delivered_value = delta.value;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::{InstructionFile, KEY_INSTRUCTIONS};
    use ox_schema::event::InstructionSourceKind;

    const FILE_PATH: &str = "/project/AGENTS.md";

    fn file_value_with_kind(content: &str, kind: InstructionSourceKind) -> SourceValue {
        SourceValue::Files {
            files: vec![InstructionFile {
                path: FILE_PATH.to_owned(),
                content: content.to_owned(),
                kind,
            }],
        }
    }

    fn file_value(content: &str) -> SourceValue {
        file_value_with_kind(content, InstructionSourceKind::Project)
    }

    fn restored_file_value(content: &str) -> SourceValue {
        file_value_with_kind(content, InstructionSourceKind::Config)
    }

    fn file_observed(content: &str) -> Observed {
        Observed {
            key: KEY_INSTRUCTIONS,
            value: ObservedValue::Present(file_value(content)),
        }
    }

    fn wire_row(hash: &str) -> Message {
        let mut delta = BTreeMap::new();
        delta.insert(KEY_INSTRUCTIONS.to_owned(), Value::String(hash.to_owned()));
        let mut metadata = BTreeMap::new();
        metadata.insert(
            "instructions".to_owned(),
            Value::Object(delta.into_iter().collect()),
        );
        Message::System {
            id: "sys_delta".to_owned(),
            metadata: Some(metadata),
            time: ox_schema::message::TimeCreated { created: 0 },
            text: String::new(),
            description: None,
        }
    }

    fn restored_after_delivery() -> Baseline {
        let mut state = baseline(&[file_observed("one")]);
        let delivered = [file_observed("two")];
        let deltas = diff(&delivered, &BTreeMap::new(), &state);
        assert_eq!(deltas.len(), 1, "first source change emits one delta");
        apply(deltas, &mut state);
        let encoded = encode(&state).expect("encode delivered baseline");
        decode(&encoded).expect("decode delivered baseline")
    }

    async fn kv_value(db: &Db, session_id: &str) -> Option<String> {
        let key = baseline_key(session_id);
        let conn = db.acquire().await.expect("acquire memory db");
        let mut stmt = conn
            .prepare("SELECT value FROM kv WHERE key = ?1")
            .await
            .expect("prepare kv read");
        ox_db::optional(&mut stmt, [key.as_str()])
            .await
            .expect("query kv row")
            .map(|row| row.get::<String>(0).expect("decode kv value"))
    }

    #[test]
    fn baseline_json_roundtrip_preserves_initial_render_and_sources() {
        let original = baseline(&[file_observed("first")]);
        let encoded = encode(&original).expect("encode baseline");
        let restored = decode(&encoded).expect("decode baseline");

        assert_eq!(
            restored.initial_render.as_ref(),
            original.initial_render.as_ref(),
            "initial render must round-trip byte-for-byte"
        );
        assert_eq!(
            restored.sources.len(),
            original.sources.len(),
            "every source keyed state must round-trip"
        );
        let before = original
            .sources
            .get(KEY_INSTRUCTIONS)
            .expect("original source state");
        let after = restored
            .sources
            .get(KEY_INSTRUCTIONS)
            .expect("restored source state");
        assert_eq!(
            after.initial_hash, before.initial_hash,
            "initial hash must stay stable across restart"
        );
        assert_eq!(
            after.delivered_hash, before.delivered_hash,
            "delivered hash must stay stable across restart"
        );
        assert_eq!(
            after.initial_value,
            Some(restored_file_value("first")),
            "initial value content must survive while skipped kind defaults to Config"
        );
        assert_eq!(
            after.delivered_value,
            Some(restored_file_value("first")),
            "delivered value must survive while skipped kind defaults to Config"
        );

        let future = r#"{"version":999,"initial_render":"","sources":{}}"#;
        assert!(
            decode(future).is_err(),
            "an unsupported baseline version must be rejected for rebuild"
        );
    }

    #[test]
    fn restored_baseline_same_observation_produces_no_delta() {
        let observed = [file_observed("same")];
        let encoded = encode(&baseline(&observed)).expect("encode baseline");
        let restored = decode(&encoded).expect("decode baseline");

        let preview = preview(&observed, &[], Some(&restored)).expect("preview restored baseline");
        assert!(
            preview.deltas.is_empty(),
            "unchanged source after restore must not emit a delta, got {}",
            preview.deltas.len()
        );
        assert_eq!(
            preview.initial.as_ref(),
            restored.initial_render.as_ref(),
            "restored initial render must be reused byte-for-byte"
        );
    }

    #[test]
    fn restored_baseline_source_change_diffs_from_delivered_value() {
        let restored = restored_after_delivery();
        let delivered_hash = hash(Some(&file_value("two")));
        let rows = [wire_row(&delivered_hash)];

        let unchanged = [file_observed("two")];
        let same = preview(&unchanged, &rows, Some(&restored)).expect("preview unchanged source");
        assert!(
            same.deltas.is_empty(),
            "restored delivered source matching the surviving row must not emit a delta"
        );

        let changed = [file_observed("three")];
        let preview = preview(&changed, &rows, Some(&restored)).expect("preview changed source");
        assert_eq!(
            preview.initial.as_ref(),
            restored.initial_render.as_ref(),
            "source change must not rebuild system[1]"
        );
        assert!(
            preview.initial.contains("one") && !preview.initial.contains("three"),
            "system[1] must remain the restored initial render: {}",
            preview.initial
        );
        assert_eq!(
            preview.deltas.len(),
            1,
            "changed source must emit exactly one delta"
        );
        let delta = &preview.deltas[0];
        let expected = prompt::changed_text(&file_value("three"), Some(&file_value("two")));
        assert_eq!(
            delta.text, expected,
            "delta must diff against the delivered value"
        );
        assert_ne!(
            delta.text,
            prompt::changed_text(&file_value("three"), None),
            "delta must not restate the source from scratch"
        );
        assert_eq!(
            delta.hash,
            Some(hash(Some(&file_value("three")))),
            "delta must carry the current source hash"
        );
    }

    #[tokio::test]
    async fn ensure_persists_seed_and_restart_reuses_it_without_rewrite() {
        let db = Db::open_in_memory().await.expect("in-memory db");
        let session = "ses_restart";
        let first = Mutex::new(HashMap::new());
        let seeded = ensure(&db, &first, session, &[file_observed("one")]).await;
        assert!(
            seeded.contains("one"),
            "first process seeds system[1] from observed sources: {seeded}"
        );
        let stored = kv_value(&db, session)
            .await
            .expect("seed must be persisted in kv");
        let decoded = decode(&stored).expect("persisted baseline decodes");
        assert_eq!(
            decoded.initial_render.as_ref(),
            seeded.as_ref(),
            "kv row must hold the seeded initial render"
        );

        let second = Mutex::new(HashMap::new());
        let recovered = ensure(&db, &second, session, &[file_observed("changed")]).await;
        assert_eq!(
            recovered.as_ref(),
            seeded.as_ref(),
            "restart must replay the persisted baseline, not current observations"
        );
        assert_eq!(
            kv_value(&db, session).await.as_deref(),
            Some(stored.as_str()),
            "reusing the persisted baseline must not rewrite kv"
        );
    }

    #[tokio::test]
    async fn load_for_read_reuses_persisted_baseline_without_writing_kv() {
        let db = Db::open_in_memory().await.expect("in-memory db");
        let session = "ses_generate";
        let empty = Mutex::new(HashMap::new());
        load_for_read(&db, &empty, session).await;
        assert!(
            empty.lock().expect("baseline lock").is_empty(),
            "a missing baseline stays absent so generate previews a fresh render"
        );
        assert!(
            kv_value(&db, session).await.is_none(),
            "generate read must not create a kv row"
        );

        let seeded_map = Mutex::new(HashMap::new());
        let seeded = ensure(&db, &seeded_map, session, &[file_observed("one")]).await;
        let stored = kv_value(&db, session).await.expect("seeded row");
        let read_map = Mutex::new(HashMap::new());
        load_for_read(&db, &read_map, session).await;
        {
            let loaded = read_map.lock().expect("baseline lock");
            assert_eq!(
                loaded
                    .get(session)
                    .expect("persisted baseline loaded into process map")
                    .initial_render
                    .as_ref(),
                seeded.as_ref(),
                "read-only load must reuse the persisted system[1] bytes"
            );
        }
        assert_eq!(
            kv_value(&db, session).await.as_deref(),
            Some(stored.as_str()),
            "read-only load must not rewrite the persisted baseline"
        );
    }

    #[tokio::test]
    async fn corrupt_persisted_baseline_is_rebuilt_and_overwritten() {
        let db = Db::open_in_memory().await.expect("in-memory db");
        let session = "ses_corrupt";
        write_persisted(&db, session, "{not json")
            .await
            .expect("seed corrupt kv row");
        let baselines = Mutex::new(HashMap::new());
        let rebuilt = ensure(&db, &baselines, session, &[file_observed("fresh")]).await;
        assert!(
            rebuilt.contains("fresh"),
            "corrupt baseline must fail open to a fresh observation: {rebuilt}"
        );
        let stored = kv_value(&db, session)
            .await
            .expect("rebuilt baseline must overwrite kv");
        let decoded = decode(&stored).expect("rebuilt row is valid baseline json");
        assert_eq!(
            decoded.initial_render.as_ref(),
            rebuilt.as_ref(),
            "rebuilt kv row must match the in-memory baseline"
        );
    }

    #[tokio::test]
    async fn persist_writes_delivered_state_for_restart() {
        let db = Db::open_in_memory().await.expect("in-memory db");
        let session = "ses_persist";
        let baselines = Mutex::new(HashMap::new());
        let initial = ensure(&db, &baselines, session, &[file_observed("one")]).await;
        {
            let mut map = baselines.lock().expect("baseline lock");
            let baseline = map.get_mut(session).expect("seeded baseline");
            let deltas = diff(&[file_observed("two")], &BTreeMap::new(), baseline);
            apply(deltas, baseline);
        }
        persist(&db, &baselines, session).await;
        let stored = kv_value(&db, session).await.expect("persisted row");
        let decoded = decode(&stored).expect("decode persisted baseline");
        assert_eq!(
            decoded.initial_render.as_ref(),
            initial.as_ref(),
            "delta persistence must not rewrite the frozen initial render"
        );
        let state = decoded
            .sources
            .get(KEY_INSTRUCTIONS)
            .expect("restored source state");
        assert_eq!(
            state.initial_hash,
            hash(Some(&file_value("one"))),
            "initial hash must stay frozen"
        );
        assert_eq!(
            state.delivered_hash,
            hash(Some(&file_value("two"))),
            "delivered hash must advance with the applied delta"
        );
        assert_eq!(
            state.delivered_value,
            Some(restored_file_value("two")),
            "delivered value must be persisted for restart diffs"
        );
    }
}
