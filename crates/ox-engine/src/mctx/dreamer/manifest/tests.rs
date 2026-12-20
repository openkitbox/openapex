use anyhow::Result;
use ox_db::Db;

use crate::mctx::dreamer::{curate, verify};
use crate::mctx::memory;

const PROJECT: &str = "/dreamer-manifest-test";
const INVALID_REASONS: [&str; 6] = [
    "",
    r#"reason="""#,
    "reason=\" \t\n　\"",
    r#"data-reason="other""#,
    r#"note='See reason="other"'"#,
    r#"note='See reason="other" -> more' reason=" ""#,
];

async fn fixture() -> Result<Db> {
    let db = Db::open_in_memory().await?;
    for text in [
        "one.rs defines One",
        "two.rs defines Two",
        "three.rs defines Three",
    ] {
        memory::write_memory(&db, PROJECT, text, "ARCHITECTURE").await?;
    }
    Ok(db)
}

async fn archived_reason(db: &Db) -> Result<String> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare("SELECT archive_reason FROM mc_memory WHERE id = '3' AND status = 'archived'")
        .await?;
    Ok(stmt.query_row(()).await?.get(0)?)
}

#[tokio::test]
async fn curate_rejects_the_whole_manifest_before_a_merge() -> Result<()> {
    let db = fixture().await?;
    let rows = memory::active_memories_with_watermark(&db, PROJECT).await?;
    let scope =
        curate::curate_scope(0, memory::categories_of(PROJECT), &rows).expect("one category");
    for attrs in INVALID_REASONS {
        let text = format!(
            r#"<curate><merge ids="1,2">combined</merge><archive id="3" {attrs}/></curate>"#
        );
        assert!(
            curate::parse_curate_manifest(&text, &scope.memories).is_err(),
            "{text}"
        );
    }
    assert_eq!(
        memory::active_memories_with_watermark(&db, PROJECT).await?,
        rows
    );
    let manifest = curate::parse_curate_manifest(
        r#"<curate><archive id="3" reason="  fully restated by #1  "/></curate>"#,
        &scope.memories,
    )
    .expect("a reason is present");
    let report = curate::apply_curate_manifest(&db, PROJECT, &scope, &manifest).await?;
    assert_eq!(report.archived, 1);
    assert_eq!(archived_reason(&db).await?, "fully restated by #1");
    Ok(())
}

#[tokio::test]
async fn verify_rejects_the_whole_manifest_before_stamping() -> Result<()> {
    let db = fixture().await?;
    let rows = memory::active_memories_with_watermark(&db, PROJECT).await?;
    let batch: Vec<_> = rows
        .iter()
        .filter_map(|row| verify::candidate(PROJECT, row, 42))
        .collect();
    assert_eq!(batch.len(), 3);
    let text = |attrs: &str| {
        format!(r#"<verify><verified id="1"/><skip id="2"/><archive id="3" {attrs}/></verify>"#)
    };
    for attrs in INVALID_REASONS {
        assert!(
            verify::parse_verify_manifest(&text(attrs), &batch).is_err(),
            "{attrs}"
        );
    }
    assert_eq!(
        memory::active_memories_with_watermark(&db, PROJECT).await?,
        rows
    );
    let manifest = verify::parse_verify_manifest(
        &text(r#"note='See reason="other" -> more' reason="  three.rs defines One -> Four  ""#),
        &batch,
    )
    .expect("a reason is present");
    let report = verify::apply_verify_manifest(&db, PROJECT, &batch, &manifest, 42).await?;
    assert_eq!(report.archived, 1);
    assert_eq!(archived_reason(&db).await?, "three.rs defines One -> Four");
    Ok(())
}
