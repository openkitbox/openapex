use anyhow::Result;
use ox_db::Db;

use crate::mctx::memory::{self, CurateRow, USER_SCOPE};

use super::*;

const PROJECT: &str = "/curate-unit-test";

async fn row_state(db: &Db, id: &str) -> Result<(String, String, String, Option<String>)> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare("SELECT status, category, content, superseded_by FROM mc_memory WHERE id = ?1")
        .await?;
    let row = stmt.query_row([id]).await?;
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
}

#[test]
fn render_curate_prompt_shows_allowed_categories_and_row_categories() {
    let rows = [
        CurateRow {
            id: "1".to_owned(),
            category: "ARCHITECTURE".to_owned(),
            content: "Engine uses SQLite WAL".to_owned(),
            source: memory::MemorySource::Manual,
            seen_count: 1,
            importance: 0.5,
            updated_at: 10,
            last_used_at: 0,
            embedding: None,
        },
        CurateRow {
            id: "2".to_owned(),
            category: "CONSTRAINTS".to_owned(),
            content: "WAL journal mode is required".to_owned(),
            source: memory::MemorySource::Manual,
            seen_count: 1,
            importance: 0.5,
            updated_at: 20,
            last_used_at: 0,
            embedding: None,
        },
    ];
    let batch: Vec<&CurateRow> = rows.iter().collect();
    let prompt = render_curate_prompt(PROJECT, memory::categories_of(PROJECT), &batch);

    assert!(prompt.contains("PROJECT_RULES, ARCHITECTURE, CONSTRAINTS, CONFIG_VALUES, NAMING"));
    assert!(prompt.contains("#1 [ARCHITECTURE]: Engine uses SQLite WAL"));
    assert!(prompt.contains("#2 [CONSTRAINTS]: WAL journal mode is required"));
}

#[tokio::test]
async fn cross_category_merge_within_project_succeeds_and_supersedes_loser() -> Result<()> {
    let db = Db::open_in_memory().await?;
    memory::write_memory(&db, PROJECT, "Storage uses SQLite WAL", "ARCHITECTURE").await?;
    memory::write_memory(
        &db,
        PROJECT,
        "Database requires WAL mode for concurrent reads",
        "CONSTRAINTS",
    )
    .await?;

    let rows = memory::active_memories_for_curate(&db, PROJECT, None).await?;
    let batch: Vec<&CurateRow> = rows.iter().collect();
    let manifest = parse_curate_manifest(
        r#"<curate><merge ids="1,2" category="ARCHITECTURE">Storage uses SQLite in WAL mode for concurrent reads.</merge></curate>"#,
        &batch,
    )
    .expect("valid cross-category merge");

    let report = apply_curate_manifest(&db, PROJECT, &batch, &manifest).await?;
    assert_eq!(report.merged, 1);
    assert_eq!(report.refused, 0);

    let (s1, c1, text1, sup1) = row_state(&db, "1").await?;
    assert_eq!(s1, "active");
    assert_eq!(c1, "ARCHITECTURE");
    assert_eq!(
        text1,
        "Storage uses SQLite in WAL mode for concurrent reads."
    );
    assert_eq!(sup1, None);

    let (s2, _, _, sup2) = row_state(&db, "2").await?;
    assert_eq!(s2, "archived");
    assert_eq!(sup2.as_deref(), Some("1"));
    Ok(())
}

