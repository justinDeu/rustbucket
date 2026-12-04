//! Per-session locks and attaching to a session.

use super::*;

/// Two concurrent operations on different sessions must NOT serialize.
/// The old `Arc<Mutex<Engine>>` made this impossible; the refactored
/// Engine proves it by holding two per-session locks at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_session_locks_are_independent() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));

    let s1 = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let s2 = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let s1_id = s1.id.clone();
    let s2_id = s2.id.clone();
    app.insert_session_for_test(s1).await;
    app.insert_session_for_test(s2).await;

    // Each task holds its session's lock and waits for the other to hold
    // its own. If the locks were shared (or Engine itself were a Mutex),
    // the second task could never take its lock and the barrier would not
    // open.
    let both_hold = Arc::new(tokio::sync::Barrier::new(2));
    let spawn_holder = |id: String| {
        let app = app.clone();
        let both_hold = both_hold.clone();
        tokio::spawn(async move {
            let s = app.get_session(&id).await.expect("session");
            let _guard = s.lock().await;
            both_hold.wait().await;
        })
    };
    let t1 = spawn_holder(s1_id);
    let t2 = spawn_holder(s2_id);
    tokio::time::timeout(rb_testing::HANG_LIMIT, async {
        t1.await.unwrap();
        t2.await.unwrap();
    })
    .await
    .expect("per-session locks should not serialize");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_replays_transcript_and_owner_check() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));

    // Build a session by hand (open_session would try to construct a
    // real provider — we just need a SessionRecord in memory).
    let mut s = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let session_id = s.id.clone();
    s.messages
        .push(rb_schema::transcript::TranscriptMessage::assistant_text(
            "hello world",
        ));
    app.insert_session_for_test(s).await;
    // open_session is what normally creates the bus — for this
    // test, drop one in directly.
    app.sessions
        .insert_bus(session_id.clone(), Arc::new(SessionBus::new(&session_id)))
        .await;

    let (tx1, _rx1) = tokio::sync::mpsc::unbounded_channel();
    let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();

    let (h1, transcript1) = app
        .attach_writer(&session_id, tx1)
        .await
        .expect("first attach");
    assert!(h1.is_input_owner, "first attacher owns input");
    assert_eq!(
        transcript1.messages.len(),
        1,
        "transcript replayed on attach"
    );

    let (h2, transcript2) = app
        .attach_writer(&session_id, tx2)
        .await
        .expect("second attach");
    assert!(!h2.is_input_owner, "second attacher is read-only");
    assert_eq!(
        transcript2.messages.len(),
        1,
        "second attacher also gets replay"
    );

    assert!(app.is_input_owner(&session_id, h1.client_id).await);
    assert!(!app.is_input_owner(&session_id, h2.client_id).await);

    // Detach owner — observer does NOT auto-promote (matches
    // SessionBus contract), but a future attach claims ownership.
    app.detach_writer(&session_id, h1.client_id).await;
    assert!(!app.is_input_owner(&session_id, h2.client_id).await);

    let (tx3, _rx3) = tokio::sync::mpsc::unbounded_channel();
    let (h3, _) = app
        .attach_writer(&session_id, tx3)
        .await
        .expect("third attach");
    assert!(h3.is_input_owner, "next attacher claims released ownership");
}

#[tokio::test]
async fn attach_to_unknown_session_errors() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let err = app
        .attach_writer("does-not-exist", tx)
        .await
        .expect_err("expected error");
    assert!(err.to_string().contains("no live session"));
}

/// Two operations on the SAME session DO serialize (intentional —
/// turns within a session must be ordered). This is the inverse of
/// the above test, so we know the per-session lock is doing its job.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_session_locks_serialize() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));

    let s = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let s_id = s.id.clone();
    app.insert_session_for_test(s).await;

    let app1 = app.clone();
    let app2 = app.clone();
    let id1 = s_id.clone();
    let id2 = s_id.clone();

    let started = Instant::now();
    let t1 = tokio::spawn(async move {
        let s = app1.get_session(&id1).await.expect("s");
        let _guard = s.lock().await;
        tokio::time::sleep(Duration::from_millis(150)).await;
    });
    let t2 = tokio::spawn(async move {
        let s = app2.get_session(&id2).await.expect("s");
        let _guard = s.lock().await;
        tokio::time::sleep(Duration::from_millis(150)).await;
    });
    t1.await.unwrap();
    t2.await.unwrap();
    let elapsed = started.elapsed();

    assert!(
        elapsed >= Duration::from_millis(290),
        "same-session locks must serialize; observed {elapsed:?}"
    );
}

/// The client that opened a session already has its transcript: attaching
/// it copies nothing and does not wait for a turn that holds the record.
#[tokio::test]
async fn attaching_the_opening_client_does_not_wait_for_the_record() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let s = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let session_id = s.id.clone();
    app.insert_session_for_test(s).await;
    app.sessions
        .insert_bus(session_id.clone(), Arc::new(SessionBus::new(&session_id)))
        .await;
    let record = app.get_session(&session_id).await.expect("record");
    let _turn = record.lock().await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let handle = tokio::time::timeout(
        Duration::from_secs(5),
        app.attach_as(&session_id, tx, rb_ipc::ClientKind::default()),
    )
    .await
    .expect("the attach waited for the record")
    .expect("attach");
    assert!(handle.is_input_owner);
}
