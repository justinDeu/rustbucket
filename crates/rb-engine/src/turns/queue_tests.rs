use super::*;
use crate::turns::Submission;
use rb_schema::transcript::ContentBlock;
use tokio_util::sync::CancellationToken;

fn text(text: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text {
        text: text.to_string(),
    }]
}

/// `id` admitted as one queued line of `body`, with its owner text.
fn admit(queue: &SessionQueue, id: &str, delivery: Delivery, body: &str) -> Admitted {
    queue
        .admit(
            id,
            delivery,
            text(body),
            "tui".to_string(),
            Some(body.to_string()),
        )
        .unwrap_or_else(|e| panic!("{id} could not be admitted: {e}"))
}

fn item(queue: &SessionQueue, id: &str, delivery: Delivery, body: &str) -> QueueItem {
    let Admitted::Fresh(item) = admit(queue, id, delivery, body) else {
        panic!("{id} was admitted before");
    };
    item
}

fn ids(queue: &SessionQueue) -> Vec<String> {
    queue.list().into_iter().map(|i| i.client_msg_id).collect()
}

#[test]
fn atomic_queue_write_is_private_and_refuses_symlink_temporary_file() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = rb_testing::TestDir::new();
    let path = dir.join("queue.json");
    write_atomically(&dir, &path, b"first", true).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let victim = dir.join("other");
    std::fs::write(&victim, b"untouched").unwrap();
    symlink(&victim, dir.join(".queue.json.tmp")).unwrap();
    assert!(write_atomically(&dir, &path, b"second", true).is_err());
    assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
    assert_eq!(std::fs::read(&path).unwrap(), b"first");
}

#[test]
fn admission_numbers_rise_from_one_and_a_repeat_keeps_its_number() {
    let queue = SessionQueue::new(None);
    assert_eq!(item(&queue, "a", Delivery::Queue, "one").seq, 1);
    assert_eq!(item(&queue, "b", Delivery::Queue, "two").seq, 2);
    assert_eq!(
        admit(&queue, "a", Delivery::Queue, "one again"),
        Admitted::Repeat { seq: 1 }
    );
    assert_eq!(queue.seen("b"), Some(2));
    assert_eq!(queue.seen("c"), None);
    assert_eq!(item(&queue, "c", Delivery::Queue, "three").seq, 3);
}

#[test]
fn the_repeat_check_remembers_the_last_ids_only() {
    let queue = SessionQueue::new(None);
    for n in 0..SEEN_KEPT + 3 {
        // Each is delivered as it is admitted: the ids pile up in the
        // repeat check, not in the waiting list, whose own limit stands.
        let item = item(&queue, &format!("m{n}"), Delivery::Queue, "body");
        queue.settle(&[item.message_id]);
    }
    assert_eq!(queue.seen("m0"), None, "the oldest ids are forgotten");
    assert!(queue.seen(&format!("m{}", SEEN_KEPT + 2)).is_some());
}

#[test]
fn escape_transition_is_idempotent_even_after_the_next_turn_is_claimed() {
    let queue = SessionQueue::new(None);
    item(&queue, "a", Delivery::Queue, "first");
    item(&queue, "b", Delivery::Queue, "second");
    assert_eq!(queue.prioritize_oldest(Some("esc-1")), Some(true));
    assert_eq!(queue.claim_next(false).unwrap().client_msg_id, "a");
    // A repeated key event arrives after the selected turn has started. It
    // must neither select b nor cancel a; a new transition may still do so.
    assert_eq!(queue.prioritize_oldest(Some("esc-1")), None);
    assert_eq!(queue.prioritize_oldest(Some("esc-2")), Some(true));
    assert_eq!(queue.claim_next(false).unwrap().client_msg_id, "b");
}

#[test]
fn selected_steer_cannot_be_stolen_after_cancellation_check() {
    let queue = SessionQueue::new(None);
    let selected = item(&queue, "a", Delivery::Steer, "image and text");
    item(&queue, "b", Delivery::Queue, "later");
    assert_eq!(queue.prioritize_oldest(Some("esc")), Some(true));
    // The old turn passed its cancel check before Esc; its next delivery
    // point now races the cancellation. The selected steer belongs to the
    // next turn, including its original content and position.
    assert!(!queue.has_steers());
    assert!(queue.claim_steers().is_empty());
    assert_eq!(ids(&queue), ["a", "b"]);
    let next = queue.claim_next(false).unwrap();
    assert_eq!(next.client_msg_id, selected.client_msg_id);
    assert_eq!(next.content, selected.content);
}

#[test]
fn an_interrupt_starts_the_next_turn_before_older_messages() {
    let queue = SessionQueue::new(None);
    item(&queue, "a", Delivery::Queue, "first");
    item(&queue, "b", Delivery::Steer, "second");
    item(&queue, "c", Delivery::Interrupt, "now");
    assert_eq!(queue.claim_next(false).unwrap().client_msg_id, "c");
    assert_eq!(queue.claim_next(false).unwrap().client_msg_id, "a");
    assert_eq!(queue.claim_next(false).unwrap().client_msg_id, "b");
    assert!(queue.claim_next(false).is_none(), "all are taken");
}

#[test]
fn while_an_approval_waits_only_an_interrupt_starts_a_turn() {
    let queue = SessionQueue::new(None);
    item(&queue, "a", Delivery::Queue, "first");
    assert!(!queue.has_startable(true));
    assert!(queue.claim_next(true).is_none());
    item(&queue, "b", Delivery::Interrupt, "now");
    assert!(queue.has_startable(true));
    assert_eq!(queue.claim_next(true).unwrap().client_msg_id, "b");
    assert!(queue.claim_next(true).is_none());
    assert_eq!(queue.claim_next(false).unwrap().client_msg_id, "a");
}