#[tokio::test]
async fn cross_owner_category_merge_is_refused() -> Result<()> {
    let db = Db::open_in_memory().await?;
    // Project owner attempting to target USER_PROFILE must be refused.
    memory::write_memory(&db, PROJECT, "Fact A", "ARCHITECTURE").await?;
    memory::write_memory(&db, PROJECT, "Fact B", "ARCHITECTURE").await?;
    let proj_rows = memory::active_memories_for_curate(&db, PROJECT, None).await?;
    let proj_batch: Vec<&CurateRow> = proj_rows.iter().collect();
    let proj_manifest = parse_curate_manifest(
        r#"<curate><merge ids="1,2" category="USER_PROFILE">Combined user fact</merge></curate>"#,
        &proj_batch,
    )
    .expect("syntactically valid manifest");
    let proj_report = apply_curate_manifest(&db, PROJECT, &proj_batch, &proj_manifest).await?;
    assert_eq!(proj_report.merged, 0);
    assert_eq!(proj_report.refused, 1);
    assert_eq!(
        memory::active_memories_for_curate(&db, PROJECT, None)
            .await?
            .len(),
        2
    );

    // @user owner attempting to target ARCHITECTURE must be refused.
    memory::write_memory(&db, PROJECT, "User prefers concise replies", "USER_PROFILE").await?;
    memory::write_memory(&db, PROJECT, "User likes short summaries", "USER_PROFILE").await?;
    let user_rows = memory::active_memories_for_curate(&db, USER_SCOPE, None).await?;
    let user_batch: Vec<&CurateRow> = user_rows.iter().collect();
    let user_manifest = parse_curate_manifest(
        r#"<curate><merge ids="3,4" category="ARCHITECTURE">User prefers concise summaries</merge></curate>"#,
        &user_batch,
    )
    .expect("syntactically valid manifest");
    let user_report = apply_curate_manifest(&db, USER_SCOPE, &user_batch, &user_manifest).await?;
    assert_eq!(user_report.merged, 0);
    assert_eq!(user_report.refused, 1);
    assert_eq!(
        memory::active_memories_for_curate(&db, USER_SCOPE, None)
            .await?
            .len(),
        2
    );
    Ok(())
}

#[tokio::test]
async fn multi_fact_synthesis_merges_three_rows_into_lowest_id() -> Result<()> {
    let db = Db::open_in_memory().await?;
    memory::write_memory(
        &db,
        PROJECT,
        "HTTP server listens on port 4096",
        "CONFIG_VALUES",
    )
    .await?;
    memory::write_memory(&db, PROJECT, "HTTP server uses axum router", "ARCHITECTURE").await?;
    memory::write_memory(
        &db,
        PROJECT,
        "HTTP server binds loopback by default",
        "CONSTRAINTS",
    )
    .await?;

    let rows = memory::active_memories_for_curate(&db, PROJECT, None).await?;
    let batch: Vec<&CurateRow> = rows.iter().collect();
    let manifest = parse_curate_manifest(
        r#"<curate><merge ids="1,2,3" category="ARCHITECTURE">The axum HTTP server binds loopback on port 4096 by default.</merge></curate>"#,
        &batch,
    )
    .expect("valid 3-way synthesis");

    let report = apply_curate_manifest(&db, PROJECT, &batch, &manifest).await?;
    assert_eq!(report.merged, 1);
    assert_eq!(report.refused, 0);

    let (s1, c1, text1, _) = row_state(&db, "1").await?;
    assert_eq!(s1, "active");
    assert_eq!(c1, "ARCHITECTURE");
    assert_eq!(
        text1,
        "The axum HTTP server binds loopback on port 4096 by default."
    );
    assert_eq!(row_state(&db, "2").await?.0, "archived");
    assert_eq!(row_state(&db, "2").await?.3.as_deref(), Some("1"));
    assert_eq!(row_state(&db, "3").await?.0, "archived");
    assert_eq!(row_state(&db, "3").await?.3.as_deref(), Some("1"));
    Ok(())
}

