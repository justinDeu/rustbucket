use super::*;
use crate::testing::{FnProvider, TestSession, fake_config, test_session, text};
use rb_agent::session::SessionLog;
use rb_agent::session::SessionRecord;
use rb_agent::session::store::SessionStore;
use rb_ipc::ServerEvent;
use rb_schema::transcript::ContentBlock;
use rb_schema::transcript::Role;
use rb_schema::transcript::TranscriptMessage;
use std::sync::Arc;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

async fn fixture() -> (TestSession, Arc<Mailbox>, SessionRecord, u64) {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let parent = s.app.get_runtime(&s.id).await.unwrap();
    let mut child = parent.child("dangerous".into());
    child.ancestor_ids = vec![s.id.clone()];
    child.ancestors = vec![parent.clone()];
    let child = Arc::new(child);
    let mut record = s.app.get_session(&s.id).await.unwrap().lock().await.clone();
    s.app.store.save(&record).await.unwrap();
    record.id = uuid::Uuid::new_v4().to_string();
    record.parent_id = Some(s.id.clone());
    s.app.store.save(&record).await.unwrap();
    s.app
        .sessions
        .insert_runtime(record.id.clone(), child.clone())
        .await;
    s.app.spawns.register(
        &record.id,
        &s.id,
        &s.id,
        "worker",
        "test",
        false,
        CancellationToken::new(),
        Default::default(),
    );
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let client = s.app.get_bus(&s.id).await.unwrap().attach(tx).client_id;
    let mailbox = s
        .app
        .child_mailbox(&record.id, &s.id, &child)
        .await
        .unwrap();
    (s, mailbox, record, client)
}

async fn admit(s: &TestSession, m: &Mailbox, client: u64, id: &str) -> Result<Vec<ServerEvent>> {
    s.app
        .child_steer(
            &s.id,
            &m.child_id,
            client,
            id.into(),
            "context not owner".into(),
        )
        .await
}

fn status(events: &[ServerEvent]) -> Status {
    match events[0] {
        ServerEvent::ChildSteerReceipt { status, .. } => status,
        _ => panic!("receipt"),
    }
}

#[tokio::test]
async fn child_steering_concurrent_retries_durable_and_bounded() {
    let (s, m, mut record, client) = fixture().await;
    let (a, b) = tokio::join!(admit(&s, &m, client, "same"), admit(&s, &m, client, "same"));
    assert_eq!(status(&a.unwrap()), Status::Accepted);
    assert_eq!(status(&b.unwrap()), Status::Pending);
    let saved: Vec<Entry> = serde_json::from_slice(&std::fs::read(&m.path).unwrap()).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].status, Status::Pending);
    assert!(
        s.app
            .child_steer(
                &s.id,
                &m.child_id,
                client,
                "same".into(),
                "different".into()
            )
            .await
            .is_err()
    );
    assert!(
        s.app
            .child_steer(&s.id, &m.child_id, client, "big".into(), "a".repeat(16385))
            .await
            .is_err()
    );
    assert_eq!(
        m.commit_context(&mut record, s.app.store.as_ref())
            .await
            .unwrap()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        status(&admit(&s, &m, client, "same").await.unwrap()),
        Status::Delivered
    );
    assert!(record.owner_inputs.is_empty());
    assert_eq!(
        s.app.store.load(&record.id).await.unwrap().messages.len(),
        record.messages.len()
    );
    assert!(
        m.commit_context(&mut record, s.app.store.as_ref())
            .await
            .unwrap()
            .unwrap()
            .is_empty()
    );
    m.close(&record).await.unwrap();
}