#[test]
fn a_running_turn_takes_the_steers_and_leaves_the_rest() {
    let queue = Arc::new(SessionQueue::new(None));
    let steer = item(&queue, "s", Delivery::Steer, "tabs");
    item(&queue, "q", Delivery::Queue, "later");
    item(&queue, "i", Delivery::Interrupt, "now");
    let view = SteerView {
        session_id: "s1".into(),
        queue: queue.clone(),
        bus: None,
    };
    assert!(view.has_pending());
    let pending = view.pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].message_id, steer.message_id);
    assert_eq!(pending[0].content, text("tabs"));

    // The turn stores it, then says so: it leaves, the others stay.
    view.delivered(std::slice::from_ref(&steer.message_id));
    assert_eq!(ids(&queue), ["q", "i"]);
    assert!(!view.has_pending());
}

#[test]
fn a_taken_message_cannot_be_edited_or_removed_until_the_claim_is_released() {
    let queue = SessionQueue::new(None);
    item(&queue, "a", Delivery::Steer, "one");
    item(&queue, "b", Delivery::Queue, "two");
    queue.claim_steers();
    assert!(
        matches!(
            queue.edit("a", text("changed"), "changed".into()),
            Ok(Edited::Missing)
        ),
        "a turn is taking it"
    );
    assert!(matches!(queue.remove("a"), Ok(Removed::Missing)));
    assert!(matches!(
        queue.edit("b", text("two, edited"), "two, edited".into()),
        Ok(Edited::Done)
    ));
    assert!(matches!(&queue.remove("b"), Ok(Removed::Out(item)) if item.text() == "two, edited"));

    // The turn ended without storing it.
    queue.release_claims();
    assert!(matches!(
        queue.edit("a", text("changed"), "changed".into()),
        Ok(Edited::Done)
    ));
    assert_eq!(queue.list()[0].text, "changed");
}

#[test]
fn editing_keeps_the_place_and_the_delivery() {
    let queue = SessionQueue::new(None);
    item(&queue, "a", Delivery::Queue, "one");
    item(&queue, "b", Delivery::Steer, "two");
    assert!(matches!(
        queue.edit("a", text("one, again"), "one, again".into()),
        Ok(Edited::Done)
    ));
    let listed = queue.list();
    assert_eq!(listed[0].client_msg_id, "a");
    assert_eq!(listed[0].text, "one, again");
    assert_eq!(listed[0].delivery, Delivery::Queue);
    assert_eq!(listed[0].seq, 1);
    assert!(matches!(
        queue.edit("nope", text("x"), "x".into()),
        Ok(Edited::Missing)
    ));
}

#[test]
fn what_waits_is_still_there_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue.json");
    let queue = SessionQueue::new(Some(path.clone()));
    item(&queue, "a", Delivery::Queue, "one");
    item(&queue, "b", Delivery::Steer, "two");
    let settled = queue.claim_next(false).unwrap();
    queue.settle(&[settled.message_id]);
    drop(queue);

    let none = HashSet::new();
    let again = SessionQueue::load(path.clone(), &none);
    assert_eq!(ids(&again), ["b"]);
    // The numbers go on and a repeat of a message that left is still a repeat.
    assert_eq!(
        admit(&again, "a", Delivery::Queue, "one"),
        Admitted::Repeat { seq: 1 }
    );
    assert_eq!(item(&again, "c", Delivery::Queue, "three").seq, 3);
    // A taken message is not taken after the restart.
    assert_eq!(again.claim_next(false).unwrap().client_msg_id, "b");
}

#[test]
fn a_message_the_log_holds_already_is_forgotten_on_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue.json");
    let queue = SessionQueue::new(Some(path.clone()));
    let stored = item(&queue, "a", Delivery::Steer, "one");
    item(&queue, "b", Delivery::Queue, "two");
    drop(queue);

    // The daemon stopped after the transcript saved `a` and before the queue
    // forgot it.
    let log: HashSet<&str> = [stored.message_id.as_str()].into();
    let again = SessionQueue::load(path.clone(), &log);
    assert_eq!(ids(&again), ["b"]);
    // The file says so too.
    let once_more = SessionQueue::load(path, &HashSet::new());
    assert_eq!(ids(&once_more), ["b"]);
}

#[test]
fn damaged_foreign_and_invalid_utf8_queues_remain_faulted_in_place() {
    for bytes in [b"{ not json".as_slice(), b"\xff", br#"{"v":99,"items":[]}"#] {
        let dir = rb_testing::TestDir::new();
        let path = dir.join("queue.json");
        std::fs::write(&path, bytes).unwrap();
        // Even an unusable preservation destination must not cause data loss.
        std::fs::create_dir(dir.join("queue.json.damaged")).unwrap();
        let queue = SessionQueue::load(path.clone(), &HashSet::new());
        assert!(
            queue
                .admit("x", Delivery::Queue, text("fresh"), "tui".into(), None)
                .is_err()
        );
        assert!(queue.flush_durable().is_err());
        assert!(queue.claim_next(false).is_none());
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }
}

#[test]
fn unreadable_queue_is_not_overwritten() {
    let dir = rb_testing::TestDir::new();
    let path = dir.join("queue.json");
    std::fs::create_dir(&path).unwrap();
    let queue = SessionQueue::load(path.clone(), &HashSet::new());
    assert!(
        queue
            .admit("x", Delivery::Queue, text("fresh"), "tui".into(), None)
            .is_err()
    );
    assert!(queue.flush_durable().is_err());
    assert!(path.is_dir());
}

