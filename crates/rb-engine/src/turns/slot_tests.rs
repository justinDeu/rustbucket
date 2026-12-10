//! What letting go of a turn slot does, at every holder that is not a turn:
//! the admission goes with the slot, and what waited for the session starts.

use crate::Engine;
use crate::inject::InjectSender;
use crate::testing::{FnProvider, TestSession, fake_config, test_session, text};
use rb_ipc::ServerEvent;
use rb_schema::hook::{Framing, NoteSpec};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// How long a test waits for what it expects before it fails.
const HANG_LIMIT: Duration = Duration::from_secs(10);

/// A session whose model answers `reply N`, and the count of its requests.
async fn session() -> (TestSession, watch::Receiver<usize>) {
    let (count, requests) = watch::channel(0);
    let (provider, _) = FnProvider::new(move |n, _| {
        count.send_replace(n + 1);
        text(&format!("reply {n}"))
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    (s, requests)
}

/// Wait until the model was sent `n` requests.
async fn requests_reach(requests: &mut watch::Receiver<usize>, n: usize) {
    tokio::time::timeout(HANG_LIMIT, requests.wait_for(|count| *count >= n))
        .await
        .unwrap_or_else(|_| panic!("request {n} never came"))
        .expect("the provider stays");
}

/// Rewind session `id` to before its newest turn, through the engine's own
/// rewind.
async fn rewind_last(app: Arc<Engine>, id: String) {
    let listed = app.list_turns(&id).await.unwrap().remove(0);
    let ServerEvent::TurnList {
        revision, turns, ..
    } = listed
    else {
        panic!("expected TurnList, got {listed:?}")
    };
    let last = turns.last().expect("a turn to rewind");
    let events = app
        .rewind_session(
            &id,
            &last.message_id,
            revision,
            rb_ipc::SnapshotRestore::Conversation,
        )
        .await
        .unwrap();
    assert!(events.is_empty(), "the rewind went through: {events:?}");
}

/// Wait until something holds `id`'s slot. The holder takes it on a task of
/// its own and tells nobody, so this looks again after each yield.
async fn until_held(app: &Engine, id: &str) {
    tokio::time::timeout(HANG_LIMIT, async {
        while !app.turn_running(id) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the slot is taken");
}

fn queued(text: &str) -> crate::turns::Submission {
    crate::turns::Submission {
        content: text.to_string(),
        mentions: Vec::new(),
        images: Vec::new(),
        delivery: rb_ipc::Delivery::Queue,
        client_msg_id: String::new(),
    }
}

/// A rewind holds the slot and its admission like a turn does. Freeing one
/// and not the other once left the admission behind, and the next swap's
/// drain waited for it forever.
#[tokio::test]
async fn a_swap_drains_after_a_rewind() {
    let (s, _) = session().await;
    s.send("turn 1", CancellationToken::new()).await;
    s.send("turn 2", CancellationToken::new()).await;
    rewind_last(s.app.clone(), s.id.clone()).await;
    assert!(!s.app.turn_running(&s.id));

    let epoch = s.app.begin_swap().unwrap();
    s.app
        .drain_handoff(epoch, HANG_LIMIT)
        .await
        .expect("nothing is left to wait for");
    s.app.abort_handoff();
}

/// A message admitted while a rewind holds the slot starts once the rewind
/// lets go of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_queued_during_a_rewind_starts_after_it() {
    let (s, mut requests) = session().await;
    s.send("turn 1", CancellationToken::new()).await;
    s.send("turn 2", CancellationToken::new()).await;
    // The rewind takes the slot, then waits for the record held here.
    let record = s.handle.lock().await;
    let rewind = tokio::spawn(rewind_last(s.app.clone(), s.id.clone()));
    until_held(&s.app, &s.id).await;
    let admitted = s
        .app
        .submit_input(&s.id, "test", queued("waited"))
        .await
        .unwrap();
    assert!(
        matches!(
            admitted,
            ServerEvent::InputAdmitted {
                outcome: rb_ipc::Admission::Pending,
                ..
            }
        ),
        "{admitted:?}"
    );
    drop(record);
    rewind.await.unwrap();
    requests_reach(&mut requests, 3).await;
}

/// The owner's text stored without a wake holds the slot while it is
/// saved. A note that asked to wake the session meanwhile runs once it lets
/// go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stored_owner_text_lets_a_waiting_wake_run() {
    let (s, mut requests) = session().await;
    let owner = InjectSender {
        client: "tui".to_string(),
        owner: true,
    };
    // The text takes the slot, then waits for the record held here.
    let record = s.handle.lock().await;
    let stored = tokio::spawn({
        let (app, id, owner) = (s.app.clone(), s.id.clone(), owner.clone());
        async move {
            app.inject(
                &id,
                &owner,
                NoteSpec::new("text", "stored for later"),
                false,
                Framing::User,
            )
            .await
            .unwrap();
        }
    });
    until_held(&s.app, &s.id).await;
    s.app
        .inject(
            &s.id,
            &owner,
            NoteSpec::new("build", "the build finished"),
            true,
            Framing::Reminder,
        )
        .await
        .unwrap();
    assert_eq!(*requests.borrow(), 0);
    drop(record);
    stored.await.unwrap();
    requests_reach(&mut requests, 1).await;
}

/// What a slot's release starts runs on tasks that hold no strong handle on
/// the engine. An engine its owner drops right after, at the end of a test
/// or behind a swap's fence, is gone, and its session locks with it.
#[tokio::test]
async fn a_released_slot_keeps_no_engine_alive() {
    let (s, _) = session().await;
    let before = Arc::strong_count(&s.app);
    let slot = crate::TurnRunner::new(s.app.clone())
        .claim(&s.id)
        .await
        .expect("the slot is free");
    // On this runtime's one thread, the drains it starts have not run yet.
    slot.release();
    assert_eq!(Arc::strong_count(&s.app), before);
}

/// A guard dropped with no call frees its slot, and an earlier guard never
/// frees a later claim's.
#[tokio::test]
async fn a_slot_frees_once_and_only_its_own_claim() {
    let (s, _) = session().await;
    let runner = crate::TurnRunner::new(s.app.clone());
    let first = runner.claim(&s.id).await.expect("the slot is free");
    assert!(runner.claim(&s.id).await.is_none(), "one holder at a time");
    drop(first);
    assert!(!s.app.turn_running(&s.id));

    // A test takes the slot away and another claim holds it: the first
    // guard's release must not free the second's.
    let stale = runner.claim(&s.id).await.expect("the slot is free");
    s.app.free_turn_for_test(&s.id);
    let second = runner.claim(&s.id).await.expect("the slot is free");
    stale.release();
    assert!(s.app.turn_running(&s.id), "the second claim still holds it");
    second.release();
    assert!(!s.app.turn_running(&s.id));
}
