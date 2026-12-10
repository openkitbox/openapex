use anyhow::{Context as _, Result};
use serde_json::Value;

use ox_schema::message::Message;

/// The text of the newest user row, if the transcript has one. The goal gate
/// uses it as the default completion condition: the request that opened the
/// current turn. Synthetic messages are their own row type, so a harness steer
/// can never become the goal.
pub(crate) async fn last_user_text(db: &ox_db::Db, session_id: &str) -> Result<Option<String>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT id, data FROM session_message
             WHERE session_id = ?1 AND type = 'user'
             ORDER BY seq DESC LIMIT 1",
        )
        .await?;
    let Some(row) = ox_db::optional(&mut stmt, [session_id]).await? else {
        return Ok(None);
    };
    let id: String = row.get(0)?;
    let data: String = row.get(1)?;
    let mut value: Value = serde_json::from_str(&data).context("decode session_message.data")?;
    Message::merge_row_columns(&id, "user", &mut value);
    let message = decode_row_owned(value)?;
    Ok(match message {
        Message::User { prompt, .. } => Some(prompt.text),
        _ => None,
    })
}

/// The newest `limit` user/assistant rows, newest first. Reads only those
/// rows, so a check that looks at the last few turns stays cheap on long
/// sessions instead of decoding the whole transcript.
pub(crate) async fn recent_turns(
    db: &ox_db::Db,
    session_id: &str,
    limit: usize,
) -> Result<Vec<Message>> {
    let limit = i64::try_from(limit).context("recent_turns limit overflows i64")?;
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT id, type, data FROM session_message
             WHERE session_id = ?1 AND type IN ('user', 'assistant')
             ORDER BY seq DESC LIMIT ?2",
        )
        .await?;
    let mut rows = stmt.query((session_id, limit)).await?;
    let mut messages = Vec::new();
    while let Some(row) = rows.next().await? {
        let id: String = row.get(0)?;
        let kind: String = row.get(1)?;
        let data: String = row.get(2)?;
        let mut value: Value =
            serde_json::from_str(&data).context("decode session_message.data")?;
        Message::merge_row_columns(&id, &kind, &mut value);
        messages.push(decode_row_owned(value)?);
    }
    Ok(messages)
}

/// The two rows a settled subagent is judged by: its newest idle row and its
/// newest final-reply assistant row (per [`ox_tools::subagent::is_final_reply`]),
/// plus its newest synthetic row when that row carries a goal-exhaustion
/// marker. Either reply/idle row may be absent.
///
/// Rows stream newest first and every other row is dropped as soon as it is
/// decoded, so the read holds at most three messages however long the child
/// ran. Loading the whole child transcript here cost a full-transcript read
/// per finished subagent, and children settling together held several
/// transcripts at once. The answer equals scanning the full transcript from
/// the end, which is what the settle path did before. The synthetic row is
/// kept only when it carries the goal-exhaustion marker; other synthetics
/// (repeat reminders, output-limit steers) never reach the watcher.
pub(crate) async fn settled_tail(db: &ox_db::Db, session_id: &str) -> Result<Vec<Message>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT id, type, data FROM session_message
             WHERE session_id = ?1 AND type IN ('assistant', 'idle', 'synthetic')
             ORDER BY seq DESC",
        )
        .await?;
    let mut rows = stmt.query([session_id]).await?;
    let mut idle: Option<Message> = None;
    let mut reply: Option<Message> = None;
    let mut exhausted_note: Option<Message> = None;
    while let Some(row) = rows.next().await? {
        let kind: String = row.get(1)?;
        let wanted = match kind.as_str() {
            "idle" => idle.is_none(),
            "synthetic" => exhausted_note.is_none(),
            _ => reply.is_none(),
        };
        if !wanted {
            continue;
        }
        let id: String = row.get(0)?;
        let data: String = row.get(2)?;
        let mut value: Value =
            serde_json::from_str(&data).context("decode session_message.data")?;
        Message::merge_row_columns(&id, &kind, &mut value);
        let message = decode_row_owned(value)?;
        if matches!(message, Message::Idle { .. }) {
            idle = Some(message);
        } else if matches!(message, Message::Synthetic { .. }) && ticket_is_exhausted_note(&message)
        {
            exhausted_note = Some(message);
        } else if ox_tools::subagent::is_final_reply(&message) {
            reply = Some(message);
        }
        if idle.is_some() && reply.is_some() && exhausted_note.is_some() {
            break;
        }
    }
    // At most one of each kind, and both settle-path readers search by kind
    // (`child_outcome` the idle row, `final_text` the reply), so the order
    // of the two does not matter to either.
    Ok(reply
        .into_iter()
        .chain(exhausted_note)
        .chain(idle)
        .collect())
}

