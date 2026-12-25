use anyhow::{Context as _, Result};
use serde_json::Value;

use ox_schema::message::Message;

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
        let kind: String = row.get(1)?;
        messages.push(decode_message_row(&row, &kind)?);
    }
    Ok(messages)
}

/// The two rows a settled subagent is judged by: its newest `idle` row and the
/// newest final-reply `assistant` row (per [`ox_tools::subagent::is_final_reply`])
/// within that round. Either may be absent.
///
/// Streams `assistant`, `idle`, and `user` newest first (`synthetic` rows are
/// excluded, and `user` rows project `''` instead of `data` to avoid copying
/// large payloads). Rows newer than the latest `idle` are ignored once `idle`
/// is found, and scanning stops at the round's `user` or prior `idle` boundary.
pub(crate) async fn settled_tail(db: &ox_db::Db, session_id: &str) -> Result<Vec<Message>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT id, type, CASE WHEN type = 'user' THEN '' ELSE data END
             FROM session_message
             WHERE session_id = ?1 AND type IN ('assistant', 'idle', 'user')
             ORDER BY seq DESC",
        )
        .await?;
    let mut rows = stmt.query([session_id]).await?;
    let mut idle: Option<Message> = None;
    let mut reply: Option<Message> = None;
    let mut unsettled_reply: Option<Message> = None;
    let mut unsettled_bounded = false;
    while let Some(row) = rows.next().await? {
        let kind: String = row.get(1)?;
        if idle.is_none() {
            match kind.as_str() {
                "idle" => idle = Some(decode_message_row(&row, &kind)?),
                "user" => unsettled_bounded = true,
                "assistant" if !unsettled_bounded && unsettled_reply.is_none() => {
                    let message = decode_message_row(&row, &kind)?;
                    if ox_tools::subagent::is_final_reply(&message) {
                        unsettled_reply = Some(message);
                    }
                }
                _ => {}
            }
            continue;
        }
        match kind.as_str() {
            "idle" | "user" => break,
            "assistant" => {
                let message = decode_message_row(&row, &kind)?;
                if ox_tools::subagent::is_final_reply(&message) {
                    reply = Some(message);
                    break;
                }
            }
            _ => {}
        }
    }
    let final_reply = if idle.is_some() {
        reply
    } else {
        unsettled_reply
    };
    let tail: Vec<Message> = final_reply.into_iter().chain(idle).collect();
    Ok(tail)
}

fn decode_message_row(row: &ox_db::turso::Row, kind: &str) -> Result<Message> {
    let id: String = row.get(0)?;
    let data: String = row.get(2)?;
    let mut value: Value = serde_json::from_str(&data).context("decode session_message.data")?;
    Message::merge_row_columns(&id, kind, &mut value);
    decode_row_owned(value)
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
        .map(decode_row_owned)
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
    let mut rows = rows_after(db, session_id, floor).await?;
    apply_request_overlay(db, session_id, &mut rows).await?;
    rows.into_iter().map(decode_row_owned).collect()
}

/// The request tail using locally planned tags and locally applied preview drops.
pub(crate) async fn preview_overlaid_tail(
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

/// As [`load_overlaid_tail`], with logical ordinals: a checkpoint stands at
/// the last message it replaced, all raw messages keep their real ordinals.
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
    let rows = logical_rows(db, session_id, floor).await?;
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
    Ok(logical_rows(db, session_id, floor)
        .await?
        .into_iter()
        .map(|(_, value)| value)
        .collect())
}

