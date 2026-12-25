use serde_json::json;

use crate::mctx::budget;
use crate::mctx::budget::InputOrigin;
use crate::runner::step::context::{responses_compacted, responses_replay_state};

use super::*;

async fn late_assistant() -> Result<ox_db::Db> {
    let db = ox_db::Db::open_in_memory().await?;
    let conn = db.acquire().await?;
    conn.execute("INSERT INTO session_v2 (id, project_id, slug, directory, version, time_created, time_updated) VALUES ('s','p','s','/test','1',1,1)", ()).await?;
    // As after fork/import: StepEnded moved the assistant past the fold,
    // and the session's request origin was not copied.
    let checkpoint = json!({
        "time":{"created":3},"reason":"idle","status":"completed","summary":"folded","recent":"",
        "providerState":{"ox.fold.covered-through.v1":1,"ox.responses.compacted.v1":true}
    });
    let assistant = json!({
        "time":{"created":2,"completed":4},"agent":"apex","model":{"id":"m","providerID":"p"},
        "content":[],"tokens":{"input":95000,"output":1,"reasoning":0},
        "providerState":{(ox_llm::responses::REPLAY_KEY):{
            "provider":"p","endpoint":"url","protocol_marker":"responses","model":"m",
            "items":[{"id":"native"}],"input_fingerprint":"hash","input_len":1
        }}
    });
    conn.execute(
        "INSERT INTO session_message (id,session_id,type,seq,time_created,time_updated,data) VALUES
        ('u','s','user',1,1,1,'{}'),('c','s','compaction',3,3,3,?1),('a','s','assistant',4,2,4,?2)",
        (checkpoint.to_string(), assistant.to_string()),
    )
    .await?;
    drop(conn);
    Ok(db)
}

#[tokio::test]
async fn late_assistant_usage_requires_origin_for_a_marked_prefix() -> Result<()> {
    let db = late_assistant().await?;
    let checkpoint = Some((1, "c"));
    assert_eq!(budget::live_report(&db, "s", 0, checkpoint).await?, None);
    assert_eq!(budget::live_report(&db, "s", 1, None).await?, None);
    InputOrigin {
        assistant: "a",
        floor: 0,
        checkpoint: Some("c"),
    }
    .record(&db, "s")
    .await?;
    let report = budget::live_report(&db, "s", 0, checkpoint).await?;
    assert_eq!(report.map(|report| report.input), Some(95_000));
    Ok(())
}

#[tokio::test]
async fn late_assistant_replay_requires_the_rendered_prefix() -> Result<()> {
    let db = late_assistant().await?;
    let mut origin = InputOrigin {
        assistant: "a",
        floor: 0,
        checkpoint: None,
    };
    for checkpoint in [None, Some("previous"), Some("c")] {
        if checkpoint.is_some() {
            origin.checkpoint = checkpoint;
            origin.record(&db, "s").await?;
        }
        let messages = load_history_after(&db, "s", 0).await?;
        assert!(
            responses_compacted(&messages),
            "keep the chained-mode barrier"
        );
        assert_eq!(
            responses_replay_state(&messages).is_some(),
            checkpoint == Some("c"),
            "replay must match the rendered prefix, got origin {checkpoint:?}"
        );
    }
    // The head absorbed the checkpoint. A fresh response on that head
    // has no visible checkpoint id, but still has a recorded floor.
    assert!(responses_replay_state(&load_history_after(&db, "s", 1).await?).is_none());
    origin.floor = 1;
    origin.checkpoint = None;
    origin.record(&db, "s").await?;
    assert!(responses_replay_state(&load_history_after(&db, "s", 1).await?).is_some());
    Ok(())
}

