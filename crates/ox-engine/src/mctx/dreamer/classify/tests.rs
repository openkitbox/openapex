use super::*;
use crate::mctx::memory;

#[tokio::test]
async fn legacy_zero_scores_release_the_next_batch() -> Result<()> {
    let db = Db::open_in_memory().await?;
    for _ in 0..=CLASSIFY_BATCH {
        memory::write_memory(&db, "project", "trivia", "ARCHITECTURE").await?;
    }
    let batch = unclassified_batch(&db, "project").await?;
    assert_eq!(batch.len(), CLASSIFY_BATCH);
    let zeros: BTreeMap<_, _> = batch.iter().map(|item| (&item.id, 0)).collect();
    let manifest = parse_classify_manifest(&serde_json::to_string(&zeros)?, &batch)
        .expect("accept legacy zero scores");
    assert_eq!(
        apply_classify_manifest(&db, "project", &manifest).await?,
        CLASSIFY_BATCH
    );
    let rows = memory::active_memories(&db, "project").await?;
    assert!(
        rows.iter()
            .take(CLASSIFY_BATCH)
            .all(|row| row.importance == 1.0),
        "a scored memory must not retain the unclassified sentinel"
    );
    assert_eq!(unclassified_count(&db, "project").await?, 1);
    let next = unclassified_batch(&db, "project").await?;
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].id, rows[CLASSIFY_BATCH].id);
    Ok(())
}

#[tokio::test]
async fn invalid_scores_reject_the_batch_instead_of_clamping() -> Result<()> {
    let db = Db::open_in_memory().await?;
    for text in ["first", "second"] {
        memory::write_memory(&db, "project", text, "ARCHITECTURE").await?;
    }
    let batch = unclassified_batch(&db, "project").await?;
    for score in ["-1", "0.5", "101", "1e400", "NaN", "null", "\"90\""] {
        let text = format!(r#"{{"1":90,"2":{score}}}"#);
        assert!(parse_classify_manifest(&text, &batch).is_err(), "{text}");
    }
    let manifest = parse_classify_manifest(r#"{"1":1,"2":100}"#, &batch)
        .expect("both ends of the scale are valid");
    assert_eq!(manifest["1"], 1.0);
    assert_eq!(manifest["2"], 100.0);
    Ok(())
}

#[tokio::test]
async fn duplicate_scores_reject_the_entire_batch() -> Result<()> {
    let db = Db::open_in_memory().await?;
    for text in ["first", "second"] {
        memory::write_memory(&db, "project", text, "ARCHITECTURE").await?;
    }
    let batch = unclassified_batch(&db, "project").await?;
    for text in [
        r#"{"1":101,"1":90,"2":40}"#,
        r#"{"1":90,"2":40,"1":90}"#,
        r#"{"1":0,"2":40,"\u0031":90}"#,
    ] {
        assert!(parse_classify_manifest(text, &batch).is_err(), "{text}");
    }
    assert_eq!(unclassified_count(&db, "project").await?, 2);
    let manifest = parse_classify_manifest(r#"{"1":0,"2":40,"3":99}"#, &batch)
        .expect("an unknown id should not invalidate the batch");
    assert_eq!(manifest.len(), 2);
    assert_eq!(manifest["1"], 1.0);
    assert_eq!(manifest["2"], 40.0);
    Ok(())
}

#[test]
fn prompt_reserves_zero_for_unscored_rows() {
    assert!(CLASSIFY_SYSTEM_PROMPT.contains("1: trivia"));
    assert!(CLASSIFY_SYSTEM_PROMPT.contains("between 1 and 100"));
}