#[test]
fn nothing_is_written_before_the_session_directory_exists() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("not-yet").join("queue.json");
    let queue = SessionQueue::new(Some(path.clone()));
    assert!(
        queue
            .admit("a", Delivery::Queue, text("one"), "tui".into(), None)
            .is_err()
    );
    assert!(!path.exists());
    assert!(!path.parent().unwrap().exists());
    assert!(ids(&queue).is_empty());
    assert_eq!(queue.seen("a"), None);
}

#[test]
fn the_text_of_a_message_leaves_the_file_mentions_out() {
    let queue = SessionQueue::new(None);
    let mut content = vec![ContentBlock::FileMention {
        path: "a.rs".into(),
        content: "fn main() {}".into(),
        line_count: 1,
        truncated: false,
        original_bytes: 12,
    }];
    content.extend(text("look at @a.rs"));
    let Admitted::Fresh(_) = queue
        .admit("a", Delivery::Steer, content, "tui".into(), None)
        .unwrap()
    else {
        unreachable!()
    };
    assert_eq!(queue.list()[0].text, "look at @a.rs");
}

#[test]
fn admission_stores_the_id_and_the_message_in_one_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue.json");
    let queue = SessionQueue::new(Some(path.clone()));
    let Admitted::Fresh(item) = admit(&queue, "a", Delivery::Queue, "one") else {
        unreachable!()
    };
    // What is on disk holds the id and the message together: there is no
    // saved state, at any point of the admission, that remembers the id
    // without the message behind it.
    let file: File = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(
        file.state
            .seen
            .iter()
            .any(|seen| seen.id == "a" && seen.seq == item.seq)
    );
    let ids: Vec<&str> = file
        .state
        .items
        .iter()
        .map(|stored| stored.client_msg_id.as_str())
        .collect();
    assert_eq!(ids, ["a"]);
}

#[test]
fn a_write_that_fails_admits_nothing_and_poisons_no_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue.json");
    // A directory where the queue file belongs makes every save fail
    // before it can replace the file.
    std::fs::create_dir(&path).unwrap();
    let queue = SessionQueue::new(Some(path.clone()));
    let Err(_e) = queue.admit(
        "a",
        Delivery::Queue,
        text("one"),
        "tui".to_string(),
        Some("one".into()),
    ) else {
        panic!("the admission must say it could not be stored");
    };
    assert_eq!(queue.seen("a"), None, "the failed write left no id behind");
    assert!(queue.list().is_empty());

    // The write works again: the same id is admitted as a fresh one, at
    // the first place, and it is the retry the client owes it.
    std::fs::remove_dir(&path).unwrap();
    assert_eq!(item(&queue, "a", Delivery::Queue, "one").seq, 1);
    assert_eq!(ids(&queue), ["a"]);
    assert_eq!(
        admit(&queue, "a", Delivery::Queue, "one"),
        Admitted::Repeat { seq: 1 }
    );
    assert_eq!(ids(&queue), ["a"], "the repeat stored nothing new");
}

/// The crash window the old reserve-then-push admission left open: the id
/// was saved on its own, a daemon that stopped before the message was
/// stored answered every retry as a duplicate of a message nobody held.
#[test]
fn a_restart_after_admission_neither_loses_the_message_nor_duplicates_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue.json");
    {
        let queue = SessionQueue::new(Some(path.clone()));
        let Admitted::Fresh(sent) = admit(&queue, "a", Delivery::Queue, "one") else {
            unreachable!()
        };
        drop(queue);
        // The daemon stopped right after the acknowledgement; the turn
        // never stored the message.
        let again = SessionQueue::load(path.clone(), &HashSet::new());
        assert_eq!(ids(&again), ["a"], "the message still waits");
        assert_eq!(again.list()[0].text, sent.text());
    }

    // The client cannot know whether the lost link delivered it, and
    // resends under the same id: that is a repeat, never a second message.
    let again = SessionQueue::load(path.clone(), &HashSet::new());
    assert_eq!(
        admit(&again, "a", Delivery::Queue, "one"),
        Admitted::Repeat { seq: 1 }
    );
    assert_eq!(ids(&again), ["a"]);
}

#[test]
fn a_session_cannot_wait_more_messages_than_the_limit() {
    let queue = SessionQueue::new(None);
    for n in 0..MAX_WAITING {
        item(&queue, &format!("m{n}"), Delivery::Queue, "body");
    }
    let Err(e) = queue.admit(
        "over",
        Delivery::Queue,
        text("body"),
        "tui".to_string(),
        Some("body".into()),
    ) else {
        panic!("the limit is enforced where the queue changes");
    };
    assert!(e.to_string().contains("wait for this session"), "{e}");
    assert_eq!(queue.seen("over"), None);
    assert_eq!(queue.len(), MAX_WAITING);
}

#[test]
fn definite_failures_restore_the_entire_full_history() {
    for stage in [WriteStage::Prewrite, WriteStage::Rename] {
        let dir = rb_testing::TestDir::new();
        let path = dir.join("queue.json");
        let queue = SessionQueue::new(Some(path.clone()));
        {
            let mut state = queue.lock();
            state.next_seq = SEEN_KEPT as u64 + 1;
            state.auth_revision = 77;
            state.seen = (0..SEEN_KEPT)
                .map(|n| Seen {
                    id: format!("m{n}"),
                    seq: n as u64 + 1,
                })
                .collect();
        }
        queue.flush_durable().unwrap();
        let before = serde_json::to_vec(&*queue.lock()).unwrap();
        WRITE_FAILURE.set(Some(stage));
        let result = queue.admit("new", Delivery::Queue, text("new"), "tui".into(), None);
        WRITE_FAILURE.set(None);
        assert!(result.is_err());
        assert_eq!(serde_json::to_vec(&*queue.lock()).unwrap(), before);
        let again = SessionQueue::load(path, &HashSet::new());
        assert_eq!(again.seen("m0"), Some(1));
        assert!(again.claim_next(false).is_none());
        assert_eq!(
            item(&again, "new", Delivery::Queue, "retry").seq,
            SEEN_KEPT as u64 + 1
        );
    }
}

