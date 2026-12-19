use ox_engine::mctx::historian::{self, ChunkLimits};
use serde_json::{Value, json};

fn checkpoint(status: &str, summary: &str, recent: &str) -> Value {
    let mut row = json!({
        "type": "compaction", "id": status, "time": {"created": 1},
        "status": status, "reason": "manual"
    });
    match status {
        "failed" => row["error"] = json!({"type": "error", "message": "failed"}),
        _ => {
            row["summary"] = json!(summary);
            row["recent"] = json!(recent);
        }
    }
    row
}

#[tokio::test]
async fn pass_tracks_logical_checkpoint_across_folds_and_rejects_missing_coverage()
-> anyhow::Result<()> {
    use ox_context::budget::{Budget, BudgetConfig};
    use ox_core::checkpoint_window::{COVERED_THROUGH, CheckpointWindow};
    use ox_engine::mctx::cache::McCache;
    use ox_engine::mctx::pass::{self, PassRequest};

    let db = ox_db::Db::open_in_memory().await?;
    let cache = McCache::new(db.clone(), "s");
    let tools = std::sync::Arc::default();
    let request = |last_seq| PassRequest {
        db: &db,
        session_id: "s",
        project: "/test",
        last_seq,
        budget: Budget::derive(BudgetConfig {}, Some(100_000), None),
        forced: false,
        run_started: false,
        calibration: 1.0,
        provider_id: "provider",
        model_id: "model",
        tools: &tools,
    };
    let conn = db.acquire().await?;
    conn.execute("INSERT INTO session_v2 (id, project_id, slug, directory, version, time_created, time_updated) VALUES ('s','p','s','/test','1',1,1)", ()).await?;
    // The last raw row is still changing at the second marked checkpoint.
    conn.execute("INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES ('active','s','assistant',11,1,1,?1)", [json!({"time":{"created":1},"content":[]}).to_string()]).await?;
    for seq in [2, 6, 8, 9] {
        conn.execute("INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES (?1,'s','skill',?2,1,1,?3)", (format!("raw{seq}"),seq,skill().to_string())).await?;
    }
    for (physical, covered) in [(4, 4), (10, 6), (12, 8), (14, 7)] {
        let mut row = checkpoint("completed", "summary", "");
        if physical != covered {
            row["reason"] = json!("idle");
            row["providerState"] = json!({(COVERED_THROUGH):covered});
        }
        let id = format!("summary{physical}");
        conn.execute("INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES (?1,'s','compaction',?2,1,1,?3)", (id.as_str(), physical,row.to_string())).await?;
        let pass = pass::run(request(physical.max(9))).await;
        if covered == 7 {
            assert!(
                pass.is_err(),
                "missing target must not silently hide history"
            );
            continue;
        }
        pass?;
        let current = cache.load().await?.unwrap().completed_compaction.unwrap();
        assert_eq!((current.id, current.seq), (id, covered));
        let (_, input) = CheckpointWindow::read_prefix(&db, "s", 0, physical.max(9), |_| true)
            .await?
            .unwrap();
        let ordinals: Vec<_> = input.iter().map(|(seq, _)| *seq).collect();
        assert_eq!(
            ordinals,
            [4, 6, 8, 9]
                .into_iter()
                .filter(|seq| *seq >= covered)
                .collect::<Vec<_>>()
        );
    }
    Ok(())
}

fn skill() -> Value {
    json!({"type": "skill", "id": "after", "time": {"created": 2}, "skill": "s", "name": "n", "text": "after"})
}

fn skill_text(text: &str) -> Value {
    json!({"type": "skill", "id": "block", "time": {"created": 2}, "skill": "s", "name": "n", "text": text})
}

#[test]
fn completed_checkpoint_preserves_multiline_content_and_ordinals() {
    let summary = "  标题\n    缩进  空格\n\n结尾  ";
    let recent = "\n  最近\t上下文\n末尾\n";
    let rows = vec![
        (1, checkpoint("running", "running sentinel", "ignored")),
        (2, checkpoint("failed", "failed sentinel", "ignored")),
        (3, checkpoint("completed", summary, recent)),
        (4, skill()),
    ];
    let count = |text: &str| text.len();
    let chunk =
        historian::chunk(&rows, 1, 5, ChunkLimits::unbounded(), &count).expect("renderable rows");
    assert!(chunk.text.contains(summary), "{}", chunk.text);
    assert!(chunk.text.contains(recent), "{}", chunk.text);
    assert!(!chunk.text.contains("running sentinel"));
    assert!(!chunk.text.contains("failed sentinel"));
    assert_eq!(chunk.covered, 1..=4);
    assert_eq!(chunk.blocks[0].start_ordinal, 1);
    assert_eq!(chunk.blocks[0].end_ordinal, 3);
    assert_eq!(chunk.token_estimate, chunk.text.len());
    assert_eq!(chunk.context_tokens, chunk.text.len());
}