/// Whether `message` is the synthetic exhaustion marker the drain stamps on
/// a subagent turn whose unproductive streak ran out. The key is the engine's
/// [`crate::runner::goal::GOAL_EXHAUSTED_MARKER`]; the wake contract must not
/// drift from the producer, so the literal is read through that constant.
fn ticket_is_exhausted_note(message: &Message) -> bool {
    let Message::Synthetic { metadata, .. } = message else {
        return false;
    };
    metadata
        .as_ref()
        .and_then(|record| record.get(crate::runner::goal::GOAL_EXHAUSTED_MARKER))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// Load a session transcript above `floor`: rows with a greater ordinal. The
/// magic-context head stands in for everything at or below the floor it
/// reports, so the request carries only the live tail.
pub(crate) async fn load_history_after(
    db: &ox_db::Db,
    session_id: &str,
    floor: i64,
) -> Result<Vec<Message>> {
    rows_after(db, session_id, floor)
        .await?
        .into_iter()
        .map(|row| decode_row(&row))
        .collect()
}

/// The tail with the magic-context §N§ overlay applied: tags minted (stable
/// across passes), tag prefixes rendered beside each taggable item, and the
/// content of an applied drop replaced by its placeholder.
///
/// The live step request renders from this. Two readers need two projections of
/// the *same* rows — messages alone here, messages paired with their ordinals in
/// [`load_overlaid_tail_with_ordinals`] — and both take the overlay below, so the
/// historian's region can never render differently from the live request it is
/// prefixed onto.
pub(crate) async fn load_overlaid_tail(
    db: &ox_db::Db,
    session_id: &str,
    floor: i64,
) -> Result<Vec<Message>> {
    let mut rows: Vec<serde_json::Value> = rows_after_with_seq(db, session_id, floor)
        .await?
        .into_iter()
        .map(|(_, value)| value)
        .collect();
    apply_request_overlay(db, session_id, &mut rows).await?;
    rows.into_iter().map(decode_row_owned).collect()
}

/// The request tail using locally planned tags and locally applied preview drops.
pub(super) async fn preview_overlaid_tail(
    db: &ox_db::Db,
    session_id: &str,
    floor: i64,
    applied: &[u64],
) -> Result<Vec<Message>> {
    let mut rows = rows_after(db, session_id, floor).await?;
    let tags = crate::mctx::tagger::Tagger
        .preview(db, session_id, &rows)
        .await?;
    let mut drops = crate::mctx::tagger::drops(db, session_id).await?;
    for tag in applied {
        drops.insert(*tag, crate::mctx::tagger::DropState::Applied);
    }
    crate::mctx::tagger::apply_overlay(
        &mut rows,
        &tags,
        &drops,
        crate::mctx::tagger::OverlayMode::Request,
    );
    rows.into_iter().map(decode_row_owned).collect()
}

/// As [`load_overlaid_tail`], but every message keeps the ordinal it was loaded
/// at.
///
/// The historian needs the pairing because the start of the live render is
/// reported as a *position* in the row list
/// ([`compaction_boundary`](super::context::compaction_boundary)), while the
/// fold's region is sliced by ordinal: without it there is no way to map one to
/// the other. Everything else about the load — the window, the tag pass, the drop
/// overlay, the decode — is the same, so the rows stay byte-compatible with what
/// the live request rendered.
pub(crate) async fn load_overlaid_tail_with_ordinals(
    db: &ox_db::Db,
    session_id: &str,
    floor: i64,
) -> Result<Vec<(i64, Message)>> {
    let rows = rows_after_with_seq(db, session_id, floor).await?;
    // The overlay addresses rows by position, so the ordinals ride alongside it
    // and rejoin their rows after it.
    let (ordinals, mut values): (Vec<i64>, Vec<serde_json::Value>) = rows.into_iter().unzip();
    apply_request_overlay(db, session_id, &mut values).await?;
    ordinals
        .into_iter()
        .zip(values)
        .map(|(ordinal, value)| Ok((ordinal, decode_row_owned(value)?)))
        .collect()
}

/// The §N§ overlay applied in place to one window of row JSON: tags minted in
/// ordinal order, tag prefixes rendered beside each taggable item, and the
/// content of an applied drop replaced by its placeholder.
///
/// Shared by both loaders above so the two windows can never disagree about how
/// a row renders.
async fn apply_request_overlay(
    db: &ox_db::Db,
    session_id: &str,
    rows: &mut [serde_json::Value],
) -> Result<()> {
    let tags = crate::mctx::tagger::Tagger
        .assign(db, session_id, rows)
        .await
        .context("assign §N§ tags")
        .inspect_err(|error| {
            tracing::warn!(session = %session_id, error = %format_args!("{error:#}"), "tag assignment failed");
        })?;
    let drops = crate::mctx::tagger::drops(db, session_id)
        .await
        .context("load drops")?;
    crate::mctx::tagger::apply_overlay(
        rows,
        &tags,
        &drops,
        crate::mctx::tagger::OverlayMode::Request,
    );
    Ok(())
}

/// One `session_message` row as the decoded message JSON: the row's `data`
/// column with `id`/`type` merged back in, exactly the shape the tagger's
/// `part_path` addresses (`decode({ ...row.data, id, type })` upstream).
/// [`decode_row`] reads `id`/`type` off the same object.
async fn rows_after(
    db: &ox_db::Db,
    session_id: &str,
    floor: i64,
) -> Result<Vec<serde_json::Value>> {
    Ok(rows_after_with_seq(db, session_id, floor)
        .await?
        .into_iter()
        .map(|(_, value)| value)
        .collect())
}

/// As [`rows_after`], but each row is paired with its `seq` ordinal. The
/// historian addresses coverage by ordinal (`seq`), which the decoded message
/// JSON does not carry, so it reads the tail through this variant.
pub(crate) async fn rows_after_with_seq(
    db: &ox_db::Db,
    session_id: &str,
    floor: i64,
) -> Result<Vec<(i64, serde_json::Value)>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT id, type, data, seq FROM session_message
             WHERE session_id = ?1 AND seq > ?2 ORDER BY seq ASC",
        )
        .await?;
    let mut rows = stmt.query((session_id, floor)).await?;
    let mut values = Vec::new();
    while let Some(row) = rows.next().await? {
        let id: String = row.get(0)?;
        let kind: String = row.get(1)?;
        let data: String = row.get(2)?;
        let seq: i64 = row.get(3)?;
        // Parsed inside the loop, not after collecting the raw JSON: holding
        // every row's string and every row's value at once would double the
        // tail's footprint for the whole load.
        let mut value: serde_json::Value =
            serde_json::from_str(&data).context("decode session_message.data")?;
        Message::merge_row_columns(&id, &kind, &mut value);
        values.push((seq, value));
    }
    Ok(values)
}

pub(crate) fn decode_row(value: &serde_json::Value) -> Result<Message> {
    decode_row_owned(value.clone())
}

/// [`decode_row`] without the row copy.
///
/// Both tail loaders hold the whole transcript as JSON values already (the §N§
/// overlay is applied across rows before anything is decoded), so each row's
/// value is dead the moment it is decoded: merging `id`/`type` in place and
/// deserializing from the moved value keeps the tail from being copied a second
/// time on the way into [`Message`]s.
pub(crate) fn decode_row_owned(value: serde_json::Value) -> Result<Message> {
    if value
        .get("id")
        .and_then(serde_json::Value::as_str)
        .is_none()
    {
        anyhow::bail!("session_message row without an id");
    }
    if value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .is_none()
    {
        anyhow::bail!("session_message row without a type");
    }
    Ok(Message::from_merged_row(value)?)
}