#[test]
fn settlement_during_uncertain_admission_is_not_replayed_after_recovery() {
    let dir = rb_testing::TestDir::new();
    let path = dir.join("queue.json");
    let queue = SessionQueue::new(Some(path.clone()));
    let first = item(&queue, "a", Delivery::Queue, "first");
    assert_eq!(
        queue.claim_next(false).unwrap().message_id,
        first.message_id
    );
    WRITE_FAILURE.set(Some(WriteStage::DirectorySync));
    assert!(matches!(
        admit(&queue, "b", Delivery::Queue, "second"),
        Admitted::Uncertain { .. }
    ));
    let settled = queue.settle(std::slice::from_ref(&first.message_id));
    assert_eq!(settled.len(), 1);
    queue.release_claims();
    assert!(queue.claim_next(false).is_none());
    WRITE_FAILURE.set(None);
    let second = item(&queue, "b", Delivery::Queue, "ignored retry payload");
    assert_eq!(second.text(), "second");
    assert_eq!(
        queue.claim_next(false).unwrap().message_id,
        second.message_id
    );
    assert_eq!(queue.list().len(), 1);
    let restored = SessionQueue::load(path, &HashSet::new());
    assert_eq!(
        restored.claim_next(false).unwrap().message_id,
        second.message_id
    );
    assert!(restored.claim_next(false).is_none());
}

#[test]
fn post_replace_failure_blocks_execution_and_retry_confirms_original_payload() {
    let dir = rb_testing::TestDir::new();
    let path = dir.join("queue.json");
    let queue = SessionQueue::new(Some(path.clone()));
    WRITE_FAILURE.set(Some(WriteStage::DirectorySync));
    assert!(matches!(
        admit(&queue, "a", Delivery::Steer, "original"),
        Admitted::Uncertain { .. }
    ));
    assert!(matches!(
        queue.retry("a").unwrap(),
        Some(Admitted::Uncertain { .. })
    ));
    assert!(queue.claim_next(false).is_none());
    assert!(queue.claim_steers().is_empty());
    assert!(!queue.has_startable(false));
    assert!(!queue.has_steers());
    // While the admission is unresolved, the message can be neither taken
    // out nor edited: the queue refuses every other change.
    assert!(queue.remove("a").is_err());
    assert!(queue.edit("a", text("changed"), "changed".into()).is_err());
    assert!(
        queue
            .admit("b", Delivery::Queue, text("later"), "tui".into(), None)
            .is_err()
    );
    assert!(queue.flush_durable().is_err());
    let faulted = SessionQueue::load(path.clone(), &HashSet::new());
    assert!(faulted.claim_next(false).is_none());
    WRITE_FAILURE.set(None);
    let retried = item(&queue, "a", Delivery::Queue, "replacement");
    assert_eq!(retried.text(), "original");
    assert_eq!(retried.delivery, Delivery::Steer);
    assert_eq!(retried.seq, 1);
    assert_eq!(queue.claim_steers().len(), 1);
    assert!(queue.claim_steers().is_empty());
    let again = SessionQueue::load(path.clone(), &HashSet::new());
    assert_eq!(
        admit(&again, "a", Delivery::Queue, "duplicate"),
        Admitted::Repeat { seq: 1 }
    );
    assert_eq!(
        again.claim_next(false).unwrap().message_id,
        retried.message_id
    );
    let stored = [retried.message_id.as_str()].into();
    let delivered = SessionQueue::load(path, &stored);
    assert!(delivered.claim_next(false).is_none());
}

/// The write failed before it could replace the file: neither the edit nor
/// the removal is acknowledged, and the whole state — the auth revision
/// included — is what it was, in memory and on disk.
#[test]
fn definite_edit_and_removal_failures_roll_the_whole_state_back() {
    for stage in [WriteStage::Prewrite, WriteStage::Rename] {
        let dir = rb_testing::TestDir::new();
        let path = dir.join("queue.json");
        let queue = SessionQueue::new(Some(path.clone()));
        item(&queue, "a", Delivery::Queue, "one");
        item(&queue, "b", Delivery::Queue, "two");
        let revision = queue.auth_revision();
        let before = serde_json::to_vec(&*queue.lock()).unwrap();
        WRITE_FAILURE.set(Some(stage));
        let edit = queue.edit("a", text("one, changed"), "one, changed".into());
        let removal = queue.remove("b");
        WRITE_FAILURE.set(None);
        assert!(edit.is_err(), "the edit must not be acknowledged");
        assert!(removal.is_err(), "the removal must not be acknowledged");
        assert_eq!(serde_json::to_vec(&*queue.lock()).unwrap(), before);
        assert_eq!(
            queue.auth_revision(),
            revision,
            "the auth revision rolls back with the edit"
        );
        assert_eq!(ids(&queue), ["a", "b"]);
        assert_eq!(queue.list()[0].text, "one");
        // What the disk holds sees the same untouched queue, and the
        // messages are still waiting after a restart.
        let again = SessionQueue::load(path, &HashSet::new());
        assert_eq!(ids(&again), ["a", "b"]);
        assert_eq!(again.list()[0].text, "one");
        // Both work once the write does.
        assert!(matches!(
            queue.edit("a", text("one, changed"), "one, changed".into()),
            Ok(Edited::Done)
        ));
        assert!(matches!(queue.remove("b"), Ok(Removed::Out(_))));
        assert_eq!(ids(&queue), ["a"]);
    }
}