#[test]
fn oversized_checkpoint_never_advances_coverage() {
    let rows = vec![(1, checkpoint("completed", &"汉".repeat(1000), " recent\n"))];
    let count = |text: &str| text.len();
    for limits in [
        ChunkLimits {
            request: 100,
            context: usize::MAX,
            blocks: usize::MAX,
        },
        ChunkLimits {
            request: usize::MAX,
            context: 100,
            blocks: usize::MAX,
        },
    ] {
        assert!(historian::chunk(&rows, 1, 2, limits, &count).is_none());
    }
    let rows = vec![
        (1, skill()),
        (2, checkpoint("completed", &"汉".repeat(1000), "recent")),
    ];
    for limits in [
        ChunkLimits {
            request: 100,
            context: usize::MAX,
            blocks: usize::MAX,
        },
        ChunkLimits {
            request: usize::MAX,
            context: 100,
            blocks: usize::MAX,
        },
    ] {
        let chunk = historian::chunk(&rows, 1, 3, limits, &count).expect("earlier block fits");
        assert_eq!(chunk.covered, 1..=1);
        assert!(!chunk.text.contains("Checkpoint"));
    }
}

#[test]
fn rejected_checkpoint_is_measured_once_when_another_message_follows() {
    use std::cell::Cell;

    let rows = [
        (1, skill_text("prefix")),
        (2, checkpoint("completed", &"汉".repeat(1000), "recent")),
        (3, skill()),
    ];
    for limits in [
        ChunkLimits {
            request: 100,
            ..ChunkLimits::unbounded()
        },
        ChunkLimits {
            context: 100,
            ..ChunkLimits::unbounded()
        },
    ] {
        for (start, expected) in [(2, None), (1, Some(1..=1))] {
            let measurements = Cell::new(0);
            let count = |text: &str| {
                // Count only the joined block, not the individual parts.
                if text.contains("summary:") && text.contains("recent context:") {
                    measurements.set(measurements.get() + 1);
                }
                text.len()
            };
            let chunk = historian::chunk(&rows, start, 4, limits, &count);
            let covered = chunk.map(|chunk| chunk.covered);
            assert_eq!(covered, expected, "start={start}, limits={limits:?}");
            assert_eq!(measurements.get(), 1, "start={start}, limits={limits:?}");
        }
    }
}

#[test]
fn fitting_checkpoints_can_be_processed_in_successive_chunks() {
    let rows = vec![
        (1, skill()),
        (2, checkpoint("completed", "一\n  二", "三\n四")),
        (3, skill()),
    ];
    let count = |text: &str| text.len();
    let whole = historian::chunk(&rows, 1, 4, ChunkLimits::unbounded(), &count).expect("whole");
    assert_eq!(whole.covered, 1..=3);
    let first = historian::chunk(
        &rows,
        1,
        4,
        ChunkLimits {
            request: 70,
            context: usize::MAX,
            blocks: usize::MAX,
        },
        &count,
    )
    .expect("first");
    assert_eq!(first.covered, 1..=1);
    let second = historian::chunk(
        &rows,
        2,
        4,
        ChunkLimits {
            request: 100,
            context: usize::MAX,
            blocks: usize::MAX,
        },
        &count,
    )
    .expect("checkpoint fits");
    assert!(second.text.contains("一\n  二"));
    assert!(second.text.contains("三\n四"));
    assert!(*second.covered.end() >= 2);
}

#[test]
fn block_ceiling_cuts_the_chunk_at_a_block_boundary() {
    // Four blocks: the roles alternate, so no two consecutive rows merge into a
    // single block and the emitted line count is the block count.
    let rows = vec![
        (1, skill_text("first")),
        (
            2,
            checkpoint("completed", "second summary", "second recent"),
        ),
        (3, skill_text("third")),
        (
            4,
            checkpoint("completed", "fourth summary", "fourth recent"),
        ),
    ];
    let count = |text: &str| text.len();
    let whole =
        historian::chunk(&rows, 1, 5, ChunkLimits::unbounded(), &count).expect("whole tail");
    assert_eq!(
        whole.blocks.len(),
        4,
        "unbounded keeps every block: {}",
        whole.text
    );
    assert_eq!(
        whole.covered,
        1..=4,
        "unbounded covers the whole tail: {}",
        whole.text
    );
    let capped = historian::chunk(
        &rows,
        1,
        5,
        ChunkLimits {
            request: usize::MAX,
            context: usize::MAX,
            blocks: 2,
        },
        &count,
    )
    .expect("two blocks fit");
    assert_eq!(
        capped.blocks.len(),
        2,
        "the blocks ceiling admits exactly two lines: {}",
        capped.text
    );
    assert_eq!(
        *capped.covered.end(),
        capped.blocks[1].end_ordinal,
        "coverage ends where the last emitted block ends: {}",
        capped.text
    );
    assert_eq!(
        *capped.covered.end(),
        2,
        "the cut falls at the second block's boundary: {}",
        capped.text
    );
    assert!(
        !capped.text.contains("third"),
        "a capped chunk is a prefix of the uncapped one: {}",
        capped.text
    );
    assert!(
        !capped.text.contains("fourth summary"),
        "the fourth block was never emitted: {}",
        capped.text
    );
}