#[tokio::test]
async fn projected_tail_matches_live_preview_and_leaves_archive_physical() -> Result<()> {
    let db = ox_db::Db::open_in_memory().await?;
    let conn = db.acquire().await?;
    conn.execute("INSERT INTO session_v2 (id, project_id, slug, directory, version, time_created, time_updated) VALUES ('s','p','s','/test','1',1,1)", ()).await?;
    for (seq, marker) in [
        (1, None),
        (3, None),
        (5, None),
        (6, Some(1)),
        (7, Some(3)),
        (9, None),
    ] {
        if seq == 6 {
            // A tag minted before the first fold still addresses its original row.
            load_overlaid_tail(&db, "s", 0).await?;
        }
        let (kind, data) = match marker {
            Some(covered) => (
                "compaction",
                serde_json::json!({"time":{"created":1},"reason":"idle","status":"completed","summary":"folded","recent":"","providerState":{"ox.fold.covered-through.v1":covered}}),
            ),
            None if seq == 5 => (
                "assistant",
                serde_json::json!({
                    "time":{"created":1},"agent":"apex","model":{"id":"m","providerID":"p"},
                    "content":[],"providerState":{(ox_llm::responses::REPLAY_KEY):"stale"}
                }),
            ),
            None => (
                "user",
                serde_json::json!({"time":{"created":1},"text":format!("user{seq}")}),
            ),
        };
        conn.execute("INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES (?1,'s',?2,?3,1,1,?4)", (format!("m{seq}"),kind,seq,data.to_string())).await?;
    }
    drop(conn);
    let live = load_overlaid_tail_with_ordinals(&db, "s", 0).await?;
    assert_eq!(
        live.iter()
            .map(|(seq, m)| (*seq, m.id()))
            .collect::<Vec<_>>(),
        [(3, "m7"), (5, "m5"), (9, "m9")]
    );
    let preview = preview_overlaid_tail(&db, "s", 0, &[]).await?;
    assert!(
        preview.iter().eq(live.iter().map(|(_, m)| m)),
        "live and preview must apply the same tags and order"
    );
    assert!(
        matches!(crate::mctx::tagger::recover(&db, "s", 1).await?,
        Some(crate::mctx::tagger::Recovered::Found { content, .. }) if content == "user1"),
        "ctx_expand must still reach the covered raw prompt"
    );
    let above = load_history_after(&db, "s", 3).await?;
    assert_eq!(
        above.iter().map(Message::id).collect::<Vec<_>>(),
        ["m5", "m9"]
    );
    let raw = rows_after_with_seq(&db, "s", 0).await?;
    assert_eq!(
        raw.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(),
        [1, 3, 5, 6, 7, 9]
    );
    assert_eq!(
        raw[2].1["providerState"][ox_llm::responses::REPLAY_KEY],
        "stale"
    );
    assert!(
        matches!(&above[0], Message::Assistant(item) if item.provider_state.as_ref().is_none_or(|state| !state.contains_key(ox_llm::responses::REPLAY_KEY))),
        "native chaining must not cross the checkpoint"
    );
    Ok(())
}

async fn seed_session_rows(rows: &[(&str, &str, String)]) -> Result<ox_db::Db> {
    let db = ox_db::Db::open_in_memory().await?;
    let conn = db.acquire().await?;
    conn.execute(
        "INSERT INTO session_v2 (id, project_id, slug, directory, version, time_created, time_updated)
         VALUES ('s', 'p', 's', '/test', '1', 1, 1)",
        (),
    )
    .await?;
    for (index, (id, kind, data)) in rows.iter().enumerate() {
        let seq = i64::try_from(index + 1)?;
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data)
             VALUES (?1, 's', ?2, ?3, 1, 1, ?4)",
            (*id, *kind, seq, data.as_str()),
        )
        .await?;
    }
    drop(conn);
    Ok(db)
}

fn user_data(text: &str) -> String {
    json!({"time": {"created": 1}, "text": text}).to_string()
}

fn assistant_text_data(text: &str) -> String {
    json!({
        "time": {"created": 1, "completed": 2},
        "agent": "explore",
        "model": {"id": "m", "providerID": "p"},
        "content": [{"type": "text", "text": text}]
    })
    .to_string()
}

fn assistant_tool_only_data() -> String {
    json!({
        "time": {"created": 1, "completed": 2},
        "agent": "explore",
        "model": {"id": "m", "providerID": "p"},
        "content": [{
            "type": "tool",
            "id": "call-1",
            "name": "read",
            "state": {
                "status": "completed",
                "input": {},
                "content": [{"type": "text", "text": "file contents"}]
            },
            "time": {"created": 1, "completed": 2}
        }]
    })
    .to_string()
}

fn idle_data() -> String {
    json!({"time": {"created": 1}, "outcome": "succeeded"}).to_string()
}

#[tokio::test]
async fn settled_tail_returns_final_text_and_idle_for_single_round() -> Result<()> {
    let db = seed_session_rows(&[
        ("u1", "user", user_data("inspect files")),
        ("a1", "assistant", assistant_tool_only_data()),
        ("a2", "assistant", assistant_text_data("round 1 summary")),
        ("i1", "idle", idle_data()),
    ])
    .await?;
    let tail = settled_tail(&db, "s").await?;
    let ids: Vec<&str> = tail.iter().map(Message::id).collect();
    assert_eq!(
        ids,
        ["a2", "i1"],
        "expected final reply and idle, got {ids:?}"
    );
    Ok(())
}

