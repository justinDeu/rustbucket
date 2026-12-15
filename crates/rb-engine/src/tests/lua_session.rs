//! `rb.session` and `rb.inject` on a live session: what a plugin keeps follows
//! the conversation through rewind, fork and resume, children keep their own,
//! and the notes a plugin queues reach the model.

use super::*;
use crate::testing::{FnProvider, TestSession, test_session, text, tool_calls};
use rb_schema::session::{SessionTitle, TitleSource};
use serde_json::json;
use sha2::{Digest as _, Sha256};

type Requests = Arc<std::sync::Mutex<Vec<rb_providers::ProviderRequest>>>;

/// A session whose user file is `lua`. The runtime's `reminders` keeps
/// state of its own in every session, and these tests count the entries of
/// the user's file, so it is off.
async fn session_with(lua: &str) -> (TestSession, Requests) {
    let (provider, requests) = FnProvider::new(|n, _| text(&format!("reply {n}")));
    (
        crate::testing::test_session_with_init(
            fake_config(),
            crate::testing::build_engine,
            provider,
            "regular",
            "rb.opt.reminders.enabled = false",
            lua,
        )
        .await,
        requests,
    )
}

/// Wait for the handlers of passive events (`turn.start`) that were queued.
async fn settled(s: &TestSession) {
    s.app
        .get_runtime(&s.id)
        .await
        .expect("runtime")
        .hooks
        .settle()
        .await;
}

fn state(s: &TestSession, key: &str) -> Option<serde_json::Value> {
    s.app
        .store
        .with_entries(&s.id, |live| live.state("user", key).cloned())
        .ok()
        .flatten()
}

async fn turn_ids(s: &TestSession) -> (u64, Vec<rb_ipc::TurnInfo>) {
    match s.app.list_turns(&s.id).await.unwrap().remove(0) {
        ServerEvent::TurnList {
            revision, turns, ..
        } => (revision, turns),
        other => panic!("expected TurnList, got {other:?}"),
    }
}

/// Counts the session's turns in plugin state and keeps a record of each.
const COUNTER: &str = r#"
rb.on("turn.start", function(ctx)
  local n = (rb.session.state.get("turns") or 0) + 1
  rb.session.state.set("turns", n)
  rb.session.append("turn", { n = n })
end)
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_plugin_kept_survives_a_resume() {
    let (s, _requests) = session_with(COUNTER).await;
    for n in 1..=3 {
        s.send(&format!("turn {n}"), CancellationToken::new()).await;
    }
    settled(&s).await;
    assert_eq!(state(&s, "turns"), Some(json!(3)));

    // Closing the session writes what the log lacks. A new process loads it.
    s.app.store.release(&s.id).await;
    let loaded = s.app.store.load(&s.id).await.unwrap();
    let turns: Vec<_> = loaded.entries.iter().filter(|e| e.kind == "turn").collect();
    assert_eq!(turns.len(), 3, "{:?}", loaded.entries);
    assert!(loaded.entries.iter().all(|e| e.plugin == "user"));
    assert_eq!(
        s.app
            .store
            .with_entries(&s.id, |live| live.state("user", "turns").cloned())
            .unwrap(),
        Some(json!(3))
    );
}

