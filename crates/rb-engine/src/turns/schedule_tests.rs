//! The one decision of what starts next in a session.

use super::Started;
use crate::inject::InjectSender;
use crate::testing::{FnProvider, TestSession, fake_config, test_session, text};
use rb_ipc::ServerEvent;
use rb_ipc::ServerMessage;
use rb_ipc::stream::{Event, SessionState};
use rb_schema::hook::{Framing, NoteSpec};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// How long a test waits for what it expects before it fails.
const HANG_LIMIT: Duration = Duration::from_secs(30);

/// The requests the model was sent, as text, and their count to wait on.
struct Requests {
    seen: Arc<std::sync::Mutex<Vec<rb_providers::ProviderRequest>>>,
    count: watch::Receiver<usize>,
}

impl Requests {
    async fn reach(&mut self, n: usize) {
        tokio::time::timeout(HANG_LIMIT, self.count.wait_for(|count| *count >= n))
            .await
            .unwrap_or_else(|_| panic!("request {n} never came"))
            .expect("the provider stays");
    }

    fn len(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    /// Whether request `n` carries `needle` anywhere in it.
    fn carries(&self, n: usize, needle: &str) -> bool {
        format!("{:?}", self.seen.lock().unwrap()[n]).contains(needle)
    }
}

/// A session that answers every request, run with `lua`.
async fn session(lua: &str) -> (TestSession, Requests) {
    let (count, rx) = watch::channel(0);
    let (provider, seen) = FnProvider::new(move |n, _| {
        count.send_replace(n + 1);
        text(&format!("reply {n}"))
    });
    let s = test_session(fake_config(), provider, "regular", lua).await;
    (s, Requests { seen, count: rx })
}

fn owner() -> InjectSender {
    InjectSender {
        client: "tui".to_string(),
        owner: true,
    }
}

/// Queue a note that asks to wake `s`, as its owner.
async fn inject_wake(s: &TestSession, key: &str, text: &str) {
    s.app
        .inject(
            &s.id,
            &owner(),
            NoteSpec::new(key, text),
            true,
            Framing::Reminder,
        )
        .await
        .unwrap();
}

/// [`inject_wake`] while `s`'s slot is held, so no wake starts for it then.
async fn held_wake_note(s: &TestSession, key: &str, text: &str) {
    s.app.hold_turn_for_test(&s.id, CancellationToken::new());
    inject_wake(s, key, text).await;
    s.app.free_turn_for_test(&s.id);
}

/// Queue a message for `s` while its slot is held: it waits.
async fn queue_message(s: &TestSession, text: &str) {
    let admitted = s
        .app
        .submit_input(
            &s.id,
            "test",
            crate::turns::Submission {
                content: text.to_string(),
                mentions: Vec::new(),
                images: Vec::new(),
                delivery: rb_ipc::Delivery::Queue,
                client_msg_id: String::new(),
            },
        )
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
}

/// Counts the turns that end in a session: each ends with its idle state.
struct Ends {
    rx: tokio::sync::mpsc::UnboundedReceiver<Arc<ServerMessage>>,
}

impl Ends {
    async fn attach(s: &TestSession) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        s.app.attach_writer(&s.id, tx).await.expect("attach");
        Self { rx }
    }

    async fn next(&mut self) {
        tokio::time::timeout(HANG_LIMIT, async {
            loop {
                let message = self.rx.recv().await.expect("the bus stays open");
                if let ServerMessage::Event(event) = message.as_ref()
                    && matches!(
                        event.event,
                        Event::State {
                            state: SessionState::Idle
                        }
                    )
                {
                    return;
                }
            }
        })
        .await
        .expect("the turn ends");
    }
}

/// A waiting message and a wake note: the message starts the turn, the note
/// rides it, and no wake of the hour is used up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_message_wins_over_a_wake_and_uses_up_none() {
    let (s, mut requests) = session("rb.opt.inject = { max_wakes_per_hour = 1 }").await;
    let mut ends = Ends::attach(&s).await;
    // Both wait while the slot is held, so neither starts on its own.
    s.app.hold_turn_for_test(&s.id, CancellationToken::new());
    inject_wake(&s, "build", "the build finished").await;
    queue_message(&s, "the waiting message").await;
    s.app.free_turn_for_test(&s.id);

    // The stores scheduled the session as they took the news; this decides
    // too, in case those decisions ran while the slot was held.
    s.app.schedule_now(&s.id).await;
    requests.reach(1).await;
    assert!(
        requests.carries(0, "the waiting message"),
        "the message started the turn, not the wake"
    );
    assert!(
        requests.carries(0, "the build finished"),
        "the note rode it"
    );
    ends.next().await;

    // The hour's one wake is still there: the note's own schedule or this
    // one starts it.
    held_wake_note(&s, "test", "the tests passed").await;
    s.app.schedule_now(&s.id).await;
    requests.reach(2).await;
    assert!(requests.carries(1, "the tests passed"));
}

/// Past the hour's cap a note waits for the next turn: no wake turn starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn past_the_wake_cap_a_note_starts_no_turn() {
    let (s, mut requests) = session("rb.opt.inject = { max_wakes_per_hour = 1 }").await;
    let mut ends = Ends::attach(&s).await;
    held_wake_note(&s, "one", "first").await;
    s.app.schedule_now(&s.id).await;
    requests.reach(1).await;
    ends.next().await;

    held_wake_note(&s, "two", "second").await;
    assert_eq!(s.app.schedule_now(&s.id).await, Started::Nothing);
    assert!(!s.app.turn_running(&s.id));
    assert_eq!(requests.len(), 1);
    assert!(!s.app.inject_queue(&s.id).is_empty(), "the note waits");
}

