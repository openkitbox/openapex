use std::sync::Arc;
use std::sync::Mutex;

use ox_db::Db;
use serde_json::json;

use super::{JobFilter, JobStatus, Jobs};

#[test]
fn cancel_and_cancel_quiet_forward_mode_after_releasing_state_lock() {
    let jobs = Arc::new(Jobs::default());
    let _running = jobs.record_running("job-1", "ses-1", "subagent", "child", None);

    let recorded: Arc<Mutex<Vec<(bool, usize)>>> = Arc::new(Mutex::new(Vec::new()));
    jobs.register_cancel_with_mode("job-1", {
        let jobs = Arc::clone(&jobs);
        let recorded = Arc::clone(&recorded);
        Arc::new(move |quiet| {
            // Re-entering `jobs.snapshot` proves `Jobs::state` is not held here.
            let count = jobs.snapshot(JobFilter::default()).len();
            recorded
                .lock()
                .expect("recorded mutex")
                .push((quiet, count));
            true
        })
    });

    assert!(jobs.cancel("job-1"), "cancel should fire callback");
    assert!(
        jobs.cancel_quiet("job-1"),
        "cancel_quiet should fire callback while job is still running"
    );

    let calls = recorded.lock().expect("recorded mutex").clone();
    assert_eq!(calls, vec![(false, 1), (true, 1)]);
}

#[test]
fn legacy_register_cancel_runs_for_both_modes() {
    let jobs = Jobs::default();
    let generation = jobs.record_running("job-legacy", "ses-1", "shell", "sleep", None);
    let hits = Arc::new(Mutex::new(0usize));
    jobs.register_cancel("job-legacy", {
        let hits = Arc::clone(&hits);
        Arc::new(move || {
            *hits.lock().expect("hits mutex") += 1;
            true
        })
    });

    assert!(jobs.cancel("job-legacy"));
    assert!(jobs.cancel_quiet("job-legacy"));
    jobs.complete(
        "job-legacy",
        generation.generation,
        JobStatus::Cancelled,
        None,
    );
    assert!(
        !jobs.cancel("job-legacy"),
        "settled job must not invoke cancel callback"
    );
    assert_eq!(*hits.lock().expect("hits mutex"), 2);
}

#[tokio::test]
async fn complete_with_quiet_persists_quiet_flag_after_flush() -> anyhow::Result<()> {
    let unattached = Jobs::default();
    unattached.flush().await?;

    let db = Db::open_in_memory().await?;
    let jobs = Jobs::default();
    jobs.attach_db(db.clone());

    let quiet_gen = jobs.record_running(
        "job-quiet",
        "ses-parent",
        "subagent",
        "quiet child",
        Some(json!({
            "childSessionID": "job-quiet",
            "agent": "explore",
            "description": "quiet child",
        })),
    );
    let loud_gen = jobs.record_running(
        "job-loud",
        "ses-parent",
        "subagent",
        "loud child",
        Some(json!({
            "childSessionID": "job-loud",
            "agent": "explore",
            "description": "loud child",
        })),
    );

    jobs.complete_with_quiet(
        "job-quiet",
        quiet_gen.generation,
        JobStatus::Cancelled,
        Some("subagent cancelled"),
        true,
    );
    jobs.complete_with_quiet(
        "job-loud",
        loud_gen.generation,
        JobStatus::Cancelled,
        Some("subagent cancelled"),
        false,
    );
    jobs.flush().await?;

    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT id, status, COALESCE(json_extract(metadata, '$.quiet'), 0) \
               FROM job ORDER BY id",
        )
        .await?;
    let mut rows = stmt.query(()).await?;
    let mut persisted: Vec<(String, String, i64)> = Vec::new();
    while let Some(row) = rows.next().await? {
        persisted.push((row.get(0)?, row.get(1)?, row.get(2)?));
    }
    assert_eq!(
        persisted,
        vec![
            ("job-loud".to_owned(), "cancelled".to_owned(), 0),
            ("job-quiet".to_owned(), "cancelled".to_owned(), 1),
        ]
    );

    jobs.shutdown().await?;
    Ok(())
}

#[test]
fn cyclic_session_parents_terminate_without_self_descendant() {
    let jobs = Jobs::default();
    let _job_b = jobs.record_running("job-b", "ses-b", "subagent", "child b", None);
    let _job_c = jobs.record_running("job-c", "ses-c", "subagent", "child c", None);

    // Corrupt parent cycle `ses-a -> ses-b -> ses-a`, plus `ses-c -> ses-b`.
    jobs.record_session_parent("ses-b", Some("ses-a"));
    jobs.record_session_parent("ses-a", Some("ses-b"));
    jobs.record_session_parent("ses-c", Some("ses-b"));

    let descendants_of_a = jobs.descendant_sessions("ses-a");
    assert!(
        !descendants_of_a.contains("ses-a"),
        "a session must never classify itself as its own descendant in a cycle: {descendants_of_a:?}"
    );
    assert!(descendants_of_a.contains("ses-b"));
    assert!(descendants_of_a.contains("ses-c"));

    let mut ids: Vec<String> = jobs
        .snapshot(JobFilter {
            session_id: Some("ses-a"),
            descendants: true,
            ..JobFilter::default()
        })
        .into_iter()
        .map(|job| job.id)
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["job-b".to_owned(), "job-c".to_owned()]);
}

#[test]
fn ancestors_returns_empty_for_root_and_ordered_chain_for_descendants() {
    let jobs = Jobs::default();
    jobs.record_session_parent("ses-b", Some("ses-a"));
    jobs.record_session_parent("ses-c", Some("ses-b"));

    assert!(
        jobs.ancestors("ses-a").is_empty(),
        "root session must have no ancestors"
    );
    assert!(
        jobs.ancestors("unknown").is_empty(),
        "unknown session must have no ancestors"
    );
    assert_eq!(jobs.ancestors("ses-b"), vec!["ses-a".to_owned()]);
    assert_eq!(
        jobs.ancestors("ses-c"),
        vec!["ses-b".to_owned(), "ses-a".to_owned()]
    );
}

#[test]
fn ancestors_terminates_cleanly_on_cyclic_parent_maps() {
    let jobs = Jobs::default();
    // Direct self-cycle.
    jobs.record_session_parent("ses-self", Some("ses-self"));
    assert!(
        jobs.ancestors("ses-self").is_empty(),
        "self-cycle must not include the session itself"
    );

    // Two-node cycle plus a child attached to it: `ses-c -> ses-b -> ses-a -> ses-b`.
    jobs.record_session_parent("ses-b", Some("ses-a"));
    jobs.record_session_parent("ses-a", Some("ses-b"));
    jobs.record_session_parent("ses-c", Some("ses-b"));

    assert_eq!(jobs.ancestors("ses-a"), vec!["ses-b".to_owned()]);
    assert_eq!(jobs.ancestors("ses-b"), vec!["ses-a".to_owned()]);
    assert_eq!(
        jobs.ancestors("ses-c"),
        vec!["ses-b".to_owned(), "ses-a".to_owned()]
    );
}