/// As in CheckpointWindow::read_prefix, read the latest checkpoint and its
/// tail in a single snapshot. Unlike a fold, replay includes unstable rows.
async fn logical_rows(db: &ox_db::Db, session_id: &str, floor: i64) -> Result<Vec<(i64, Value)>> {
    let conn = db.acquire().await?;
    conn.execute("BEGIN DEFERRED", ()).await?;
    let checkpoint = crate::mctx::budget::latest_checkpoint(&conn, session_id).await?;
    let mut values = Vec::new();
    let mut after = floor;
    let mut prefix = None;
    if let Some(mut checkpoint) = checkpoint {
        if checkpoint.covered > floor {
            after = checkpoint.covered;
            Message::merge_row_columns(&checkpoint.id, "compaction", &mut checkpoint.row);
            values.push((after, checkpoint.row));
        }
        if checkpoint.covered < checkpoint.physical {
            let served = (checkpoint.covered > floor).then_some(checkpoint.id);
            prefix = Some((checkpoint.physical, served));
        }
    }
    let mut rows = conn
        .query(
            "SELECT id, type, data, seq FROM session_message
         WHERE session_id = ?1 AND seq > ?2 AND type != 'compaction' ORDER BY seq ASC",
            (session_id, after),
        )
        .await?;
    while let Some(row) = rows.next().await? {
        values.push(merged_row(&row)?);
    }
    drop(rows);
    if let Some((physical, served)) = prefix {
        filter_prefix_replay(
            &conn,
            session_id,
            floor,
            physical,
            served.as_deref(),
            &mut values,
        )
        .await?;
    }
    conn.execute("COMMIT", ()).await?;
    Ok(values)
}

/// StepEnded can move an assistant past publication. Only the last request
/// has a verifiable origin, and Responses attaches its items to the last
/// assistant. Never fall back to an older chain or alter the durable rows.
async fn filter_prefix_replay(
    conn: &ox_db::turso::Connection,
    session: &str,
    floor: i64,
    physical: i64,
    checkpoint: Option<&str>,
    rows: &mut [(i64, Value)],
) -> Result<()> {
    use crate::mctx::budget::InputOrigin;
    use ox_llm::responses::REPLAY_KEY;
    let assistants = rows
        .iter_mut()
        .rev()
        .filter(|(_, row)| row["type"] == "assistant");
    for (index, (seq, row)) in assistants.enumerate() {
        if row["providerState"].get(REPLAY_KEY).is_none() {
            continue;
        }
        let origin = InputOrigin {
            assistant: row["id"].as_str().context("assistant without id")?,
            floor,
            checkpoint,
        };
        if index == 0
            && *seq > physical
            && origin.recorded_match(conn, session).await? == Some(true)
        {
            continue;
        }
        if let Some(state) = row["providerState"].as_object_mut() {
            state.remove(REPLAY_KEY);
        }
    }
    Ok(())
}

/// Physical archive scan. Historian continuity and checkpoint verification
/// use actual ordinals, not the summary's position in logical history.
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
        values.push(merged_row(&row)?);
    }
    Ok(values)
}

fn merged_row(row: &ox_db::turso::Row) -> Result<(i64, Value)> {
    let mut value: Value =
        serde_json::from_str(&row.get::<String>(2)?).context("decode session_message.data")?;
    Message::merge_row_columns(&row.get::<String>(0)?, &row.get::<String>(1)?, &mut value);
    Ok((row.get(3)?, value))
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
pub(crate) fn decode_row_owned(mut value: Value) -> Result<Message> {
    if value.get("id").and_then(Value::as_str).is_none() {
        anyhow::bail!("session_message row without an id");
    }
    let Some(kind) = value.get("type").and_then(Value::as_str) else {
        anyhow::bail!("session_message row without a type");
    };
    if kind == "assistant" {
        normalize_usage(value.get_mut("tokens"))?;
    }
    Ok(Message::from_merged_row(value)?)
}

/// Older rows may omit cache counters. Reject positional arrays before
/// serde can decode them as structs unseen by the named-field usage reader.
fn normalize_usage(tokens: Option<&mut Value>) -> Result<()> {
    let tokens = match tokens {
        None | Some(Value::Null) => return Ok(()),
        Some(Value::Object(tokens)) => tokens,
        Some(_) => anyhow::bail!("assistant tokens must be an object or null"),
    };
    match tokens.get_mut("cache") {
        None => {
            tokens.insert("cache".into(), serde_json::json!({"read":0,"write":0}));
        }
        Some(Value::Object(cache)) => {
            if !cache.contains_key("read") {
                cache.insert("read".into(), Value::from(0));
            }
            if !cache.contains_key("write") {
                cache.insert("write".into(), Value::from(0));
            }
        }
        Some(_) => anyhow::bail!("assistant tokens.cache must be an object"),
    }
    Ok(())
}

#[cfg(test)]
mod tests;