#[tokio::test]
async fn child_steering_disconnected_owner_and_removed_lineage_cancel_without_delivery() {
    for remove in [false, true] {
        let (s, m, mut record, client) = fixture().await;
        admit(&s, &m, client, "pending").await.unwrap();
        if remove {
            s.app.sessions.remove_runtime(&s.id).await;
        } else {
            m.bus.detach(client);
        }
        assert!(admit(&s, &m, client, "new").await.is_err());
        assert!(
            m.commit_context(&mut record, s.app.store.as_ref())
                .await
                .unwrap()
                .unwrap()
                .is_empty()
        );
        assert!(record.messages.is_empty());
        assert_eq!(m.state.lock().await.entries[0].status, Status::Cancelled);
        let saved: Vec<Entry> = serde_json::from_slice(&std::fs::read(&m.path).unwrap()).unwrap();
        assert_eq!(saved[0].status, Status::Cancelled);
        m.close(&record).await.unwrap();
    }
}

struct BarrierLog {
    entered: Notify,
    release: Notify,
    fail: bool,
    store: Arc<SessionStore>,
}
#[async_trait::async_trait]
impl SessionLog for BarrierLog {
    async fn save(&self, record: &SessionRecord) -> Result<()> {
        self.entered.notify_one();
        self.release.notified().await;
        if self.fail {
            anyhow::bail!("deliberate failure");
        }
        self.store.save(record).await
    }
    async fn save_rewind(&self, record: &SessionRecord) -> Result<()> {
        self.save(record).await
    }
}

#[tokio::test]
async fn child_steering_commit_linearizes_before_close_and_runtime_replacement() {
    let (s, m, record, client) = fixture().await;
    admit(&s, &m, client, "pending").await.unwrap();
    let log = Arc::new(BarrierLog {
        entered: Notify::new(),
        release: Notify::new(),
        fail: false,
        store: s.app.store.clone(),
    });
    let commit = {
        let m = m.clone();
        let log = log.clone();
        tokio::spawn(async move {
            let mut record = record;
            m.commit_context(&mut record, log.as_ref()).await.unwrap();
            record
        })
    };
    log.entered.notified().await;
    assert!(
        m.state.try_lock().is_err(),
        "completion cannot cross commit"
    );
    assert!(
        s.app.sessions.runtimes_held(),
        "runtime replacement cannot cross commit"
    );
    let completion = {
        let m = m.clone();
        let record = s.app.store.load(&m.child_id).await.unwrap();
        tokio::spawn(async move { m.close(&record).await })
    };
    let admission = {
        let app = s.app.clone();
        let parent = s.id.clone();
        let child = m.child_id.clone();
        tokio::spawn(async move {
            app.child_steer(&parent, &child, client, "racing".into(), "racing".into())
                .await
        })
    };
    tokio::task::yield_now().await;
    assert!(!completion.is_finished());
    assert!(!admission.is_finished());
    log.release.notify_one();
    let record = commit.await.unwrap();
    completion.await.unwrap().unwrap();
    let _ = admission.await.unwrap();
    assert!(s.app.child_mailboxes.lock().await.is_empty());
    assert_eq!(m.state.lock().await.entries[0].status, Status::Delivered);
    assert_eq!(
        s.app.store.load(&record.id).await.unwrap().messages.len(),
        1
    );
}

#[tokio::test]
async fn child_steering_failed_save_keeps_pending_and_completion_cancels_unused() {
    let (s, m, mut record, client) = fixture().await;
    admit(&s, &m, client, "pending").await.unwrap();
    let log = BarrierLog {
        entered: Notify::new(),
        release: Notify::new(),
        fail: true,
        store: s.app.store.clone(),
    };
    log.release.notify_one();
    assert!(m.commit_context(&mut record, &log).await.is_err());
    assert!(record.messages.is_empty());
    assert_eq!(m.state.lock().await.entries[0].status, Status::Pending);
    m.close(&record).await.unwrap();
    assert_eq!(
        status(&admit(&s, &m, client, "pending").await.unwrap()),
        Status::Cancelled
    );
    assert!(admit(&s, &m, client, "new").await.is_err());
    assert!(s.app.active_turns.lock().await.is_empty());
}