/// The rename replaced the file but the directory was never synced: the
/// edit stands in memory, nothing is delivered, and only a retry of the
/// same edit confirms it.
#[test]
fn an_unconfirmed_edit_stands_and_blocks_claims_until_a_retry_confirms_it() {
    let dir = rb_testing::TestDir::new();
    let path = dir.join("queue.json");
    let queue = SessionQueue::new(Some(path.clone()));
    item(&queue, "a", Delivery::Steer, "one");
    item(&queue, "b", Delivery::Queue, "two");
    let revision = queue.auth_revision();
    WRITE_FAILURE.set(Some(WriteStage::DirectorySync));
    assert!(matches!(
        queue.edit("a", text("one, changed"), "one, changed".into()),
        Ok(Edited::Uncertain { .. })
    ));
    // The edit stands in memory, with its revision, and nothing is claimed
    // while the file that holds it is unresolved.
    assert_eq!(queue.list()[0].text, "one, changed");
    assert_eq!(queue.auth_revision(), revision + 1);
    assert!(queue.claim_next(false).is_none());
    assert!(queue.claim_steers().is_empty());
    assert!(!queue.has_startable(false));
    assert!(!queue.has_steers());
    assert!(
        queue
            .admit("c", Delivery::Queue, text("later"), "tui".into(), None)
            .is_err(),
        "another input cannot be stored either"
    );
    assert!(queue.remove("b").is_err());
    // A restart before the confirmation finds a queue it cannot prove
    // durable, and delivers nothing from it.
    let faulted = SessionQueue::load(path.clone(), &HashSet::new());
    assert!(faulted.claim_next(false).is_none());
    // The retry says the edit is still unconfirmed...
    assert!(matches!(
        queue.edit("a", text("one, changed"), "one, changed".into()),
        Ok(Edited::Uncertain { .. })
    ));
    WRITE_FAILURE.set(None);
    assert!(matches!(
        queue.retry("a").unwrap(),
        Some(Admitted::Uncertain { .. })
    ));
    assert!(queue.claim_steers().is_empty());
    // ...and once the write is confirmed by an edit retry, delivery resumes.
    assert!(matches!(
        queue.edit("a", text("one, changed"), "one, changed".into()),
        Ok(Edited::Done)
    ));
    assert_eq!(queue.claim_steers().len(), 1);
    let again = SessionQueue::load(path, &HashSet::new());
    assert_eq!(again.list()[0].text, "one, changed");
}

/// The removal replaced the file but the directory was never synced: the
/// message stays out, nothing is delivered, a resend of its id never
/// brings it back, and only a retry of the removal confirms it.
#[test]
fn an_unconfirmed_removal_stays_out_and_a_resend_never_revives_it() {
    let dir = rb_testing::TestDir::new();
    let path = dir.join("queue.json");
    let queue = SessionQueue::new(Some(path.clone()));
    let gone = item(&queue, "a", Delivery::Queue, "one");
    item(&queue, "b", Delivery::Queue, "two");
    WRITE_FAILURE.set(Some(WriteStage::DirectorySync));
    assert!(matches!(queue.remove("a"), Ok(Removed::Uncertain { .. })));
    // The message is out and nothing is claimed while the removal is
    // unresolved.
    assert_eq!(ids(&queue), ["b"]);
    assert!(queue.claim_next(false).is_none());
    assert!(!queue.has_startable(false));
    // A resend of the id is told the removal is unresolved — never handed
    // the message back as fresh input — and another id cannot be stored.
    assert!(matches!(
        queue.retry("a").unwrap(),
        Some(Admitted::Uncertain { .. })
    ));
    assert!(
        queue
            .admit("c", Delivery::Queue, text("later"), "tui".into(), None)
            .is_err()
    );
    // The retry of the removal says it is still unconfirmed...
    assert!(matches!(queue.remove("a"), Ok(Removed::Uncertain { .. })));
    WRITE_FAILURE.set(None);
    assert!(matches!(
        queue.retry("a").unwrap(),
        Some(Admitted::Uncertain { .. })
    ));
    assert!(queue.claim_next(false).is_none());
    // A submission retry cannot consume the retained removal receipt.
    assert_eq!(queue.remove("a").unwrap(), Removed::Out(gone.clone()));
    assert_eq!(ids(&queue), ["b"]);
    // The id is spent: a resend after the confirmation is a repeat.
    assert_eq!(
        queue.retry("a").unwrap(),
        Some(Admitted::Repeat { seq: gone.seq })
    );
    // Delivery resumes, and the disk holds the removal.
    assert_eq!(queue.claim_next(false).unwrap().client_msg_id, "b");
    let again = SessionQueue::load(path, &HashSet::new());
    assert_eq!(ids(&again), ["b"]);
    assert_eq!(again.claim_next(false).unwrap().client_msg_id, "b");
}