#[tokio::test]
async fn settled_tail_does_not_leak_previous_round_when_resumed_round_has_no_text() -> Result<()> {
    let db = seed_session_rows(&[
        ("u1", "user", user_data("round 1")),
        ("a1", "assistant", assistant_text_data("round 1 answer")),
        ("i1", "idle", idle_data()),
        ("u2", "user", user_data("round 2")),
        ("a2", "assistant", assistant_tool_only_data()),
        ("a3", "assistant", assistant_text_data("   ")),
        ("i2", "idle", idle_data()),
    ])
    .await?;
    let tail = settled_tail(&db, "s").await?;
    let ids: Vec<&str> = tail.iter().map(Message::id).collect();
    assert_eq!(
        ids,
        ["i2"],
        "round 2 without final text must not leak a1, got {ids:?}"
    );
    Ok(())
}

#[tokio::test]
async fn settled_tail_stops_at_user_boundary_when_prior_round_lacked_idle() -> Result<()> {
    let db = seed_session_rows(&[
        ("u1", "user", user_data("round 1")),
        ("a1", "assistant", assistant_text_data("before shutdown")),
        ("u2", "user", user_data("round 2 after restart")),
        ("a2", "assistant", assistant_tool_only_data()),
        ("i2", "idle", idle_data()),
    ])
    .await?;
    let tail = settled_tail(&db, "s").await?;
    let ids: Vec<&str> = tail.iter().map(Message::id).collect();
    assert_eq!(
        ids,
        ["i2"],
        "user2 must bound round 2 even when round 1 had no idle row, got {ids:?}"
    );
    Ok(())
}

#[tokio::test]
async fn settled_tail_ignores_unsettled_successor_round_after_latest_idle() -> Result<()> {
    let db = seed_session_rows(&[
        ("u1", "user", user_data("round 1")),
        ("a1", "assistant", assistant_text_data("round 1")),
        ("i1", "idle", idle_data()),
        ("u2", "user", user_data("round 2")),
        ("a2", "assistant", assistant_text_data("round 2 partial")),
    ])
    .await?;
    let tail = settled_tail(&db, "s").await?;
    let ids: Vec<&str> = tail.iter().map(Message::id).collect();
    assert_eq!(
        ids,
        ["a1", "i1"],
        "unsettled successor rows above i1 must not replace a1, got {ids:?}"
    );
    Ok(())
}

#[tokio::test]
async fn settled_tail_ignores_synthetic_rows_and_oversized_user_payloads() -> Result<()> {
    let huge_user_payload = format!("oversized-user-blob:{}", "x".repeat(256 * 1024));
    let dummy_synthetic_payload = format!("undecoded-synthetic:{}", "y".repeat(64 * 1024));
    let db = seed_session_rows(&[
        ("u1", "user", huge_user_payload.clone()),
        ("a1", "assistant", assistant_text_data("round 1 answer")),
        ("s1", "synthetic", dummy_synthetic_payload.clone()),
        ("i1", "idle", idle_data()),
        ("u2", "user", huge_user_payload),
        ("s2", "synthetic", dummy_synthetic_payload),
        ("a2", "assistant", assistant_tool_only_data()),
        ("i2", "idle", idle_data()),
    ])
    .await?;
    let tail = settled_tail(&db, "s").await?;
    let ids: Vec<&str> = tail.iter().map(Message::id).collect();
    assert_eq!(
        ids,
        ["i2"],
        "synthetic and oversized user rows must not be decoded or leak a1, got {ids:?}"
    );
    Ok(())
}

#[tokio::test]
async fn settled_tail_falls_back_within_latest_user_round_when_no_idle_exists() -> Result<()> {
    let single = seed_session_rows(&[
        ("u1", "user", user_data("round 1")),
        ("a1", "assistant", assistant_text_data("unsettled reply")),
    ])
    .await?;
    let single_tail = settled_tail(&single, "s").await?;
    let single_ids: Vec<&str> = single_tail.iter().map(Message::id).collect();
    assert_eq!(
        single_ids,
        ["a1"],
        "zero-idle transcript should fall back to latest round reply, got {single_ids:?}"
    );

    let bounded = seed_session_rows(&[
        ("u1", "user", user_data("round 1")),
        ("a1", "assistant", assistant_text_data("stale round 1")),
        ("u2", "user", user_data("round 2")),
        ("a2", "assistant", assistant_tool_only_data()),
    ])
    .await?;
    let bounded_tail = settled_tail(&bounded, "s").await?;
    let bounded_ids: Vec<&str> = bounded_tail.iter().map(Message::id).collect();
    assert!(
        bounded_ids.is_empty(),
        "zero-idle fallback must stop at u2 and not leak a1, got {bounded_ids:?}"
    );
    Ok(())
}