#[tokio::test]
async fn child_steering_admission_failure_is_not_acknowledged() {
    let (s, m, record, client) = fixture().await;
    std::fs::create_dir(&m.path).unwrap();
    assert!(admit(&s, &m, client, "pending").await.is_err());
    assert!(m.state.lock().await.entries.is_empty());
    std::fs::remove_dir(&m.path).unwrap();
    assert_eq!(
        status(&admit(&s, &m, client, "pending").await.unwrap()),
        Status::Accepted
    );
    m.close(&record).await.unwrap();
}

#[tokio::test]
async fn child_steering_contention_blocks_auto_review_and_replacement_revokes() {
    let (s, m, mut record, client) = fixture().await;
    admit(&s, &m, client, "pending").await.unwrap();
    let lock = m.state.lock().await;
    assert!(
        m.has_pending(),
        "Auto review must fail closed while admission/commit holds the lock"
    );
    drop(lock);
    let parent = s.app.get_runtime(&s.id).await.unwrap();
    let replacement = Arc::new(parent.child("dangerous".into()));
    s.app
        .sessions
        .insert_runtime(s.id.clone(), replacement)
        .await;
    assert!(admit(&s, &m, client, "new").await.is_err());
    assert!(
        m.commit_context(&mut record, s.app.store.as_ref())
            .await
            .unwrap()
            .unwrap()
            .is_empty()
    );
    assert_eq!(m.state.lock().await.entries[0].status, Status::Cancelled);
    m.close(&record).await.unwrap();
}

#[tokio::test]
async fn child_steering_restart_receipts_reconcile_without_waking_child() {
    for delivered in [false, true] {
        let (s, m, mut record, client) = fixture().await;
        admit(&s, &m, client, "pending").await.unwrap();
        if delivered {
            // Crash between durable transcript save and delivered journal save.
            let entry = m.state.lock().await.entries[0].clone();
            let mut message = TranscriptMessage::new(
                Role::User,
                vec![ContentBlock::Text {
                    text: entry.message,
                }],
            );
            message.id = entry.message_id;
            record.messages.push(message);
            SessionLog::save_durable(s.app.store.as_ref(), &record)
                .await
                .unwrap();
        }
        s.app.child_mailboxes.lock().await.remove(&record.id);
        s.app.sessions.remove_runtime(&record.id).await;
        let receipt = admit(&s, &m, client, "pending").await.unwrap();
        assert_eq!(
            status(&receipt),
            if delivered {
                Status::Delivered
            } else {
                Status::Cancelled
            }
        );
        assert!(admit(&s, &m, client, "new").await.is_err());
        assert!(s.app.active_turns.lock().await.is_empty());
    }
}

#[tokio::test]
async fn child_steering_close_failure_can_be_retried_without_stale_pending_receipt() {
    let (s, m, record, client) = fixture().await;
    admit(&s, &m, client, "pending").await.unwrap();
    // A failed terminal journal replacement must not permanently strand pending.
    std::fs::create_dir(m.path.with_extension("tmp")).unwrap();
    assert!(m.close(&record).await.is_err());
    assert!(m.state.lock().await.closed);
    assert!(admit(&s, &m, client, "pending").await.is_err());
    std::fs::remove_dir(m.path.with_extension("tmp")).unwrap();
    assert_eq!(
        status(&admit(&s, &m, client, "pending").await.unwrap()),
        Status::Cancelled
    );
    assert!(admit(&s, &m, client, "new").await.is_err());
}

struct AppendThenFail(Arc<SessionStore>);
#[async_trait::async_trait]
impl SessionLog for AppendThenFail {
    async fn save(&self, record: &SessionRecord) -> Result<()> {
        self.0.save(record).await?;
        anyhow::bail!("failure after append, before successful durability fence")
    }
    async fn save_rewind(&self, record: &SessionRecord) -> Result<()> {
        self.save(record).await
    }
}

