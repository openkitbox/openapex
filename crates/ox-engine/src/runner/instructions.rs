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

/// Append an update after the transcript, matching the persisted row's event
/// sequence order so this request and the next step's replay share the same
/// message order. Shared by live assembly and read-only generate; never writes
/// a row.
pub(crate) fn insert_update(
    messages: &mut Vec<ox_llm::chat_completions::wire::ChatMessage>,
    text: Option<String>,
) {
    use ox_llm::chat_completions::wire::ChatMessage;
    if let Some(text) = text {
        messages.push(ChatMessage::System { content: text });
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