#[test]
fn a_removal_receipt_survives_a_restart_with_the_original_text_and_images() {
    for stage in [None, Some(WriteStage::DirectorySync)] {
        let dir = rb_testing::TestDir::new();
        let path = dir.join("queue.json");
        let queue = SessionQueue::new(Some(path.clone()));
        let mut content = text("one [Image #1]");
        content.push(ContentBlock::Image(rb_schema::transcript::ImageRef {
            hash: "a".repeat(64),
            media_type: "image/png".to_string(),
            bytes: 12,
            width: 1,
            height: 1,
            name: Some("Image #1".to_string()),
            original: None,
        }));
        let Admitted::Fresh(original) = queue
            .admit(
                "a",
                Delivery::Queue,
                content,
                "tui".into(),
                Some("one [Image #1]".into()),
            )
            .unwrap()
        else {
            panic!("fresh input expected");
        };
        WRITE_FAILURE.set(stage);
        let result = queue.remove("a").unwrap();
        WRITE_FAILURE.set(None);
        assert!(matches!(
            result,
            Removed::Out(_) | Removed::Uncertain { .. }
        ));
        drop(queue);

        let restored = SessionQueue::load(path, &HashSet::new());
        assert!(restored.claim_next(false).is_none());
        assert!(matches!(
            restored.retry("a").unwrap(),
            Some(Admitted::Repeat { .. })
        ));
        assert_eq!(
            restored.remove("a").unwrap(),
            Removed::Out(original.clone())
        );
        assert_eq!(restored.remove("a").unwrap(), Removed::Out(original));
    }
}

#[test]
fn removal_receipts_are_bounded_and_a_failed_removal_restores_evicted_receipts() {
    let dir = rb_testing::TestDir::new();
    let queue = SessionQueue::new(Some(dir.join("queue.json")));
    for n in 0..REMOVED_KEPT {
        let id = format!("q{n}");
        item(&queue, &id, Delivery::Queue, &id);
        assert!(matches!(queue.remove(&id).unwrap(), Removed::Out(_)));
    }
    item(&queue, "last", Delivery::Queue, "last");
    WRITE_FAILURE.set(Some(WriteStage::Prewrite));
    let result = queue.remove("last");
    WRITE_FAILURE.set(None);
    assert!(result.is_err());
    assert!(matches!(queue.remove("q0").unwrap(), Removed::Out(_)));
    assert_eq!(queue.lock().removed.len(), REMOVED_KEPT);
    assert!(matches!(queue.remove("last").unwrap(), Removed::Out(_)));
    assert_eq!(queue.remove("q0").unwrap(), Removed::Missing);
    assert_eq!(queue.lock().removed.len(), REMOVED_KEPT);
}

#[test]
fn a_new_admission_after_history_eviction_drops_an_old_same_id_removal_receipt() {
    let queue = SessionQueue::new(None);
    item(&queue, "a", Delivery::Queue, "original");
    queue.remove("a").unwrap();
    for n in 0..SEEN_KEPT {
        let other = item(&queue, &format!("q{n}"), Delivery::Queue, "other");
        queue.settle(&[other.message_id]);
    }
    let fresh = item(&queue, "a", Delivery::Queue, "new");
    assert!(queue.lock().removed.is_empty());
    assert_eq!(queue.remove("a").unwrap(), Removed::Out(fresh));
}

/// The queue writes (files replaced, directory syncs) on this thread since `since`.
fn writes_since(since: (u32, u32)) -> (u32, u32) {
    (WRITES.get() - since.0, DIRECTORY_SYNCS.get() - since.1)
}

fn write_counts() -> (u32, u32) {
    (WRITES.get(), DIRECTORY_SYNCS.get())
}

#[test]
fn a_held_admission_is_listed_and_stored_but_no_turn_takes_it_until_released() {
    let dir = rb_testing::TestDir::new();
    let path = dir.join("queue.json");
    let queue = SessionQueue::new(Some(path.clone()));
    for (id, delivery) in [("s", Delivery::Steer), ("i", Delivery::Interrupt)] {
        let Admitted::Fresh(held) = queue
            .admit_held(id, delivery, text(id), "tui".into(), None)
            .unwrap()
        else {
            panic!("{id} is new");
        };
        assert_eq!(ids(&queue).last().map(String::as_str), Some(id));
        assert!(!queue.has_steers());
        assert!(queue.claim_steers().is_empty());
        assert!(!queue.has_startable(false));
        assert!(queue.claim_next(false).is_none());
        assert_eq!(queue.prioritize_oldest(None), Some(false));
        // Stored before it was released: a restart has it, unheld.
        let restarted = SessionQueue::load(path.clone(), &HashSet::new());
        assert_eq!(
            restarted.claim_next(false).unwrap().message_id,
            held.message_id
        );
        queue.release(&held.message_id);
        if delivery == Delivery::Steer {
            assert_eq!(queue.claim_steers()[0].message_id, held.message_id);
        } else {
            assert_eq!(queue.claim_next(false).unwrap().message_id, held.message_id);
        }
    }
}

fn held(queue: &SessionQueue, id: &str, delivery: Delivery) -> QueueItem {
    let Admitted::Fresh(item) = queue
        .admit_held(id, delivery, text(id), "tui".into(), None)
        .unwrap()
    else {
        panic!("{id} is new");
    };
    item
}