#[tokio::test]
async fn project_rules_directive_merge_succeeds_when_invariants_hold() -> Result<()> {
    let db = Db::open_in_memory().await?;
    memory::write_memory(
        &db,
        PROJECT,
        "Always run cargo test before opening a PR.",
        "PROJECT_RULES",
    )
    .await?;
    memory::write_memory(
        &db,
        PROJECT,
        "Always run cargo clippy with -D warnings before opening a PR.",
        "PROJECT_RULES",
    )
    .await?;

    let rows = memory::active_memories_for_curate(&db, PROJECT, None).await?;
    let batch: Vec<&CurateRow> = rows.iter().collect();
    let manifest = parse_curate_manifest(
        r#"<curate><merge ids="1,2" category="PROJECT_RULES">Always run cargo test and cargo clippy with -D warnings before opening a PR.</merge></curate>"#,
        &batch,
    )
    .expect("valid directive merge");

    let report = apply_curate_manifest(&db, PROJECT, &batch, &manifest).await?;
    assert_eq!(report.merged, 1);
    assert_eq!(report.refused, 0);

    let (s1, c1, text1, _) = row_state(&db, "1").await?;
    assert_eq!(s1, "active");
    assert_eq!(c1, "PROJECT_RULES");
    assert_eq!(
        text1,
        "Always run cargo test and cargo clippy with -D warnings before opening a PR."
    );
    assert_eq!(row_state(&db, "2").await?.0, "archived");
    assert_eq!(row_state(&db, "2").await?.3.as_deref(), Some("1"));

    // Merging a non-PROJECT_RULES lowest-id row (#3) with a PROJECT_RULES
    // directive (#4) must refuse omitted category, and succeed when
    // category="PROJECT_RULES" is explicitly set.
    memory::write_memory(&db, PROJECT, "CI checks rustfmt on PRs.", "ARCHITECTURE").await?;
    memory::write_memory(
        &db,
        PROJECT,
        "Always run cargo fmt --check before committing changes.",
        "PROJECT_RULES",
    )
    .await?;
    let mixed_rows = memory::active_memories_for_curate(&db, PROJECT, None).await?;
    let mixed_batch: Vec<&CurateRow> = mixed_rows.iter().collect();

    let omitted_cat = parse_curate_manifest(
        r#"<curate><merge ids="3,4">Always run cargo fmt --check before committing changes; CI checks it on PRs.</merge></curate>"#,
        &mixed_batch,
    )
    .expect("manifest parses");
    let refused_report = apply_curate_manifest(&db, PROJECT, &mixed_batch, &omitted_cat).await?;
    assert_eq!(refused_report.merged, 0);
    assert_eq!(refused_report.refused, 1);

    let explicit_cat = parse_curate_manifest(
        r#"<curate><merge ids="3,4" category="PROJECT_RULES">Always run cargo fmt --check before committing changes; CI checks it on PRs.</merge></curate>"#,
        &mixed_batch,
    )
    .expect("manifest parses");
    let ok_report = apply_curate_manifest(&db, PROJECT, &mixed_batch, &explicit_cat).await?;
    assert_eq!(ok_report.merged, 1);
    assert_eq!(ok_report.refused, 0);
    assert_eq!(row_state(&db, "3").await?.1, "PROJECT_RULES");
    assert_eq!(row_state(&db, "4").await?.0, "archived");
    Ok(())
}

#[tokio::test]
async fn project_rules_directive_merge_refuses_laundering_prose_and_truncation() -> Result<()> {
    let db = Db::open_in_memory().await?;
    let long_rule = "Always run cargo test, cargo clippy --all-targets, and cargo fmt --check before pushing any commit to the branch.";
    memory::write_memory(&db, PROJECT, long_rule, "PROJECT_RULES").await?;
    memory::write_memory(
        &db,
        PROJECT,
        "Never skip cargo test before pushing commits.",
        "PROJECT_RULES",
    )
    .await?;

    let rows = memory::active_memories_for_curate(&db, PROJECT, None).await?;
    let batch: Vec<&CurateRow> = rows.iter().collect();

    // 1. Target category laundering into ARCHITECTURE -> refused.
    let wrong_cat = parse_curate_manifest(
        r#"<curate><merge ids="1,2" category="ARCHITECTURE">Always run cargo test, cargo clippy --all-targets, and cargo fmt --check before pushing commits.</merge></curate>"#,
        &batch,
    )
    .expect("manifest parses");
    let r1 = apply_curate_manifest(&db, PROJECT, &batch, &wrong_cat).await?;
    assert_eq!(r1.merged, 0);
    assert_eq!(r1.refused, 1);

    // 2. Passive prose laundering -> refused.
    let passive_prose = parse_curate_manifest(
        r#"<curate><merge ids="1,2" category="PROJECT_RULES">The project uses cargo test, cargo clippy --all-targets, and cargo fmt --check in its workflow.</merge></curate>"#,
        &batch,
    )
    .expect("manifest parses");
    let r2 = apply_curate_manifest(&db, PROJECT, &batch, &passive_prose).await?;
    assert_eq!(r2.merged, 0);
    assert_eq!(r2.refused, 1);

    // 3. Length truncation (< 40% of longest directive member) -> refused.
    let too_short = parse_curate_manifest(
        r#"<curate><merge ids="1,2" category="PROJECT_RULES">Always run cargo test.</merge></curate>"#,
        &batch,
    )
    .expect("manifest parses");
    let r3 = apply_curate_manifest(&db, PROJECT, &batch, &too_short).await?;
    assert_eq!(r3.merged, 0);
    assert_eq!(r3.refused, 1);

    assert_eq!(
        memory::active_memories_for_curate(&db, PROJECT, None).await?,
        rows,
        "all three refused merges must leave rows untouched"
    );
    Ok(())
}

