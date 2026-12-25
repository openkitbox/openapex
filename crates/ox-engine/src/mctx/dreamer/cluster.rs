//! Pure consolidation planner for the dreamer's `curate` task.
//!
//! Single producer for both real `run_curate` and read-only `preview`:
//! Layer 1a exact dedup ([`memory::normalize_fact`]), Layer 2 cosine clustering
//! and non-transitive auto-merge ([`embed::cosine`], protecting
//! [`memory::directive_shaped_project_rule`]), and Layer 3 bounded LLM batches
//! with rotating unembedded fallback.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};

use crate::mctx::embed;
use crate::mctx::memory::{self, CurateRow, MemorySource, PROMOTED_CONFIRMATION_SIGHTINGS};

#[cfg(test)]
mod tests;

pub(super) const LLM_CLUSTER_THRESHOLD: f32 = 0.75;
pub(super) const SIMILARITY_MERGE_THRESHOLD: f32 = 0.95;
pub(super) const MAX_CLUSTER_SIZE: usize = 50;
pub(super) const CURATE_BATCH_LIMIT: usize = 20;
pub(super) const MAX_CURATE_BATCHES_PER_TICK: usize = 4;

/// A deterministic zero-LLM merge chosen by Layer 1a or Layer 2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AutoMerge {
    pub(super) survivor_idx: usize,
    pub(super) loser_indices: Vec<usize>,
    pub(super) reason: &'static str,
}

/// One bounded batch of row indices ready for Layer 3 LLM curation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LlmBatch {
    /// Deterministic identity key for dirty-check fingerprinting.
    pub(super) key: String,
    pub(super) indices: Vec<usize>,
}

/// Complete consolidation plan for one owner's active memory pool.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ConsolidationPlan {
    pub(super) exact_merges: Vec<AutoMerge>,
    pub(super) similarity_merges: Vec<AutoMerge>,
    /// Dirty LLM batches selected for this pass (capped at
    /// [`MAX_CURATE_BATCHES_PER_TICK`]).
    pub(super) llm_batches: Vec<LlmBatch>,
    /// Active batches skipped because their fingerprint matched the caller's
    /// persisted map.
    pub(super) skipped_unchanged_batches: usize,
    /// All currently active batch keys (unchanged, dirty, and beyond the
    /// per-tick cap) so callers retain settled fingerprints for still-active
    /// clusters while garbage-collecting dissolved ones.
    pub(super) active_keys: HashSet<String>,
    pub(super) next_cursor: Option<u32>,
}

/// Weighted similarity edge between two row indices (`i < j`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct SimPair {
    pub(super) i: usize,
    pub(super) j: usize,
    pub(super) sim: f32,
}

fn cmp_id(left: &str, right: &str) -> Ordering {
    memory::numeric_id(left)
        .cmp(&memory::numeric_id(right))
        .then_with(|| left.cmp(right))
}

/// Rank two duplicate candidates so the better survivor sorts first
/// (`Ordering::Less` means `left` beats `right`).
#[must_use]
pub(super) fn rank_survivor(
    left: &CurateRow,
    right: &CurateRow,
    prefer_project_rules: bool,
) -> Ordering {
    let rules = memory::CATEGORIES[0];
    let manual = |r: &CurateRow| r.source == MemorySource::Manual;
    let confirmed = |r: &CurateRow| manual(r) || r.seen_count >= PROMOTED_CONFIRMATION_SIGHTINGS;
    let touch = |r: &CurateRow| r.updated_at.max(r.last_used_at);
    let rule_ord = if prefer_project_rules {
        (right.category == rules).cmp(&(left.category == rules))
    } else {
        Ordering::Equal
    };
    rule_ord
        .then_with(|| manual(right).cmp(&manual(left)))
        .then_with(|| confirmed(right).cmp(&confirmed(left)))
        .then_with(|| right.importance.total_cmp(&left.importance))
        .then_with(|| touch(right).cmp(&touch(left)))
        .then_with(|| cmp_id(&left.id, &right.id))
}

