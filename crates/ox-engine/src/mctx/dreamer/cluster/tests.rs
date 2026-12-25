use std::cmp::Ordering;

use crate::mctx::memory::{CATEGORIES, CurateRow, MemorySource};

use super::*;

fn make_row(id: &str, category: &str, content: &str) -> CurateRow {
    CurateRow {
        id: id.to_owned(),
        category: category.to_owned(),
        content: content.to_owned(),
        source: MemorySource::Manual,
        seen_count: 1,
        importance: 0.5,
        updated_at: 1_000,
        last_used_at: 0,
        embedding: None,
    }
}

fn with_embedding(mut row: CurateRow, vec: Vec<f32>) -> CurateRow {
    row.embedding = Some(vec);
    row
}

#[test]
fn rank_survivor_follows_full_precedence_chain() {
    let mut rule_hist = make_row("10", "PROJECT_RULES", "rule");
    rule_hist.source = MemorySource::Historian;
    let arch_manual = make_row("1", "ARCHITECTURE", "arch");
    assert_eq!(
        rank_survivor(&rule_hist, &arch_manual, true),
        Ordering::Less,
        "PROJECT_RULES beats non-rule when prefer_project_rules is enabled"
    );
    assert_eq!(
        rank_survivor(&rule_hist, &arch_manual, false),
        Ordering::Greater,
        "Manual beats Historian when prefer_project_rules is disabled"
    );

    let mut hist_confirmed = make_row("10", "ARCHITECTURE", "a");
    hist_confirmed.source = MemorySource::Historian;
    hist_confirmed.seen_count = 2;
    let mut hist_unconfirmed = make_row("1", "ARCHITECTURE", "b");
    hist_unconfirmed.source = MemorySource::Historian;
    hist_unconfirmed.seen_count = 1;
    assert_eq!(
        rank_survivor(&hist_confirmed, &hist_unconfirmed, false),
        Ordering::Less,
        "confirmed historian row beats unconfirmed historian row"
    );

    let mut high_imp = make_row("10", "ARCHITECTURE", "a");
    high_imp.importance = 0.9;
    let mut low_imp = make_row("1", "ARCHITECTURE", "b");
    low_imp.importance = 0.2;
    assert_eq!(
        rank_survivor(&high_imp, &low_imp, false),
        Ordering::Less,
        "higher importance beats lower importance"
    );

    let mut used_recently = make_row("10", "ARCHITECTURE", "a");
    used_recently.updated_at = 100;
    used_recently.last_used_at = 5_000;
    let mut updated_mid = make_row("1", "ARCHITECTURE", "b");
    updated_mid.updated_at = 2_000;
    updated_mid.last_used_at = 0;
    assert_eq!(
        rank_survivor(&used_recently, &updated_mid, false),
        Ordering::Less,
        "newer max(updated_at, last_used_at) beats older touch"
    );

    let id_9 = make_row("9", "ARCHITECTURE", "a");
    let id_10 = make_row("10", "ARCHITECTURE", "b");
    assert_eq!(
        rank_survivor(&id_9, &id_10, false),
        Ordering::Less,
        "smaller numeric id beats larger numeric id"
    );
}

#[test]
fn exact_duplicate_groups_normalizes_and_prefers_project_rules() {
    let mut arch_manual = make_row("1", "ARCHITECTURE", "  Use   Postgres\tfor storage ");
    arch_manual.importance = 0.9;
    let mut rule_hist = make_row("5", "PROJECT_RULES", "use postgres for storage");
    rule_hist.source = MemorySource::Historian;
    rule_hist.importance = 0.1;
    let mut constr_dup = make_row("2", "CONSTRAINTS", "USE POSTGRES FOR STORAGE");
    constr_dup.source = MemorySource::Manual;
    let empty_row = make_row("6", "ARCHITECTURE", "   \n\t  ");
    let unique = make_row("7", "NAMING", "distinct fact");

    let rows = vec![arch_manual, rule_hist, constr_dup, empty_row, unique];
    let merges = exact_duplicate_groups(&rows);

    assert_eq!(
        merges.len(),
        1,
        "expected one exact-dup group, got {merges:?}"
    );
    assert_eq!(merges[0].reason, "exact_dup");
    assert_eq!(
        merges[0].survivor_idx, 1,
        "PROJECT_RULES must survive cross-category exact dedup"
    );
    assert_eq!(merges[0].loser_indices, vec![0, 2]);
}