#[tokio::test]
async fn child_steering_partial_save_failure_reconciles_disk_before_terminal_receipt() {
    let (s, m, mut record, client) = fixture().await;
    admit(&s, &m, client, "pending").await.unwrap();
    assert!(
        m.commit_context(&mut record, &AppendThenFail(s.app.store.clone()))
            .await
            .is_err()
    );
    assert!(
        record.messages.is_empty(),
        "the failed transaction did not update its turn record"
    );
    assert_eq!(
        s.app.store.load(&record.id).await.unwrap().messages.len(),
        1
    );
    m.close(&record).await.unwrap();
    assert_eq!(
        status(&admit(&s, &m, client, "pending").await.unwrap()),
        Status::Delivered
    );
    let saved: Vec<Entry> = serde_json::from_slice(&std::fs::read(&m.path).unwrap()).unwrap();
    assert_eq!(saved[0].status, Status::Delivered);
}

#[tokio::test]
async fn child_steering_completed_runs_release_map_and_bus_and_preserve_replacement() {
    let (s, first, record, client) = fixture().await;
    let bus = first.bus.clone();
    let baseline = Arc::strong_count(&bus);
    let child = s.app.get_runtime(&record.id).await.unwrap();
    first.close(&record).await.unwrap();
    for n in 0..64 {
        let mut record = record.clone();
        record.id = uuid::Uuid::new_v4().to_string();
        s.app.store.save(&record).await.unwrap();
        s.app
            .sessions
            .insert_runtime(record.id.clone(), child.clone())
            .await;
        s.app.spawns.register(
            &record.id,
            &s.id,
            &s.id,
            "worker",
            "test",
            false,
            CancellationToken::new(),
            Default::default(),
        );
        let m = s
            .app
            .child_mailbox(&record.id, &s.id, &child)
            .await
            .unwrap();
        admit(&s, &m, client, &format!("action-{n}")).await.unwrap();
        m.close(&record).await.unwrap();
        assert!(s.app.child_mailboxes.lock().await.is_empty());
        drop(m);
        assert_eq!(Arc::strong_count(&bus), baseline);
    }
    let replacement = s
        .app
        .child_mailbox(&record.id, &s.id, &child)
        .await
        .unwrap();
    first.close(&record).await.unwrap();
    assert!(Arc::ptr_eq(
        s.app.child_mailboxes.lock().await.get(&record.id).unwrap(),
        &replacement
    ));
    replacement.close(&record).await.unwrap();
}

#[tokio::test]
async fn child_steering_completed_parent_reopen_recovers_only_matching_receipts() {
    for delivered in [false, true] {
        let (s, m, mut record, client) = fixture().await;
        admit(&s, &m, client, "prior").await.unwrap();
        if delivered {
            m.commit_context(&mut record, s.app.store.as_ref())
                .await
                .unwrap();
        }
        m.close(&record).await.unwrap();
        s.app.close_session(&s.id).await.unwrap();
        s.app
            .open_session(
                Some(s.id.clone()),
                "anthropic".into(),
                "model".into(),
                crate::testing::scratch_dir().to_string_lossy().into_owned(),
            )
            .await
            .unwrap();
        let bus = s.app.get_bus(&s.id).await.unwrap();
        assert!(!Arc::ptr_eq(&bus, &m.bus));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let owner = bus.attach(tx).client_id;
        assert_eq!(
            status(&admit(&s, &m, owner, "prior").await.unwrap()),
            if delivered {
                Status::Delivered
            } else {
                Status::Cancelled
            }
        );
        assert!(s.app.child_mailboxes.lock().await.is_empty());
        assert!(admit(&s, &m, owner, "new").await.is_err());
        assert!(
            s.app
                .child_steer(&s.id, &m.child_id, owner, "prior".into(), "wrong".into())
                .await
                .is_err()
        );
        let mut unrelated = record.clone();
        unrelated.parent_id = Some("unrelated".into());
        s.app.store.save(&unrelated).await.unwrap();
        assert!(admit(&s, &m, owner, "prior").await.is_err());
        assert!(s.app.active_turns.lock().await.is_empty());
    }
}