/// Layer 1a: group active rows with identical [`memory::normalize_fact`] keys
/// (including across categories) and elect one survivor per group.
#[must_use]
pub(super) fn exact_duplicate_groups(rows: &[CurateRow]) -> Vec<AutoMerge> {
    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, row) in rows.iter().enumerate() {
        let key = memory::normalize_fact(&row.content);
        if !key.is_empty() {
            groups.entry(key).or_default().push(idx);
        }
    }
    let mut merges = Vec::new();
    for mut group in groups.into_values() {
        if group.len() < 2 {
            continue;
        }
        group.sort_by(|&a, &b| rank_survivor(&rows[a], &rows[b], true).then_with(|| a.cmp(&b)));
        if let Some((&survivor_idx, losers)) = group.split_first() {
            merges.push(AutoMerge {
                survivor_idx,
                loser_indices: losers.to_vec(),
                reason: "exact_dup",
            });
        }
    }
    merges
}

fn pairwise_similarities(rows: &[CurateRow], active: &[usize], low: f32) -> Vec<SimPair> {
    let mut pairs = Vec::new();
    for (pos_a, &a) in active.iter().enumerate() {
        let Some(va) = rows[a].embedding.as_deref().filter(|v| !v.is_empty()) else {
            continue;
        };
        for &b in &active[pos_a + 1..] {
            let Some(vb) = rows[b].embedding.as_deref().filter(|v| v.len() == va.len()) else {
                continue;
            };
            let sim = embed::cosine(va, vb);
            if sim >= low {
                pairs.push(SimPair {
                    i: a.min(b),
                    j: a.max(b),
                    sim,
                });
            }
        }
    }
    pairs
}

struct DisjointSet {
    parent: Vec<usize>,
    size: Vec<usize>,
}