/// Two submits admitted in order and reached the turn lock in the other
/// order: the newer one starts nothing while the older one is held.
#[test]
fn an_older_held_admission_is_a_barrier_to_every_newer_message() {
    for delivery in [Delivery::Queue, Delivery::Interrupt, Delivery::Steer] {
        let queue = SessionQueue::new(None);
        let older = held(&queue, "older", delivery);
        let newer = held(&queue, "newer", delivery);
        queue.release(&newer.message_id);
        assert!(queue.claim_next(false).is_none());
        assert!(!queue.has_startable(false));
        assert!(!queue.has_steers());
        assert!(queue.claim_steers().is_empty());
        assert_eq!(queue.prioritize_oldest(None), Some(false));
        assert_eq!(ids(&queue), ["older", "newer"]);
        queue.release(&older.message_id);
        if delivery == Delivery::Steer {
            let taken: Vec<_> = queue
                .claim_steers()
                .into_iter()
                .map(|s| s.message_id)
                .collect();
            assert_eq!(taken, [older.message_id, newer.message_id]);
        } else {
            assert_eq!(
                queue.claim_next(false).unwrap().message_id,
                older.message_id
            );
            assert_eq!(
                queue.claim_next(false).unwrap().message_id,
                newer.message_id
            );
        }
    }
    // A message admitted before the held one still goes first.
    let queue = SessionQueue::new(None);
    let first = item(&queue, "first", Delivery::Queue, "first");
    let later = held(&queue, "later", Delivery::Interrupt);
    assert_eq!(
        queue.claim_next(false).unwrap().message_id,
        first.message_id
    );
    assert!(queue.claim_next(false).is_none());
    queue.release(&later.message_id);
    assert_eq!(
        queue.claim_next(false).unwrap().message_id,
        later.message_id
    );
}

/// The older submit was cancelled before it reached the turn lock: its
/// guard lets the message go and drains, so neither it nor the newer one
/// behind it is left waiting, and they run in admission order.
#[tokio::test]
async fn a_cancelled_held_admission_unblocks_the_queue_behind_it_in_order() {
    let (provider, _requests) = crate::testing::FnProvider::new(|_, _| crate::testing::text("ok"));
    let s = crate::testing::test_session(crate::testing::fake_config(), provider, "dangerous", "")
        .await;
    let queue = s.app.session_queue(&s.id).await;
    let older = held(&queue, "older", Delivery::Queue);
    let newer = held(&queue, "newer", Delivery::Queue);
    // The newer submit held the turn lock first and started nothing.
    queue.release(&newer.message_id);
    assert!(queue.claim_next(false).is_none());
    let mut ends = TurnEnds::on(&s).await;
    drop(super::super::submit::Held {
        engine: &s.app,
        session_id: &s.id,
        queue: &queue,
        message_id: Some(older.message_id.clone()),
    });
    ends.wait(2).await;
    let session = s.app.get_session(&s.id).await.expect("session");
    let record = session.lock().await;
    let users: Vec<_> = record
        .messages
        .iter()
        .filter(|m| m.id == older.message_id || m.id == newer.message_id)
        .map(|m| m.id.clone())
        .collect();
    assert_eq!(users, [older.message_id, newer.message_id]);
}

#[test]
fn admissions_are_synced_and_settlements_are_written_without_a_directory_sync() {
    let dir = rb_testing::TestDir::new();
    let path = dir.join("queue.json");
    let queue = SessionQueue::new(Some(path.clone()));
    let start = write_counts();
    let first = item(&queue, "a", Delivery::Queue, "first");
    let second = item(&queue, "b", Delivery::Queue, "second");
    assert_eq!(
        writes_since(start),
        (2, 2),
        "one synced write per admission"
    );

    let start = write_counts();
    assert_eq!(
        queue.settle(std::slice::from_ref(&first.message_id)).len(),
        1
    );
    assert_eq!(
        writes_since(start),
        (1, 0),
        "a settlement is replaced, not synced"
    );
    let start = write_counts();
    assert!(
        queue
            .settle(std::slice::from_ref(&first.message_id))
            .is_empty()
    );
    assert_eq!(
        writes_since(start),
        (0, 0),
        "nothing settled, nothing written"
    );

    let start = write_counts();
    assert_eq!(queue.prioritize_oldest(None), Some(true));
    assert_eq!(queue.prioritize_oldest(None), Some(true));
    assert_eq!(
        writes_since(start),
        (1, 0),
        "a second selection changes nothing"
    );

    // The settled message is gone from the file, the other waits, selected.
    let again = SessionQueue::load(path, &HashSet::new());
    assert_eq!(ids(&again), ["b"]);
    let next = again.claim_next(false).unwrap();
    assert_eq!(next.message_id, second.message_id);
    assert!(next.urgent);
}

/// A session whose turn slot a fake turn holds, so messages submitted to it
/// wait in the queue and nothing takes them until the test frees the slot.
async fn held_queue_session() -> crate::testing::TestSession {
    let (provider, _requests) = crate::testing::FnProvider::new(|_, _| crate::testing::text("ok"));
    let s = crate::testing::test_session(crate::testing::fake_config(), provider, "dangerous", "")
        .await;
    s.app
        .active_turns
        .lock()
        .await
        .insert(s.id.clone(), CancellationToken::new());
    s
}

async fn hold(s: &crate::testing::TestSession, id: &str, body: &str) {
    s.app
        .submit_input(
            &s.id,
            "tui",
            Submission {
                content: body.to_string(),
                mentions: Vec::new(),
                images: Vec::new(),
                delivery: Delivery::Queue,
                client_msg_id: id.to_string(),
            },
        )
        .await
        .unwrap();
}

/// The session's `TurnReady` events. The runner frees the slot before it
/// sends one, so a poll of the slot can say idle while the last turn's
/// events are still on their way; waiting for the count a test expects does
/// not depend on timing. Attach before the action that starts the turns.
struct TurnEnds(tokio::sync::mpsc::UnboundedReceiver<Arc<rb_ipc::ServerMessage>>);