/// Entries are no part of what the model is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entries_are_never_sent_to_the_model() {
    let (s, requests) = session_with(COUNTER).await;
    s.send("one", CancellationToken::new()).await;
    settled(&s).await;
    s.send("two", CancellationToken::new()).await;
    let sent = requests.lock().unwrap();
    let text = format!("{:?}", sent.last().unwrap().messages);
    assert!(!text.contains("__state"), "{text}");
    assert!(!text.contains("at_message"), "{text}");
    assert!(!text.contains("\"turns\""), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entries_vanish_past_a_rewind_and_state_goes_back() {
    let (s, _requests) = session_with(COUNTER).await;
    for n in 1..=3 {
        s.send(&format!("turn {n}"), CancellationToken::new()).await;
        settled(&s).await;
    }
    assert_eq!(state(&s, "turns"), Some(json!(3)));
    assert_eq!(s.app.store.entries(&s.id).len(), 6);

    let (revision, listed) = turn_ids(&s).await;
    s.app
        .clone()
        .rewind_session(
            &s.id,
            &listed[2].message_id,
            revision,
            rb_ipc::SnapshotRestore::Conversation,
        )
        .await
        .unwrap();
    assert_eq!(state(&s, "turns"), Some(json!(2)), "turn 3's count is gone");
    let kept: Vec<_> = s
        .app
        .store
        .entries(&s.id)
        .into_iter()
        .filter(|e| e.kind == "turn")
        .map(|e| e.data["n"].as_u64().unwrap())
        .collect();
    assert_eq!(kept, [1, 2]);

    // The plugin goes on from the restored count, not from the lost one.
    s.send("turn 3 again", CancellationToken::new()).await;
    settled(&s).await;
    assert_eq!(state(&s, "turns"), Some(json!(3)));

    // On disk too: the cut and the new entries are what a resume sees.
    s.app.store.release(&s.id).await;
    let loaded = s.app.store.load(&s.id).await.unwrap();
    let turns: Vec<u64> = loaded
        .entries
        .iter()
        .filter(|e| e.kind == "turn")
        .map(|e| e.data["n"].as_u64().unwrap())
        .collect();
    assert_eq!(turns, [1, 2, 3]);
    let record_entries = loaded.entries.len();
    assert!(
        loaded
            .entries
            .iter()
            .all(|e| e.at_message <= loaded.messages.len()),
        "an entry past the end of the transcript"
    );
    assert_eq!(record_entries, 6);

    // Rewinding to before the first turn leaves nothing.
    let (revision, listed) = turn_ids(&s).await;
    s.app
        .clone()
        .rewind_session(
            &s.id,
            &listed[0].message_id,
            revision,
            rb_ipc::SnapshotRestore::Conversation,
        )
        .await
        .unwrap();
    assert_eq!(state(&s, "turns"), None);
    assert!(s.app.store.entries(&s.id).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_carries_the_entries_of_the_turns_it_copies() {
    let (s, _requests) = session_with(COUNTER).await;
    for n in 1..=3 {
        s.send(&format!("turn {n}"), CancellationToken::new()).await;
        settled(&s).await;
    }
    let (revision, listed) = turn_ids(&s).await;
    let events = s
        .app
        .fork_session(&s.id, Some(&listed[2].message_id), Some(revision))
        .await
        .unwrap();
    let ServerEvent::SessionForked { session_id, .. } = &events[0] else {
        panic!("{events:?}");
    };
    let copy = s.app.store.peek(session_id).await.unwrap();
    let turns: Vec<u64> = copy
        .entries
        .iter()
        .filter(|e| e.kind == "turn")
        .map(|e| e.data["n"].as_u64().unwrap())
        .collect();
    assert_eq!(turns, [1, 2]);
    // The source keeps its own.
    assert_eq!(s.app.store.entries(&s.id).len(), 6);
}

/// A hook fires on its own: it may not cut the conversation under the user.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hook_that_tries_to_rewind_is_refused_and_nothing_is_cut() {
    let (s, _requests) = session_with(
        r#"
rb.on("turn.start", function(ctx)
  local ok, err = pcall(rb.session.rewind, 0)
  rb.session.state.set("rewind", ok and "rewound" or tostring(err))
end)
"#,
    )
    .await;
    s.send("one", CancellationToken::new()).await;
    s.send("two", CancellationToken::new()).await;
    settled(&s).await;
    let said = state(&s, "rewind").unwrap();
    assert!(
        said.as_str()
            .unwrap()
            .contains("only a command or a request the user started"),
        "{said}"
    );
    assert_eq!(s.handle.lock().await.messages.len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rewinding_to_a_message_count_cuts_before_the_next_user_turn() {
    let (s, _requests) = session_with(COUNTER).await;
    for n in 1..=3 {
        s.send(&format!("turn {n}"), CancellationToken::new()).await;
        settled(&s).await;
    }
    // Messages: user, assistant, user, assistant, user, assistant. Keeping
    // four removes the last turn.
    s.app.clone().rewind_to_count(&s.id, 4).await.unwrap();
    assert_eq!(s.handle.lock().await.messages.len(), 4);
    assert_eq!(state(&s, "turns"), Some(json!(2)));

    let past = s.app.clone().rewind_to_count(&s.id, 4).await.unwrap_err();
    assert!(past.to_string().contains("nothing follows"), "{past}");
    let mid = s.app.clone().rewind_to_count(&s.id, 1).await.unwrap_err();
    let mid = mid.to_string();
    assert!(
        mid.contains("message 2 does not start a user turn"),
        "{mid}"
    );
    assert!(mid.contains("boundary before it is 0"), "{mid}");
    assert_eq!(
        s.handle.lock().await.messages.len(),
        4,
        "refusals cut nothing"
    );
    s.app.clone().rewind_to_count(&s.id, 0).await.unwrap();
    assert!(s.handle.lock().await.messages.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_files_shows_what_the_read_tool_cached() {
    let (provider, _requests) = FnProvider::new(|n, _| match n {
        0 => tool_calls(&[("c1", "read_file", json!({ "path": "notes.txt" }))]),
        _ => text("read it"),
    });
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        r#"
rb.on("tool.result", function(ctx)
  if ctx.tool == "read_file" then
    rb.session.state.set("files", rb.session.read_files())
  end
end)
"#,
    )
    .await;
    let content = "alpha\nbeta\n";
    std::fs::write(s.work.join("notes.txt"), content).unwrap();
    s.send("read the notes", CancellationToken::new()).await;

    let files = state(&s, "files").expect("the hook saw the cache");
    let files = files.as_array().unwrap();
    assert_eq!(files.len(), 1, "{files:?}");
    let file = &files[0];
    let canonical = s.work.join("notes.txt").canonicalize().unwrap();
    assert_eq!(file["path"], canonical.to_string_lossy().as_ref());
    assert_eq!(file["bytes"], content.len());
    let sha: String = Sha256::digest(content.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(file["sha256"], sha);
    assert!(file["read_at"].as_f64().unwrap() > 1.0e9);
    assert!(file["mtime"].as_f64().unwrap() > 1.0e9);
    let mtime_ns = file["mtime_ns"].as_i64().unwrap();
    assert!((mtime_ns as f64 / 1e9 - file["mtime"].as_f64().unwrap()).abs() < 1.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_names_the_session_until_the_user_does() {
    let (s, _requests) = session_with(
        r#"
rb.on("turn.complete", function(ctx)
  rb.session.set_title("Fixing the parser")
end)
"#,
    )
    .await;
    // The first turn writes the log the title goes to.
    s.send("one", CancellationToken::new()).await;
    s.send("two", CancellationToken::new()).await;
    let record = s.app.store.peek(&s.id).await.unwrap();
    assert_eq!(record.title, Some(SessionTitle::auto("Fixing the parser")));

    s.app.store.rename(&s.id, "the release").await.unwrap();
    s.send("three", CancellationToken::new()).await;
    let record = s.app.store.peek(&s.id).await.unwrap();
    let title = record.title.unwrap();
    assert_eq!(title.text, "the release");
    assert_eq!(title.source, TitleSource::User, "the user's name stands");
}

fn notes(request: &rb_providers::ProviderRequest) -> Vec<(String, String, String)> {
    request
        .messages
        .iter()
        .filter(|m| m.role == Role::Note)
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::Reminder {
                source, key, text, ..
            } => Some((source.clone(), key.clone(), text.clone())),
            _ => None,
        })
        .collect()
}

/// A note queued from a hook goes out with the next provider request, under
/// the producer's name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_note_reaches_the_next_request() {
    let (provider, requests) = FnProvider::new(|n, _| match n {
        0 => tool_calls(&[("c1", "read_file", json!({ "path": "a.txt" }))]),
        _ => text("done"),
    });
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        r#"
rb.on("tool.result", function(ctx)
  rb.inject.queue({ key = "hint", text = "The lockfile changed too." })
end)
"#,
    )
    .await;
    std::fs::write(s.work.join("a.txt"), "x\n").unwrap();
    s.send("look", CancellationToken::new()).await;

    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert!(notes(&sent[0]).is_empty());
    assert_eq!(
        notes(&sent[1]),
        [(
            "user".to_string(),
            "user.hint".to_string(),
            "The lockfile changed too.".to_string()
        )]
    );
}

/// A child fires the same hooks in the same VM. Its callbacks write its own
/// session, and `root = true` reaches the session at the top of the tree.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_child_keeps_its_own_entries_and_the_root_collects_theirs() {
    let (s, _requests) = session_with(
        r#"
rb.on("turn.start", function(ctx)
  rb.session.state.set("seen", ctx.session_id)
  rb.session.append("who", ctx.session_id)
  rb.session.append("kid", ctx.session_id, { root = true })
end)
"#,
    )
    .await;
    register_test_agent(&s.app, &s.id, "kid").await;
    s.send("hello", CancellationToken::new()).await;
    let request = rb_agent::agents::SpawnRequest {
        write_refusals: Default::default(),
        parent_session_id: s.id.clone(),
        agent: "kid".into(),
        task: "say hi".into(),
        cwd: scratch_dir(),
        title: None,
        mode_override: Some("regular".into()),
        provider_override: None,
        model_override: None,
        effort: None,
        surface: rb_agent::agents::SpawnSurface::Inline,
        workspace_roots: Vec::new(),
        parent_tool_use_id: None,
        output_schema: None,
        isolation: None,
    };
    let result = s.app.clone().spawn_child(request).await.expect("child");
    assert!(!result.is_error, "{result:?}");
    settled(&s).await;

    // The child's id is in the entries the root kept.
    let root: Vec<_> = s
        .app
        .store
        .entries(&s.id)
        .into_iter()
        .filter(|e| e.kind == "kid")
        .map(|e| e.data.as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        root.len(),
        2,
        "the parent's own turn and the child's: {root:?}"
    );
    let child = root.iter().find(|id| **id != s.id).expect("the child's id");
    assert_eq!(
        state(&s, "seen"),
        Some(json!(s.id.clone())),
        "not the child's"
    );
    // The child's own record, as its log holds it: its own entries only.
    s.app.store.flush_entries(child).await.unwrap();
    let own = s.app.store.peek(child).await.unwrap().entries;
    let who: Vec<_> = own.iter().filter(|e| e.kind == "who").collect();
    assert_eq!(who.len(), 1, "{own:?}");
    assert_eq!(who[0].data, json!(child));
    let seen = own
        .iter()
        .find(|e| e.kind == "__state" && e.data["key"] == "seen")
        .expect("the child's own state");
    assert_eq!(seen.data["value"], json!(child));
    assert!(
        own.iter().all(|e| e.kind != "kid"),
        "the root's entries are not the child's: {own:?}"
    );
    let parent_who: Vec<_> = s
        .app
        .store
        .entries(&s.id)
        .into_iter()
        .filter(|e| e.kind == "who")
        .collect();
    assert_eq!(parent_who.len(), 1);
    assert_eq!(parent_who[0].data, json!(s.id.clone()));
}

/// A child's `session.end` handler runs after the child's turn, and the child
/// lets go of its session right after it queued. The handler's `root = true`
/// write must still find the parent, and the child must not be left with a
/// live state of the handler's making.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_end_handler_writes_to_the_root_before_the_child_lets_go() {
    let (s, _requests) = session_with(
        r#"
rb.on("session.end", function(ctx)
  if ctx.reason == "child_done" then
    -- Slow enough that it would run after the child was released.
    local t = os.clock()
    while os.clock() - t < 0.3 do end
    rb.session.append("child_done", { id = ctx.session_id }, { root = true })
    rb.session.append("child_own", ctx.session_id)
  end
end)
"#,
    )
    .await;
    register_test_agent(&s.app, &s.id, "kid").await;
    s.send("hello", CancellationToken::new()).await;
    let request = rb_agent::agents::SpawnRequest {
        write_refusals: Default::default(),
        parent_session_id: s.id.clone(),
        agent: "kid".into(),
        task: "say hi".into(),
        cwd: scratch_dir(),
        title: None,
        mode_override: Some("regular".into()),
        provider_override: None,
        model_override: None,
        effort: None,
        surface: rb_agent::agents::SpawnSurface::Inline,
        workspace_roots: Vec::new(),
        parent_tool_use_id: None,
        output_schema: None,
        isolation: None,
    };
    let result = s.app.clone().spawn_child(request).await.expect("child");
    assert!(!result.is_error, "{result:?}");

    let root = s.app.store.entries(&s.id);
    let done: Vec<_> = root.iter().filter(|e| e.kind == "child_done").collect();
    assert_eq!(done.len(), 1, "the parent kept the child's entry: {root:?}");
    let child = done[0].data["id"].as_str().unwrap().to_string();
    assert_ne!(child, s.id);
    assert!(
        root.iter().all(|e| e.kind != "child_own"),
        "the child's own entry is not the parent's: {root:?}"
    );
    // The child's own entry reached its log.
    let own = s.app.store.peek(&child).await.unwrap().entries;
    assert_eq!(own.iter().filter(|e| e.kind == "child_own").count(), 1);
    assert!(
        s.app.store.entries(&child).is_empty(),
        "no live state is left for the child"
    );
}

/// A rewind whose save fails puts back the list of entries and where the
/// next entry is anchored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_rewind_keeps_where_new_entries_are_anchored() {
    let (s, _requests) = session_with("").await;
    s.send("turn 1", CancellationToken::new()).await;
    s.send("turn 2", CancellationToken::new()).await;
    let (revision, listed) = turn_ids(&s).await;
    s.app
        .store
        .append_entry(&s.id, "user", "mark", json!("late"))
        .unwrap();
    let before = s.app.store.entries_snapshot(&s.id);
    assert_eq!(before.1, 4);

    let log = s.app.store.log_path(&s.id);
    std::fs::remove_file(&log).unwrap();
    std::fs::create_dir(&log).unwrap();
    let result = s
        .app
        .clone()
        .rewind_session(
            &s.id,
            &listed[1].message_id,
            revision,
            rb_ipc::SnapshotRestore::Conversation,
        )
        .await;
    assert!(result.is_err(), "{result:?}");

    assert_eq!(s.app.store.entries_snapshot(&s.id), before);
    s.app
        .store
        .append_entry(&s.id, "user", "mark", json!("next"))
        .unwrap();
    let anchored: Vec<usize> = s
        .app
        .store
        .entries(&s.id)
        .iter()
        .map(|e| e.at_message)
        .collect();
    assert_eq!(anchored, [4, 4], "not at the cut");
}