#[tokio::test]
async fn project_rules_directive_archive_is_still_refused() -> Result<()> {
    let db = Db::open_in_memory().await?;
    memory::write_memory(
        &db,
        PROJECT,
        "Always use rustls instead of openssl for TLS.",
        "PROJECT_RULES",
    )
    .await?;
    memory::write_memory(
        &db,
        PROJECT,
        "Never add openssl dependencies; always use rustls.",
        "PROJECT_RULES",
    )
    .await?;

    let rows = memory::active_memories_for_curate(&db, PROJECT, None).await?;
    let batch: Vec<&CurateRow> = rows.iter().collect();
    let manifest = parse_curate_manifest(
        r#"<curate><archive id="1" reason="restated by #2"/></curate>"#,
        &batch,
    )
    .expect("manifest parses");

    let report = apply_curate_manifest(&db, PROJECT, &batch, &manifest).await?;
    assert_eq!(report.archived, 0);
    assert_eq!(report.refused, 1);
    assert_eq!(row_state(&db, "1").await?.0, "active");
    Ok(())
}

#[tokio::test]
async fn project_rules_directive_merge_pins_category_against_concurrent_survivor_archival()
-> Result<()> {
    let db = Db::open_in_memory().await?;
    memory::write_memory(
        &db,
        PROJECT,
        "Always run cargo test before opening any pull request.",
        "PROJECT_RULES",
    )
    .await?;
    memory::write_memory(
        &db,
        PROJECT,
        "CI executes cargo test and clippy on every branch.",
        "ARCHITECTURE",
    )
    .await?;
    memory::write_memory(
        &db,
        PROJECT,
        "Always run cargo clippy with -D warnings before pushing commits.",
        "PROJECT_RULES",
    )
    .await?;

    let rows = memory::active_memories_for_curate(&db, PROJECT, None).await?;
    let batch: Vec<&CurateRow> = rows.iter().collect();
    // Omit `category` attribute: validator relies on #1 being PROJECT_RULES,
    // and must pin `ValidatedMerge.category = Some("PROJECT_RULES")`.
    let manifest = parse_curate_manifest(
        r#"<curate><merge ids="1,2,3">Always run cargo test and cargo clippy with -D warnings before pushing commits or opening any pull request.</merge></curate>"#,
        &batch,
    )
    .expect("manifest parses");

    // Simulate concurrent archival of #1 while the LLM call was in flight.
    memory::archive_memories(&db, PROJECT, &["1".to_owned()], Some("concurrent")).await?;

    let report = apply_curate_manifest(&db, PROJECT, &batch, &manifest).await?;
    assert_eq!(report.merged, 1);
    assert_eq!(report.refused, 0);

    // #2 becomes the active survivor and MUST be promoted to PROJECT_RULES.
    let (s2, c2, _, sup2) = row_state(&db, "2").await?;
    assert_eq!(s2, "active");
    assert_eq!(
        c2, "PROJECT_RULES",
        "concurrent archival of #1 must not demote merged directive into ARCHITECTURE"
    );
    assert_eq!(sup2, None);

    let (s3, _, _, sup3) = row_state(&db, "3").await?;
    assert_eq!(s3, "archived");
    assert_eq!(sup3.as_deref(), Some("2"));
    Ok(())
}