#[test]
fn similarity_clustering_merges_096_routes_082_and_skips_unrelated() {
    // Cosine(row0, row1) = 0.96 (>= 0.95 -> Layer 2 auto-merge)
    let mut row0 = with_embedding(
        make_row("1", "ARCHITECTURE", "Service uses SQLite WAL mode"),
        vec![1.0, 0.0, 0.0],
    );
    row0.importance = 0.8;
    let mut row1 = with_embedding(
        make_row("2", "ARCHITECTURE", "The service runs SQLite in WAL mode"),
        vec![0.96, 0.28, 0.0],
    );
    row1.importance = 0.4;

    // Cosine(row2, row3) = 0.82 (in [0.75, 0.95) -> Layer 3 LLM batch)
    let row2 = with_embedding(
        make_row("3", "CONSTRAINTS", "Build requires Rust 2024 edition"),
        vec![0.0, 0.0, 1.0],
    );
    let row3 = with_embedding(
        make_row("4", "CONSTRAINTS", "Workspace crates target Rust 2024"),
        vec![0.0, 0.572_363_5, 0.82],
    );

    // Unrelated row (orthogonal to 0/1/2/3 -> cosine ~ 0.0..0.20)
    let row4 = with_embedding(
        make_row("5", "NAMING", "Endpoints use kebab-case"),
        vec![0.0, -0.979_795_9, 0.20],
    );

    let rows = vec![row0, row1, row2, row3, row4];
    let plan = plan_consolidation(&rows, &CATEGORIES, 0, None);

    assert!(plan.exact_merges.is_empty());
    assert_eq!(
        plan.similarity_merges,
        vec![AutoMerge {
            survivor_idx: 0,
            loser_indices: vec![1],
            reason: "similarity_merge",
        }]
    );
    assert_eq!(
        plan.llm_batches.len(),
        1,
        "only the 0.82 pair should go to Layer 3, got {:?}",
        plan.llm_batches
    );
    let mut batch_ids = plan.llm_batches[0].indices.clone();
    batch_ids.sort_unstable();
    assert_eq!(batch_ids, vec![2, 3]);
}

#[test]
fn near_duplicates_is_non_transitive() {
    // A = [1.0, 0.0], B = [0.96, 0.28], C = [0.6, 0.8]
    // cos(A, B) = 0.96 (>= 0.95), cos(B, C) = 0.80 (>= 0.75), cos(A, C) = 0.60 (< 0.75)
    let mut a = with_embedding(make_row("1", "ARCHITECTURE", "fact A"), vec![1.0, 0.0]);
    a.importance = 0.9;
    let mut b = with_embedding(make_row("2", "ARCHITECTURE", "fact B"), vec![0.96, 0.28]);
    b.importance = 0.5;
    let mut c = with_embedding(make_row("3", "ARCHITECTURE", "fact C"), vec![0.6, 0.8]);
    c.importance = 0.2;

    let rows = vec![a, b, c];
    let plan = plan_consolidation(&rows, &CATEGORIES, 0, None);

    assert_eq!(
        plan.similarity_merges,
        vec![AutoMerge {
            survivor_idx: 0,
            loser_indices: vec![1],
            reason: "similarity_merge",
        }]
    );
    assert_eq!(plan.llm_batches.len(), 1);
    let mut remaining = plan.llm_batches[0].indices.clone();
    remaining.sort_unstable();
    assert_eq!(remaining, vec![0, 2], "C must stay in rest with survivor A");

    // Even when cos(B, C) is ALSO >= 0.95 while cos(A, C) < 0.95, once A
    // absorbs B, B cannot transitively absorb C.
    let pairs = vec![
        SimPair {
            i: 0,
            j: 1,
            sim: 0.96,
        },
        SimPair {
            i: 1,
            j: 2,
            sim: 0.96,
        },
        SimPair {
            i: 0,
            j: 2,
            sim: 0.84,
        },
    ];
    let (merges, rest) = near_duplicates(&[0, 1, 2], &rows, &pairs, SIMILARITY_MERGE_THRESHOLD);
    assert_eq!(merges.len(), 1);
    assert_eq!(merges[0].survivor_idx, 0);
    assert_eq!(merges[0].loser_indices, vec![1]);
    assert_eq!(rest, vec![0, 2]);
}