impl TurnEnds {
    async fn on(s: &crate::testing::TestSession) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        s.app.get_bus(&s.id).await.expect("bus").attach(tx);
        Self(rx)
    }

    async fn wait(&mut self, turns: usize) {
        let mut ready = 0;
        while ready < turns {
            let message = tokio::time::timeout(std::time::Duration::from_secs(30), self.0.recv())
                .await
                .unwrap_or_else(|_| panic!("only {ready} of {turns} turns ended"))
                .expect("the bus closed");
            ready += message
                .to_server_events()
                .iter()
                .filter(|e| matches!(e, ServerEvent::TurnReady { .. }))
                .count();
        }
    }
}

fn waiting_texts(s: &crate::testing::TestSession) -> Vec<String> {
    s.app
        .queued_inputs(&s.id)
        .into_iter()
        .map(|item| item.text)
        .collect()
}

/// The engine answers an edit or a removal the disk refused with an error,
/// never with a success event, and the messages wait as they were.
#[tokio::test]
async fn the_engine_does_not_acknowledge_an_edit_or_removal_the_disk_refused() {
    for stage in [WriteStage::Prewrite, WriteStage::Rename] {
        let s = held_queue_session().await;
        hold(&s, "q1", "one").await;
        hold(&s, "q2", "two").await;
        WRITE_FAILURE.set(Some(stage));
        let edit = s
            .app
            .edit_queued(&s.id, "q1", "changed".to_string(), Vec::new(), Vec::new())
            .await;
        let removal = s.app.remove_queued(&s.id, "q2").await;
        WRITE_FAILURE.set(None);
        let Err(e) = edit else {
            panic!("an edit the disk refused is not a success");
        };
        assert!(e.to_string().contains("could not edit"), "{e}");
        let Err(e) = removal else {
            panic!("a removal the disk refused is not a success");
        };
        assert!(e.to_string().contains("could not remove"), "{e}");
        assert_eq!(waiting_texts(&s), ["one", "two"], "nothing changed");
    }
}

/// The rename replaced the file but the directory was never synced: the
/// engine calls the edit an error, keeps it, and delivers nothing until the
/// same edit is sent again and confirms it.
#[tokio::test]
async fn the_engine_calls_an_unconfirmed_edit_an_error_and_delivers_nothing() {
    let s = held_queue_session().await;
    hold(&s, "q1", "one").await;
    WRITE_FAILURE.set(Some(WriteStage::DirectorySync));
    let edit = s
        .app
        .edit_queued(&s.id, "q1", "changed".to_string(), Vec::new(), Vec::new())
        .await;
    WRITE_FAILURE.set(None);
    let Err(e) = edit else {
        panic!("an unconfirmed edit is not a success");
    };
    assert!(e.to_string().contains("not confirmed"), "{e}");
    // The edit stands in memory, and nothing is delivered until it is
    // confirmed by sending it again.
    assert_eq!(waiting_texts(&s), ["changed"]);
    s.app.active_turns.lock().await.remove(&s.id);
    assert!(
        !s.app.run_queue(&s.id).await.unwrap(),
        "nothing starts while the edit is unconfirmed"
    );
    s.app
        .edit_queued(&s.id, "q1", "changed".to_string(), Vec::new(), Vec::new())
        .await
        .unwrap();
    let mut ends = TurnEnds::on(&s).await;
    assert!(
        s.app.run_queue(&s.id).await.unwrap(),
        "delivery resumes once the edit is confirmed"
    );
    ends.wait(1).await;
}

/// The removal replaced the file but the directory was never synced: the
/// engine calls the removal an error, the message stays out, no other
/// change is taken, and asking again confirms the removal.
#[tokio::test]
async fn the_engine_calls_an_unconfirmed_removal_an_error_and_delivers_nothing() {
    let s = held_queue_session().await;
    hold(&s, "q1", "one").await;
    hold(&s, "q2", "two").await;
    WRITE_FAILURE.set(Some(WriteStage::DirectorySync));
    let removal = s.app.remove_queued(&s.id, "q1").await;
    let edit = s
        .app
        .edit_queued(
            &s.id,
            "q2",
            "two, edited".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .await;
    WRITE_FAILURE.set(None);
    let Err(e) = removal else {
        panic!("an unconfirmed removal is not a success");
    };
    assert!(e.to_string().contains("not confirmed"), "{e}");
    let Err(e) = edit else {
        panic!("no other change is taken while the removal is unconfirmed");
    };
    assert!(e.to_string().contains("retry the unresolved input"), "{e}");
    // The message is out, and the queue delivers nothing until the removal
    // is confirmed.
    assert_eq!(waiting_texts(&s), ["two"]);
    s.app.active_turns.lock().await.remove(&s.id);
    assert!(
        !s.app.run_queue(&s.id).await.unwrap(),
        "nothing starts while the removal is unconfirmed"
    );
    // An admission retry must not consume the removal's recovery state.
    let retried = s
        .app
        .submit_input(
            &s.id,
            "tui",
            Submission {
                content: "one".to_string(),
                mentions: Vec::new(),
                images: Vec::new(),
                delivery: Delivery::Queue,
                client_msg_id: "q1".to_string(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        retried,
        ServerEvent::InputAdmissionUncertain { .. }
    ));
    // Asking again confirms the removal and answers with the message.
    let removed = s.app.remove_queued(&s.id, "q1").await.unwrap();
    let ServerEvent::InputRemoved { item, .. } = removed else {
        unreachable!();
    };
    assert_eq!(item.text, "one");
    let mut ends = TurnEnds::on(&s).await;
    assert!(
        s.app.run_queue(&s.id).await.unwrap(),
        "delivery resumes with what is left"
    );
    ends.wait(1).await;
}
