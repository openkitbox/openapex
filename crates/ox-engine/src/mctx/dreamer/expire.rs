//! `expire`: time-decay archival of memories nobody has confirmed or used.
//!
//! The one dreamer task that calls no model. Its policy is a pair of ages
//! over columns the store already keeps, so a tick costs one `UPDATE`:
//!
//! - **Unconfirmed historian facts** ([`crate::mctx::memory::MemoryRow::is_confirmed`]
//!   false — one fold stated them once) that no later fold restated and no
//!   model retrieved within [`UNCONFIRMED_TTL`]. They never rode a request;
//!   archiving them is bookkeeping, not forgetting.
//! - **Confirmed historian facts** that nothing has touched — no write, no
//!   retrieval, no citation — for [`UNUSED_TTL`]. Periodic file verification
//!   (`verified_at`, including SKIP) deliberately does **not** extend this
//!   expiry clock.
//!
//! Rows written on purpose (`ctx_memory`, a retrospective, a merge) never
//! expire: a person or a task decided they matter, and only a person or a
//! verdict should retire them. Archival is sticky: expired, manually archived,
//! verify/curate-archived and merged rows all remain archived on later automatic
//! extraction. Archived rows still count as promotion dedup hits; a repeated
//! fact only bumps the archived row, never reactivates it or inserts a duplicate.
//! `archive_reason` identifies the decision; it does not enable restoration.
//! There is no restore API here.
//!
//! Physical purge of aged archived rows is governed by
//! [`crate::mctx::memory::archive_retention_cutoff`] and
//! [`crate::mctx::memory::purge_archived_memories`].
//!
//! Reference: codex's `memories` prune — a 30-day usage window with the
//! usage counted from the model's own citations — reduced to ox's columns.

use anyhow::Result;

use crate::mctx::memory::{self, ExpirePolicy};
use ox_db::Db;

use super::manifest::ApplyReport;

/// How long an unconfirmed historian fact may wait for a second sighting or a
/// retrieval before it is archived: 30 days.
pub const UNCONFIRMED_TTL: i64 = 30 * DAY_MILLIS;
/// How long a confirmed historian fact may go untouched before it is
/// archived: 180 days.
pub const UNUSED_TTL: i64 = 180 * DAY_MILLIS;

const DAY_MILLIS: i64 = 24 * 60 * 60 * 1000;

/// The archive reason stamped by this task, so an operator can tell an
/// expiry from a curate or verify verdict.
pub const EXPIRE_REASON: &str = "expired: unconfirmed or unused";

/// The policy at `now`: the cut-off instants the store compares against.
#[must_use]
pub(super) fn policy_at(now: i64) -> ExpirePolicy<'static> {
    ExpirePolicy {
        unconfirmed_before: now.saturating_sub(UNCONFIRMED_TTL),
        unused_before: now.saturating_sub(UNUSED_TTL),
        reason: EXPIRE_REASON,
    }
}

/// Run the task for `owner`: one store call, no model. The report counts the
/// rows archived.
pub(super) async fn run_expire(db: &Db, owner: &str, now: i64) -> Result<ApplyReport> {
    let archived = memory::expire_memories(db, owner, &policy_at(now), now).await?;
    Ok(ApplyReport {
        archived,
        ..ApplyReport::default()
    })
}