/// A wake turn that ends before its first request (here the session has no
/// permission runtime) used up the wake: the notes it was for no longer ask
/// for another, and the hour holds one wake, not one for every release of the
/// slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wake_turn_that_fails_before_its_first_request_is_not_woken_again() {
    let (s, requests) = session("").await;
    // A session with a record and a bus and no runtime: its turn cannot
    // start a request.
    let record = rb_agent::session::SessionRecord::new(
        "anthropic",
        "claude-sonnet-4-5",
        &s.work.to_string_lossy(),
    );
    let id = record.id.clone();
    s.app.insert_session_for_test(record).await;
    s.app
        .insert_bus_for_test(&id, Arc::new(crate::bus::SessionBus::new(&id)))
        .await;
    s.app
        .inject(
            &id,
            &owner(),
            NoteSpec::new("one", "first"),
            true,
            Framing::Reminder,
        )
        .await
        .unwrap();
    // Whichever decision starts the wake, it starts one.
    tokio::time::timeout(HANG_LIMIT, async {
        while s.app.injects.wakes_in_the_hour(&id) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the note woke the session");
    tokio::time::timeout(HANG_LIMIT, async {
        while s.app.turn_running(&id) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the wake turn ended");

    // The slot is free and the note waits for the next turn.
    assert_eq!(s.app.schedule_now(&id).await, Started::Nothing);
    assert_eq!(s.app.injects.wakes_in_the_hour(&id), 1);
    assert!(!s.app.inject_queue(&id).is_empty(), "the note waits");
    assert_eq!(requests.len(), 0);
}

/// A delegation message for the next turn that names the turn that just
/// ended starts no wake: the turn that follows delivers it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waking_message_for_the_next_turn_waits_for_the_turn_after_this_one() {
    let (s, mut requests) = session("").await;
    let queue = s.app.inject_queue(&s.id);
    queue.begin_turn("just-ended");
    queue.push_message(
        rb_schema::hook::Note::core(NoteSpec::new("child.msg", "from the child")),
        true,
        true,
        Arc::new(|| true),
    );
    assert_eq!(s.app.schedule_now(&s.id).await, Started::Nothing);
    assert_eq!(requests.len(), 0);

    // A turn that is not the one it names takes it.
    queue.begin_turn("the-next");
    assert_eq!(s.app.schedule_now(&s.id).await, Started::Wake);
    requests.reach(1).await;
    assert!(requests.carries(0, "from the child"));
}

/// A held slot starts nothing: the turn that holds it reads the queues, and
/// its release decides again.
#[tokio::test]
async fn a_held_slot_starts_nothing() {
    let (s, requests) = session("").await;
    s.app.hold_turn_for_test(&s.id, CancellationToken::new());
    queue_message(&s, "later").await;
    assert_eq!(s.app.schedule_now(&s.id).await, Started::Nothing);
    assert_eq!(s.app.queued_inputs(&s.id).len(), 1);
    assert_eq!(requests.len(), 0);
    s.app.free_turn_for_test(&s.id);
}

/// A closed session keeps nothing of its inbox: no input queue, no notes,
/// no news epoch.
#[tokio::test]
async fn a_closed_session_keeps_no_inbox() {
    let (s, _) = session("").await;
    s.app.session_queue(&s.id).await;
    s.app
        .inject(
            &s.id,
            &owner(),
            NoteSpec::new("later", "for later"),
            false,
            Framing::Reminder,
        )
        .await
        .unwrap();
    let _news = s.app.inbox.subscribe(&s.id);
    assert!(s.app.inbox_kept(&s.id));
    s.app.close_session(&s.id).await.unwrap();
    assert!(!s.app.inbox_kept(&s.id));
}

/// A wake note the session kept across a restart (a monitor or a job that
/// ended while a swap drained) runs once the session opens again, with no
/// message of the user's.
#[tokio::test]
async fn a_restored_wake_note_runs_when_the_session_opens() {
    use crate::testing::{build_engine, fake_config_in};
    use rb_agent::session::SessionRecord;
    use rb_schema::hook::Note;

    let dir = rb_testing::TestDir::new();
    let config = fake_config_in(&dir, &["anthropic"]);
    let cwd = dir.to_string_lossy().to_string();
    let original = build_engine(config.clone()).unwrap();
    let mut session = SessionRecord::new("anthropic", "claude-sonnet-4-5", &cwd);
    session.permission_mode = Some("regular".into());
    let id = session.id.clone();
    original.store.save(&session).await.unwrap();
    let notes = rb_agent::inject::InjectQueue::new();
    notes
        .open_journal(original.store.place(&session).join("notes.json"))
        .unwrap();
    notes.push(
        Note::core(NoteSpec::new("monitor.1", "Monitor 1 fired.")),
        true,
    );
    original.store.release(&id).await;
    drop(original);

    let called = Arc::new(tokio::sync::Notify::new());
    let signal = called.clone();
    let (provider, requests) = FnProvider::new(move |_, _| {
        signal.notify_one();
        text("seen")
    });
    let resumed = Arc::new(build_engine(config).unwrap());
    resumed.adopt_vm_watch();
    resumed.set_provider_for_test(provider).await;
    resumed
        .open_session(
            Some(id.clone()),
            "anthropic".into(),
            "claude-sonnet-4-5".into(),
            cwd,
        )
        .await
        .unwrap();
    tokio::time::timeout(HANG_LIMIT, called.notified())
        .await
        .expect("the restored wake runs");
    assert!(format!("{:?}", requests.lock().unwrap()[0]).contains("Monitor 1 fired."));
    resumed.close_session(&id).await.unwrap();
}