#[tokio::test]
async fn child_steering_pending_old_parent_bus_cannot_deliver_after_reopen() {
    let (s, m, mut record, client) = fixture().await;
    admit(&s, &m, client, "pending").await.unwrap();
    s.app.close_session(&s.id).await.unwrap();
    s.app
        .open_session(
            Some(s.id.clone()),
            "anthropic".into(),
            "model".into(),
            crate::testing::scratch_dir().to_string_lossy().into_owned(),
        )
        .await
        .unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let owner = s.app.get_bus(&s.id).await.unwrap().attach(tx).client_id;
    assert!(admit(&s, &m, owner, "new").await.is_err());
    assert!(
        m.commit_context(&mut record, s.app.store.as_ref())
            .await
            .unwrap()
            .unwrap()
            .is_empty()
    );
    assert!(record.messages.is_empty());
    m.close(&record).await.unwrap();
    assert_eq!(
        status(&admit(&s, &m, owner, "pending").await.unwrap()),
        Status::Cancelled
    );
}

#[tokio::test]
async fn child_steering_recovery_rejects_oversized_or_conflicting_journal() {
    let (s, m, record, client) = fixture().await;
    admit(&s, &m, client, "prior").await.unwrap();
    m.close(&record).await.unwrap();
    let entries = m.state.lock().await.entries.clone();
    for invalid in [vec![entries[0].clone(); 513], vec![entries[0].clone(); 2]] {
        m.persist(&invalid).unwrap();
        assert!(admit(&s, &m, client, "prior").await.is_err());
        assert!(s.app.child_mailboxes.lock().await.is_empty());
    }
    std::fs::File::create(&m.path)
        .unwrap()
        .set_len(8 * 1024 * 1024 + 1)
        .unwrap();
    assert!(admit(&s, &m, client, "prior").await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_steering_completion_waits_for_admission_save() {
    let (s, m, record, client) = fixture().await;
    let entered = Arc::new(Notify::new());
    let release = Arc::new(std::sync::Barrier::new(2));
    *m.admission_barrier.lock().unwrap() = Some((entered.clone(), release.clone()));
    let admission = {
        let app = s.app.clone();
        let parent = s.id.clone();
        let child = m.child_id.clone();
        tokio::spawn(async move {
            app.child_steer(
                &parent,
                &child,
                client,
                "racing".into(),
                "context not owner".into(),
            )
            .await
        })
    };
    entered.notified().await;
    let completion = {
        let m = m.clone();
        tokio::spawn(async move { m.close(&record).await })
    };
    tokio::task::yield_now().await;
    assert!(!completion.is_finished());
    release.wait();
    assert_eq!(status(&admission.await.unwrap().unwrap()), Status::Accepted);
    completion.await.unwrap().unwrap();
    assert!(s.app.child_mailboxes.lock().await.is_empty());
    assert_eq!(
        status(&admit(&s, &m, client, "racing").await.unwrap()),
        Status::Cancelled
    );
    assert!(admit(&s, &m, client, "late").await.is_err());
}

#[tokio::test]
async fn child_steering_delivered_receipt_survives_compaction_rewrite() {
    let (s, m, mut record, client) = fixture().await;
    admit(&s, &m, client, "prior").await.unwrap();
    m.commit_context(&mut record, s.app.store.as_ref())
        .await
        .unwrap();
    // Compaction rewrites the transcript without the delivered message id.
    // The terminal journal, not presence in the current context, is authoritative.
    record.messages.clear();
    s.app.store.save_rewind(&record).await.unwrap();
    m.close(&record).await.unwrap();
    assert_eq!(
        status(&admit(&s, &m, client, "prior").await.unwrap()),
        Status::Delivered
    );
    assert!(
        s.app
            .store
            .load(&record.id)
            .await
            .unwrap()
            .messages
            .is_empty()
    );
    assert!(s.app.child_mailboxes.lock().await.is_empty());
    assert!(admit(&s, &m, client, "late").await.is_err());
}
