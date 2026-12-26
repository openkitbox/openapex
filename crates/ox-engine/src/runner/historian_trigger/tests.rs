use super::*;

fn lock_store(
    store: &LadderStore,
) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, Ladder>> {
    store
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
fn model(provider_id: &str, id: &str) -> ModelRef {
    ModelRef {
        provider_id: provider_id.to_owned(),
        id: id.to_owned(),
        variant: None,
    }
}

fn chunk(start: i64, end: i64, text: &str) -> historian::Chunk {
    historian::Chunk {
        start_ordinal: start,
        end_ordinal: end,
        end_message_id: format!("message-{end}"),
        covered: start..=end,
        text: text.to_owned(),
        token_estimate: 1,
        context_tokens: 1,
        present_ordinals: (start..=end).collect(),
        blocks: vec![historian::ChunkBlock {
            start_ordinal: start,
            end_ordinal: end,
            role: "user",
        }],
    }
}

#[test]
fn identical_rejected_chunk_is_skipped() {
    let store = LadderStore::default();
    let item = RejectedChunk::new(&chunk(1, 2, "same"), &model("p", "m"));
    ladder_failed(&store, "s", 2, Some(item));
    assert!(should_skip_rejected(
        &lock_store(&store),
        "s",
        &RejectedChunk::new(&chunk(1, 2, "same"), &model("p", "m"))
    ));
}

#[test]
fn changed_digest_range_or_model_is_not_skipped() {
    let store = LadderStore::default();
    let item = RejectedChunk::new(&chunk(1, 2, "same"), &model("p", "m"));
    ladder_failed(&store, "s", 2, Some(item));
    for candidate in [
        RejectedChunk::new(&chunk(1, 2, "changed"), &model("p", "m")),
        RejectedChunk::new(&chunk(1, 3, "same"), &model("p", "m")),
        RejectedChunk::new(&chunk(1, 2, "same"), &model("other", "m")),
        RejectedChunk::new(&chunk(1, 2, "same"), &model("p", "other")),
    ] {
        assert!(!should_skip_rejected(&lock_store(&store), "s", &candidate));
    }
}

#[test]
fn archive_too_large_does_not_suppress_validation_identity() {
    let store = LadderStore::default();
    ladder_failed(&store, "s", 2, None);
    assert!(!should_skip_rejected(
        &lock_store(&store),
        "s",
        &RejectedChunk::new(&chunk(1, 2, "same"), &model("p", "m"))
    ));
}

#[test]
fn successful_publish_clears_rejected_identity() {
    let store = LadderStore::default();
    let item = RejectedChunk::new(&chunk(1, 1, "same"), &model("p", "m"));
    ladder_failed(&store, "s", 1, Some(item));
    ladder_forget(&store, "s");
    assert!(lock_store(&store).get("s").is_none());
}

#[test]
fn archive_never_jumps_over_a_retained_turn() -> Result<()> {
    use serde_json::json;
    let mut rows = [
        (3, json!({"type":"user", "text":"covered"})),
        (5, json!({"type":"user", "text":"retained"})),
        (
            7,
            json!({"type":"compaction", "status":"completed", "reason":"idle",
            "summary":"summary", "recent":"old", "providerState":{"ox.fold.covered-through.v1":3}}),
        ),
        (9, json!({"type":"user", "text":"new"})),
    ];
    assert_eq!(
        physical_tail(&mut rows, 9)?,
        4,
        "only through the previous logical boundary"
    );
    assert_eq!(rows[2].0, 7);
    assert_eq!(rows[2].1["summary"], "");
    rows[0].1 = json!({"type":"shell", "status":"running"});
    assert_eq!(
        physical_tail(&mut rows, 9)?,
        3,
        "an unsafe row stops even an older archive"
    );
    Ok(())
}