#[test]
fn directive_shaped_project_rules_are_never_auto_merged_in_layer_2() {
    let rule_a = with_embedding(
        make_row(
            "1",
            "PROJECT_RULES",
            "Always run cargo test before committing",
        ),
        vec![1.0, 0.0],
    );
    let rule_b = with_embedding(
        make_row(
            "2",
            "PROJECT_RULES",
            "Never run cargo test before committing",
        ),
        vec![0.99, 0.141_067_36],
    );
    let rows = vec![rule_a, rule_b];
    let plan = plan_consolidation(&rows, &CATEGORIES, 0, None);

    assert!(
        plan.similarity_merges.is_empty(),
        "directive-shaped PROJECT_RULES must never auto-merge in Layer 2"
    );
    assert_eq!(plan.llm_batches.len(), 1);
    let mut indices = plan.llm_batches[0].indices.clone();
    indices.sort_unstable();
    assert_eq!(indices, vec![0, 1]);

    // Also protect a directive rule paired with a non-directive row.
    let arch = with_embedding(
        make_row("3", "ARCHITECTURE", "Cargo tests run before committing"),
        vec![1.0, 0.0],
    );
    let directive = with_embedding(
        make_row(
            "4",
            "PROJECT_RULES",
            "Always run cargo tests before committing",
        ),
        vec![0.99, 0.141_067_36],
    );
    let mixed_plan = plan_consolidation(&[arch, directive], &CATEGORIES, 0, None);
    assert!(
        mixed_plan.similarity_merges.is_empty(),
        "non-directive row must not absorb a directive PROJECT_RULES row"
    );
    assert_eq!(mixed_plan.llm_batches.len(), 1);
}

#[test]
fn oversized_cluster_splits_skips_auto_merge_and_caps_batches() {
    // Build 60 rows in two tight sub-clusters of 30 bridged at cosine ~ 0.80
    // so they form one 60-node component (> MAX_CLUSTER_SIZE = 50).
    let mut rows = Vec::with_capacity(60);
    for idx in 0..60usize {
        let vec = if idx < 30 {
            vec![1.0, 0.001 * (idx as f32)]
        } else {
            vec![0.80, 0.60 + 0.001 * ((idx - 30) as f32)]
        };
        let mut row = with_embedding(
            make_row(
                &(idx + 1).to_string(),
                "ARCHITECTURE",
                &format!("distinct fact number {idx}"),
            ),
            vec,
        );
        row.updated_at = 10_000 + (idx as i64);
        rows.push(row);
    }

    let indices: Vec<usize> = (0..rows.len()).collect();
    let pairs = pairwise_similarities(&rows, &indices, LLM_CLUSTER_THRESHOLD);
    let subs = split_cluster(&pairs, MAX_CLUSTER_SIZE);
    assert_eq!(subs.len(), 2, "expected 2 split sub-clusters of 30 each");
    for sub in &subs {
        assert!(
            sub.len() <= MAX_CLUSTER_SIZE && sub.len() >= 2,
            "sub-cluster length {} out of bounds",
            sub.len()
        );
    }

    let plan = plan_consolidation(&rows, &CATEGORIES, 0, None);
    assert!(
        plan.similarity_merges.is_empty(),
        "oversized cluster must skip Layer 2 auto-merge"
    );
    assert!(
        !plan.llm_batches.is_empty() && plan.llm_batches.len() <= MAX_CURATE_BATCHES_PER_TICK,
        "expected 1..={MAX_CURATE_BATCHES_PER_TICK} batches, got {}",
        plan.llm_batches.len()
    );
    for batch in &plan.llm_batches {
        assert!(
            batch.indices.len() >= 2 && batch.indices.len() <= CURATE_BATCH_LIMIT,
            "batch size {} violates 2..={CURATE_BATCH_LIMIT}",
            batch.indices.len()
        );
    }
}

#[test]
fn unembedded_fallback_rotates_rebalances_orphans_and_caps_batches() {
    // 45 unembedded rows in ARCHITECTURE (index 1) -> 20 + 20 + 5, cursor -> 2.
    let mut rows = Vec::with_capacity(45);
    for idx in 0..45usize {
        let mut row = make_row(
            &(idx + 1).to_string(),
            "ARCHITECTURE",
            &format!("unembedded fact {idx}"),
        );
        row.updated_at = 1_000 + (idx as i64);
        rows.push(row);
    }
    let plan = plan_consolidation(&rows, &CATEGORIES, 0, None);
    assert_eq!(plan.next_cursor, Some(2));
    let sizes: Vec<usize> = plan.llm_batches.iter().map(|b| b.indices.len()).collect();
    assert_eq!(sizes, vec![20, 20, 5]);
    assert_eq!(
        plan.llm_batches[0].indices[0], 44,
        "batches must be ordered by updated_at descending"
    );

    // 21 unembedded rows -> split into 11 + 10 so no single row is stranded.
    let plan_21 = plan_consolidation(&rows[..21], &CATEGORIES, 1, None);
    let sizes_21: Vec<usize> = plan_21
        .llm_batches
        .iter()
        .map(|b| b.indices.len())
        .collect();
    assert_eq!(sizes_21, vec![11, 10]);
    assert_eq!(plan_21.next_cursor, Some(2));

    // 90 unembedded rows -> capped at MAX_CURATE_BATCHES_PER_TICK (4).
    let mut big_rows = Vec::with_capacity(90);
    for idx in 0..90usize {
        big_rows.push(make_row(
            &(idx + 1).to_string(),
            "NAMING",
            &format!("naming rule {idx}"),
        ));
    }
    let plan_90 = plan_consolidation(&big_rows, &CATEGORIES, 4, None);
    assert_eq!(plan_90.llm_batches.len(), MAX_CURATE_BATCHES_PER_TICK);
    assert_eq!(
        plan_90.next_cursor,
        Some(0),
        "cursor at final slot must wrap to 0"
    );
}