impl DisjointSet {
    fn new(len: usize) -> Self {
        Self {
            parent: (0..len).collect(),
            size: vec![1; len],
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }

    fn union_bounded(&mut self, a: usize, b: usize, max_size: usize) -> bool {
        let (mut ra, mut rb) = (self.find(a), self.find(b));
        if ra == rb {
            return true;
        }
        if self.size[ra] + self.size[rb] > max_size {
            return false;
        }
        if self.size[ra] < self.size[rb] {
            std::mem::swap(&mut ra, &mut rb);
        }
        self.parent[rb] = ra;
        self.size[ra] += self.size[rb];
        true
    }
}

/// Split an oversized component into sub-clusters of size `<= limit` by
/// descending similarity, stopping at the first union that would exceed `limit`.
#[must_use]
pub(super) fn split_cluster(pairs: &[SimPair], limit: usize) -> Vec<Vec<usize>> {
    if limit < 2 || pairs.is_empty() {
        return Vec::new();
    }
    let mut sorted: Vec<SimPair> = pairs.iter().copied().filter(|p| p.i != p.j).collect();
    let mut nodes: Vec<usize> = sorted.iter().flat_map(|p| [p.i, p.j]).collect();
    nodes.sort_unstable();
    nodes.dedup();
    if nodes.len() < 2 {
        return Vec::new();
    }
    sorted.sort_by(|a, b| {
        b.sim
            .total_cmp(&a.sim)
            .then_with(|| (a.i, a.j).cmp(&(b.i, b.j)))
    });

    let mut uf = DisjointSet::new(nodes.len());
    for pair in sorted {
        let (Ok(u), Ok(v)) = (nodes.binary_search(&pair.i), nodes.binary_search(&pair.j)) else {
            continue;
        };
        if !uf.union_bounded(u, v, limit) {
            break;
        }
    }

    let mut comps: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (dense, &node) in nodes.iter().enumerate() {
        comps.entry(uf.find(dense)).or_default().push(node);
    }
    let mut out: Vec<Vec<usize>> = comps.into_values().filter(|c| c.len() >= 2).collect();
    out.sort_by_key(|c| c[0]);
    out
}

/// Layer 2 non-transitive near-duplicate detector for one cluster (`<= MAX_CLUSTER_SIZE`).
///
/// Never auto-merges [`memory::directive_shaped_project_rule`] rows; they stay
/// in `rest` for Layer 3 LLM review.
#[must_use]
pub(super) fn near_duplicates(
    cluster: &[usize],
    rows: &[CurateRow],
    pairs: &[SimPair],
    threshold: f32,
) -> (Vec<AutoMerge>, Vec<usize>) {
    let high_pairs: HashSet<(usize, usize)> = pairs
        .iter()
        .filter(|p| p.i != p.j && p.sim >= threshold)
        .map(|p| (p.i.min(p.j), p.i.max(p.j)))
        .collect();
    let is_directive =
        |idx: usize| memory::directive_shaped_project_rule(&rows[idx].category, &rows[idx].content);

    let mut ordered = cluster.to_vec();
    ordered.sort_by(|&a, &b| rank_survivor(&rows[a], &rows[b], false).then_with(|| a.cmp(&b)));

    let mut absorbed = vec![false; ordered.len()];
    let mut merges = Vec::new();
    let mut rest = Vec::new();

    for pos in 0..ordered.len() {
        if absorbed[pos] {
            continue;
        }
        let keep = ordered[pos];
        rest.push(keep);
        if is_directive(keep) {
            continue;
        }
        let mut losers = Vec::new();
        for cand_pos in (pos + 1)..ordered.len() {
            let cand = ordered[cand_pos];
            if !absorbed[cand_pos]
                && !is_directive(cand)
                && high_pairs.contains(&(keep.min(cand), keep.max(cand)))
            {
                absorbed[cand_pos] = true;
                losers.push(cand);
            }
        }
        if !losers.is_empty() {
            merges.push(AutoMerge {
                survivor_idx: keep,
                loser_indices: losers,
                reason: "similarity_merge",
            });
        }
    }
    (merges, rest)
}

/// Slice `indices` into chunks of size `2..=limit`, rebalancing the last two
/// chunks (e.g. `20 + 1` → `11 + 10`) so no row is stranded alone.
fn chunk_no_orphan(indices: &[usize], limit: usize) -> Vec<Vec<usize>> {
    if indices.len() < 2 || limit < 2 {
        return Vec::new();
    }
    let mut out: Vec<Vec<usize>> = indices.chunks(limit).map(<[usize]>::to_vec).collect();
    if out.len() >= 2 && out.last().is_some_and(|chunk| chunk.len() == 1) {
        let orphan = out.pop().and_then(|mut chunk| chunk.pop());
        if limit >= 3
            && let (Some(prev), Some(orphan)) = (out.last_mut(), orphan)
        {
            let mut tail = prev.split_off((prev.len() + 1).div_ceil(2));
            tail.push(orphan);
            out.push(tail);
        }
    }
    out
}

fn collect_batches(
    rows: &[CurateRow],
    mut indices: Vec<usize>,
    key_prefix: &str,
    fingerprints: Option<&BTreeMap<String, String>>,
    active_keys: &mut HashSet<String>,
    skipped_unchanged: &mut usize,
    dirty_out: &mut Vec<LlmBatch>,
) -> usize {
    if indices.len() < 2 {
        return 0;
    }
    indices.sort_by(|&a, &b| {
        rows[b]
            .updated_at
            .cmp(&rows[a].updated_at)
            .then_with(|| cmp_id(&rows[a].id, &rows[b].id))
            .then_with(|| a.cmp(&b))
    });
    let mut added_dirty = 0usize;
    for chunk in chunk_no_orphan(&indices, CURATE_BATCH_LIMIT) {
        let anchor = chunk
            .iter()
            .copied()
            .min_by(|&a, &b| cmp_id(&rows[a].id, &rows[b].id))
            .map_or("", |idx| rows[idx].id.as_str());
        let key = format!("{key_prefix}:{anchor}");
        active_keys.insert(key.clone());
        let unchanged = fingerprints.is_some_and(|map| {
            map.get(&key).map(String::as_str)
                == Some(batch_fingerprint_value(rows, &chunk).as_str())
        });
        if unchanged {
            *skipped_unchanged += 1;
            continue;
        }
        dirty_out.push(LlmBatch {
            key,
            indices: chunk,
        });
        added_dirty += 1;
    }
    added_dirty
}

/// Build the full three-layer consolidation plan for one owner's active rows.
///
/// Single producer shared by both real `run_curate` and read-only `preview`.
/// When `fingerprints` is supplied, unchanged batches are filtered out *before*
/// applying [`MAX_CURATE_BATCHES_PER_TICK`] so settled clusters never starve
/// later clusters or unembedded category fallback.
#[must_use]
pub(super) fn plan_consolidation(
    rows: &[CurateRow],
    categories: &[&'static str],
    rotation_cursor: u32,
    fingerprints: Option<&BTreeMap<String, String>>,
) -> ConsolidationPlan {
    let exact_merges = exact_duplicate_groups(rows);
    let mut eliminated = vec![false; rows.len()];
    for merge in &exact_merges {
        for &loser in &merge.loser_indices {
            eliminated[loser] = true;
        }
    }

    let (embedded, unembedded): (Vec<usize>, Vec<usize>) = (0..rows.len())
        .filter(|&i| !eliminated[i])
        .partition(|&i| rows[i].embedding.as_deref().is_some_and(|v| !v.is_empty()));
    let mut similarity_merges = Vec::new();
    let mut llm_batches = Vec::new();
    let mut active_keys = HashSet::new();
    let mut skipped_unchanged_batches = 0usize;

    if embedded.len() >= 2 {
        let all_pairs = pairwise_similarities(rows, &embedded, LLM_CLUSTER_THRESHOLD);
        let mut uf = DisjointSet::new(rows.len());
        for pair in &all_pairs {
            uf.union_bounded(pair.i, pair.j, usize::MAX);
        }

        let mut comp_map: BTreeMap<usize, (Vec<usize>, Vec<SimPair>)> = BTreeMap::new();
        for &idx in &embedded {
            comp_map.entry(uf.find(idx)).or_default().0.push(idx);
        }
        for pair in all_pairs {
            comp_map.entry(uf.find(pair.i)).or_default().1.push(pair);
        }
        let mut components: Vec<(Vec<usize>, Vec<SimPair>)> = comp_map
            .into_values()
            .filter(|(m, _)| m.len() >= 2)
            .collect();
        components.sort_by_key(|(m, _)| m[0]);

        for (members, pairs) in components {
            if members.len() > MAX_CLUSTER_SIZE {
                for sub in split_cluster(&pairs, MAX_CLUSTER_SIZE) {
                    collect_batches(
                        rows,
                        sub,
                        "cluster",
                        fingerprints,
                        &mut active_keys,
                        &mut skipped_unchanged_batches,
                        &mut llm_batches,
                    );
                }
                continue;
            }
            let (merges, rest) =
                near_duplicates(&members, rows, &pairs, SIMILARITY_MERGE_THRESHOLD);
            similarity_merges.extend(merges);
            collect_batches(
                rows,
                rest,
                "cluster",
                fingerprints,
                &mut active_keys,
                &mut skipped_unchanged_batches,
                &mut llm_batches,
            );
        }
    }

    let mut next_cursor = None;
    if llm_batches.len() < MAX_CURATE_BATCHES_PER_TICK && !categories.is_empty() {
        let cat_len = categories.len();
        let start = (rotation_cursor as usize) % cat_len;
        for offset in 0..cat_len {
            let slot = (start + offset) % cat_len;
            let category = categories[slot];
            let scoped: Vec<usize> = unembedded
                .iter()
                .copied()
                .filter(|&i| rows[i].category == category)
                .collect();
            if scoped.len() >= 2 {
                let prefix = format!("unembedded:{category}");
                let added = collect_batches(
                    rows,
                    scoped,
                    &prefix,
                    fingerprints,
                    &mut active_keys,
                    &mut skipped_unchanged_batches,
                    &mut llm_batches,
                );
                next_cursor = Some(u32::try_from((slot + 1) % cat_len).unwrap_or(0));
                if added > 0 {
                    break;
                }
            }
        }
    }

    llm_batches.truncate(MAX_CURATE_BATCHES_PER_TICK);
    ConsolidationPlan {
        exact_merges,
        similarity_merges,
        llm_batches,
        skipped_unchanged_batches,
        active_keys,
        next_cursor,
    }
}

/// Deterministic FNV-1a fingerprint value over a batch's `(id, updated_at)`
/// pairs, independent of the input `indices` order.
#[must_use]
pub(super) fn batch_fingerprint_value(rows: &[CurateRow], indices: &[usize]) -> String {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut ordered = indices.to_vec();
    ordered.sort_by(|&a, &b| {
        cmp_id(&rows[a].id, &rows[b].id).then_with(|| rows[a].updated_at.cmp(&rows[b].updated_at))
    });

    let mut hash = OFFSET;
    let mut absorb = |bytes: &[u8]| {
        for &byte in bytes {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(PRIME);
        }
    };
    for idx in ordered {
        let row = &rows[idx];
        absorb(row.id.as_bytes());
        absorb(&[0xff]);
        absorb(&row.updated_at.to_le_bytes());
    }
    format!("{hash:016x}")
}