#[tokio::test]
async fn concurrent_edit_after_snapshot_refuses_curate_archive_and_merge() -> Result<()> {
    let db = Db::open_in_memory().await?;
    memory::write_memory(&db, PROJECT, "Fact one", "ARCHITECTURE").await?;
    memory::write_memory(&db, PROJECT, "Fact two", "ARCHITECTURE").await?;
    memory::write_memory(&db, PROJECT, "Fact three", "ARCHITECTURE").await?;
    {
        let conn = db.acquire_write().await?;
        conn.execute("UPDATE mc_memory SET updated_at = 1000", ())
            .await?;
    }

    let rows = memory::active_memories_for_curate(&db, PROJECT, None).await?;
    let batch: Vec<&CurateRow> = rows.iter().collect();
    let manifest = parse_curate_manifest(
        r#"<curate><merge ids="1,2" category="ARCHITECTURE">Merged fact</merge><archive id="3" reason="redundant"/></curate>"#,
        &batch,
    )
    .expect("manifest parses");

    // Simulate concurrent user edits to #2 and #3 while LLM call was in flight.
    {
        let conn = db.acquire_write().await?;
        conn.execute(
            "UPDATE mc_memory SET content = 'User edited #2', updated_at = 2000 WHERE id = '2'",
            (),
        )
        .await?;
        conn.execute(
            "UPDATE mc_memory SET content = 'User edited #3', updated_at = 2000 WHERE id = '3'",
            (),
        )
        .await?;
    }

    let report = apply_curate_manifest(&db, PROJECT, &batch, &manifest).await?;
    assert_eq!(report.merged, 0, "concurrent edit must refuse merge");
    assert_eq!(report.archived, 0, "concurrent edit must refuse archive");
    assert_eq!(report.refused, 2);

    assert_eq!(row_state(&db, "1").await?.0, "active");
    let (s2, _, text2, _) = row_state(&db, "2").await?;
    assert_eq!(s2, "active");
    assert_eq!(text2, "User edited #2");
    let (s3, _, text3, _) = row_state(&db, "3").await?;
    assert_eq!(s3, "active");
    assert_eq!(text3, "User edited #3");
    Ok(())
}

#[tokio::test]
async fn concurrent_rewrite_into_directive_rule_refuses_archive_and_non_rule_merge() -> Result<()> {
    let db = Db::open_in_memory().await?;
    memory::write_memory(&db, PROJECT, "Plain note one", "ARCHITECTURE").await?;
    memory::write_memory(&db, PROJECT, "Plain note two", "ARCHITECTURE").await?;
    memory::write_memory(&db, PROJECT, "Plain note three", "ARCHITECTURE").await?;
    {
        let conn = db.acquire_write().await?;
        conn.execute("UPDATE mc_memory SET updated_at = 1000", ())
            .await?;
    }

    let rows = memory::active_memories_for_curate(&db, PROJECT, None).await?;
    let batch: Vec<&CurateRow> = rows.iter().collect();
    let manifest = parse_curate_manifest(
        r#"<curate><merge ids="1,2" category="ARCHITECTURE">Combined plain architecture note.</merge><archive id="3" reason="duplicate"/></curate>"#,
        &batch,
    )
    .expect("manifest parses");

    // Rewrite #2 and #3 into directive PROJECT_RULES even with unchanged updated_at
    // to prove the live WriteTx directive check independently blocks both.
    {
        let conn = db.acquire_write().await?;
        conn.execute(
            "UPDATE mc_memory
                SET category = 'PROJECT_RULES',
                    content = 'Always run cargo test before committing.'
              WHERE id IN ('2', '3')",
            (),
        )
        .await?;
    }

    let report = apply_curate_manifest(&db, PROJECT, &batch, &manifest).await?;
    assert_eq!(report.merged, 0);
    assert_eq!(report.archived, 0);
    assert_eq!(report.refused, 2);
    assert_eq!(row_state(&db, "2").await?.0, "active");
    assert_eq!(row_state(&db, "2").await?.1, "PROJECT_RULES");
    assert_eq!(row_state(&db, "3").await?.0, "active");
    assert_eq!(row_state(&db, "3").await?.1, "PROJECT_RULES");
    Ok(())
}