#[test]
fn batch_fingerprint_is_order_independent_and_sensitive_to_updates() {
    let mut r0 = make_row("1", "ARCHITECTURE", "first");
    r0.updated_at = 100;
    let mut r1 = make_row("2", "ARCHITECTURE", "second");
    r1.updated_at = 200;
    let mut r2 = make_row("10", "ARCHITECTURE", "third");
    r2.updated_at = 300;
    let mut rows = vec![r0, r1, r2];

    let fp_abc = batch_fingerprint_value(&rows, &[0, 1, 2]);
    let fp_cab = batch_fingerprint_value(&rows, &[2, 0, 1]);
    assert_eq!(fp_abc.len(), 16, "FNV-1a hex digest must be 16 chars");
    assert_eq!(
        fp_abc, fp_cab,
        "fingerprint must not depend on input slice order"
    );

    rows[1].updated_at = 201;
    let fp_updated = batch_fingerprint_value(&rows, &[0, 1, 2]);
    assert_ne!(
        fp_abc, fp_updated,
        "fingerprint must change when any row's updated_at changes"
    );
}

#[test]
fn settled_clusters_do_not_starve_later_clusters_or_unembedded_fallback() {
    // 5 orthogonal embedded clusters (each pair cosine = 0.81) + 2 unembedded rows.
    let mut rows = Vec::new();
    let dims = 5 * 3;
    for cluster_idx in 0..5usize {
        let mut va = vec![0.0_f32; dims];
        let mut vb = vec![0.0_f32; dims];
        let base = cluster_idx * 3;
        va[base] = 0.9;
        va[base + 1] = 0.435_889_9;
        vb[base] = 0.9;
        vb[base + 2] = 0.435_889_9;
        let id_a = (cluster_idx * 2 + 1).to_string();
        let id_b = (cluster_idx * 2 + 2).to_string();
        rows.push(with_embedding(
            make_row(
                &id_a,
                "ARCHITECTURE",
                &format!("cluster {cluster_idx} fact a"),
            ),
            va,
        ));
        rows.push(with_embedding(
            make_row(
                &id_b,
                "ARCHITECTURE",
                &format!("cluster {cluster_idx} fact b"),
            ),
            vb,
        ));
    }
    rows.push(make_row("11", "CONSTRAINTS", "unembedded constraint a"));
    rows.push(make_row("12", "CONSTRAINTS", "unembedded constraint b"));

    // Pass 1: selects clusters 1..4, while tracking all 5 cluster keys in active_keys.
    let pass1 = plan_consolidation(&rows, &CATEGORIES, 0, None);
    assert_eq!(pass1.llm_batches.len(), MAX_CURATE_BATCHES_PER_TICK);
    assert_eq!(pass1.skipped_unchanged_batches, 0);
    assert_eq!(pass1.active_keys.len(), 5);
    assert!(pass1.active_keys.contains("cluster:9"));

    // Mark the first 4 clusters as settled.
    let mut settled = BTreeMap::new();
    for batch in &pass1.llm_batches {
        settled.insert(
            batch.key.clone(),
            batch_fingerprint_value(&rows, &batch.indices),
        );
    }

    // Pass 2: skips settled clusters 1..4 BEFORE capping, selecting cluster 5
    // AND the unembedded CONSTRAINTS fallback batch.
    let pass2 = plan_consolidation(&rows, &CATEGORIES, 0, Some(&settled));
    assert_eq!(pass2.skipped_unchanged_batches, 4);
    let keys: Vec<&str> = pass2.llm_batches.iter().map(|b| b.key.as_str()).collect();
    assert_eq!(keys, vec!["cluster:9", "unembedded:CONSTRAINTS:11"]);
    assert_eq!(pass2.next_cursor, Some(3));
    assert!(pass2.active_keys.contains("cluster:1"));
    assert!(pass2.active_keys.contains("cluster:9"));
    assert!(pass2.active_keys.contains("unembedded:CONSTRAINTS:11"));
}
