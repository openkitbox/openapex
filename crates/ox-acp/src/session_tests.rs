use super::*;

#[tokio::test]
async fn detach_finish_disarms_drop_and_uncommitted_drop_clears_flag() {
    let sessions = Sessions::default();
    sessions
        .bind("ses_1".to_owned(), "/work".to_owned(), Some(0), None)
        .expect("bind succeeds");

    // Dropping an unfinished Detach clears detaching so the session stays usable.
    {
        let detach = sessions
            .detach("ses_1")
            .expect("detach succeeds")
            .expect("link exists");
        assert!(
            sessions.directory("ses_1").is_err(),
            "directory must fail while detaching"
        );
        drop(detach);
    }
    assert_eq!(
        sessions.directory("ses_1").expect("link usable after drop"),
        "/work"
    );

    // Calling finish() removes the link and disarms Drop.
    let detach = sessions
        .detach("ses_1")
        .expect("detach succeeds")
        .expect("link exists");
    detach.finish().await.expect("finish succeeds");
    assert!(
        sessions.directory("ses_1").is_err(),
        "removed link must not exist after finish"
    );

    // Re-binding and detaching again leaves detaching set cleanly.
    sessions
        .bind("ses_1".to_owned(), "/work2".to_owned(), Some(0), None)
        .expect("rebind succeeds");
    let second = sessions
        .detach("ses_1")
        .expect("second detach succeeds")
        .expect("rebound link exists");
    assert!(
        sessions
            .lock()
            .expect("lock available")
            .links
            .get("ses_1")
            .is_some_and(|link| link.detaching),
        "rebound link must remain detaching"
    );
    second.finish().await.expect("second finish succeeds");
}

#[tokio::test]
async fn restore_generation_is_monotonic_and_stale_drop_is_noop() {
    let sessions = Sessions::default();
    let stale_restore = sessions
        .begin_restore("ses_1", "/work".to_owned())
        .expect("first begin_restore succeeds");
    let first_gen = stale_restore.generation;
    assert_ne!(first_gen, 0, "restore generation must be non-zero");

    // Concurrent detach removes the provisional link while stale_restore is still alive.
    let detach = sessions
        .detach("ses_1")
        .expect("detach succeeds")
        .expect("provisional link exists");
    detach.finish().await.expect("detach finish succeeds");

    // A fresh restore for the same session ID must allocate a strictly newer generation.
    let active_restore = sessions
        .begin_restore("ses_1", "/work2".to_owned())
        .expect("second begin_restore succeeds");
    assert!(
        active_restore.generation > first_gen,
        "generation must increase monotonically across remove/recreate: {} vs {}",
        active_restore.generation,
        first_gen
    );

    // Dropping the stale restore must neither remove nor clear the newer restore.
    drop(stale_restore);
    {
        let state = sessions.lock().expect("lock available");
        let link = state
            .links
            .get("ses_1")
            .expect("newer restoring link must remain present");
        assert!(link.restoring, "newer restore flag must stay set");
        assert_eq!(link.restore_generation, active_restore.generation);
    }

    active_restore
        .commit("/work2".to_owned(), Some(200_000))
        .expect("newer restore must commit cleanly");
    assert_eq!(
        sessions.directory("ses_1").expect("committed link usable"),
        "/work2"
    );
    assert_eq!(sessions.context_window("ses_1"), Some(200_000));
}

#[tokio::test]
async fn restore_drop_preserves_link_owned_by_concurrent_detach() {
    let sessions = Sessions::default();
    let restore = sessions
        .begin_restore("ses_new", "/work".to_owned())
        .expect("begin_restore succeeds");
    let detach = sessions
        .detach("ses_new")
        .expect("detach succeeds")
        .expect("provisional link exists");

    // Commit fails because detaching is set, and Restore::drop must NOT remove
    // the link owned by Detach.
    assert!(
        restore.commit("/work".to_owned(), Some(100_000)).is_err(),
        "commit must fail while detaching"
    );
    {
        let state = sessions.lock().expect("lock available");
        let link = state
            .links
            .get("ses_new")
            .expect("detaching link must not be removed by Restore::drop");
        assert!(link.detaching, "detaching must stay true for Detach");
        assert!(
            !link.restoring,
            "restoring must be cleared by Restore::drop"
        );
        assert_eq!(link.restore_generation, 0);
    }

    detach.finish().await.expect("detach finish succeeds");
    assert!(
        !sessions
            .lock()
            .expect("lock available")
            .links
            .contains_key("ses_new"),
        "Detach::finish must remove the link"
    );
}

#[test]
fn restoring_and_active_turn_guards_fail_closed() {
    let sessions = Sessions::default();
    let restore = sessions
        .begin_restore("ses_1", "/work".to_owned())
        .expect("begin_restore succeeds");

    // All with_link operations fail closed while restoring.
    assert!(
        sessions.directory("ses_1").is_err(),
        "directory must reject restoring link"
    );
    assert!(
        sessions.begin_turn("ses_1").is_err(),
        "begin_turn must reject restoring link"
    );
    assert!(
        sessions.cancel("ses_1").is_err(),
        "cancel must reject restoring link"
    );

    restore
        .commit("/work".to_owned(), Some(128_000))
        .expect("commit succeeds");
    assert_eq!(
        sessions.directory("ses_1").expect("directory succeeds"),
        "/work"
    );

    // Dropping an uncommitted restore on an existing link preserves the link.
    {
        let existing_restore = sessions
            .begin_restore("ses_1", "/other".to_owned())
            .expect("re-restore succeeds");
        assert!(sessions.begin_turn("ses_1").is_err());
        drop(existing_restore);
    }
    assert_eq!(
        sessions
            .directory("ses_1")
            .expect("existing link preserved after failed restore"),
        "/work"
    );

    // begin_restore rejects sessions with an active turn until the turn finishes.
    let (_dir, turn) = sessions.begin_turn("ses_1").expect("begin_turn succeeds");
    assert!(
        sessions.begin_restore("ses_1", "/work".to_owned()).is_err(),
        "begin_restore must reject session with active turn"
    );
    turn.finished.cancel();
    let after_turn = sessions
        .begin_restore("ses_1", "/work".to_owned())
        .expect("begin_restore succeeds after turn finishes");
    after_turn
        .commit("/work".to_owned(), Some(256_000))
        .expect("commit after turn succeeds");
    assert_eq!(sessions.context_window("ses_1"), Some(256_000));
}
