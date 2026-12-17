//! One `/reload` brings every session of the daemon to the files on disk: the
//! idle ones at once, the busy ones when their turn ends, and none of it
//! starts a process.

use super::*;
use crate::testing::{FnProvider, fake_config_in, text, tool_calls, wait_for_file};
use crate::turns::Submission;
use rb_ipc::ServerMessage;
use rb_testing::HANG_LIMIT;
use serde_json::json;
use tokio::sync::mpsc::UnboundedReceiver;

struct Fleet {
    dir: TestDir,
    app: Arc<Engine>,
    ids: Vec<String>,
    listeners: Vec<UnboundedReceiver<Arc<ServerMessage>>>,
    spawns: Arc<crate::testing::SpawnLog>,
    seen: Vec<Vec<ServerEvent>>,
}

/// A provider that answers "hold" with a shell command that waits for the
/// file `gate`, and everything else with "ok".
fn holding_provider(
    started: &std::path::Path,
    gate: &std::path::Path,
) -> Arc<crate::testing::FnProvider> {
    let command = format!(
        "touch {}; until [ -e {} ]; do sleep 0.02; done; echo through",
        started.display(),
        gate.display()
    );
    let (provider, _) = FnProvider::new(move |_, request| {
        let held = request.messages.iter().any(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { text } if text == "hold"))
        });
        let answered = request.messages.iter().any(|m| m.role == Role::Tool);
        if held && !answered {
            tool_calls(&[("c1", "shell", json!({ "command": command }))])
        } else {
            text("ok")
        }
    });
    provider
}

impl Fleet {
    /// Three sessions in one engine, each in a project of its own.
    async fn new(started: &std::path::Path, gate: &std::path::Path) -> Self {
        let dir = TestDir::new();
        Self::in_dir(dir, started, gate, &["a", "b", "c"], "dangerous").await
    }

    /// One session for each of `projects` (a name may repeat to share a
    /// project), in permission mode `mode`.
    async fn in_dir(
        dir: TestDir,
        started: &std::path::Path,
        gate: &std::path::Path,
        projects: &[&str],
        mode: &str,
    ) -> Self {
        let config = fake_config_in(dir.path(), &["anthropic"]);
        let spawns = crate::testing::SpawnLog::new();
        let app = Arc::new(
            crate::testing::build_engine_with_exec(config, spawns.exec()).expect("build_engine"),
        );
        app.set_provider_for_test(holding_provider(started, gate))
            .await;
        let (provider_name, model) = app.default_selection().await;
        let mut ids = Vec::new();
        let mut listeners = Vec::new();
        for name in projects {
            let project = dir.path().join(name);
            std::fs::create_dir_all(project.join(".git")).expect("project");
            let id = app
                .open_session_with(
                    None,
                    provider_name.clone(),
                    model.clone(),
                    project.to_string_lossy().to_string(),
                    OpenOptions {
                        dangerous: mode == "dangerous",
                        ..OpenOptions::default()
                    },
                )
                .await
                .expect("open_session")
                .into_iter()
                .find_map(|event| match event {
                    ServerEvent::SessionOpened { session_id, .. } => Some(session_id),
                    _ => None,
                })
                .expect("SessionOpened");
            app.set_permission_mode(&id, mode.to_string())
                .await
                .expect("mode");
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            app.attach_writer(&id, tx).await.expect("attach");
            ids.push(id);
            listeners.push(rx);
        }
        Self {
            dir,
            app,
            spawns,
            seen: vec![Vec::new(); ids.len()],
            ids,
            listeners,
        }
    }

    async fn hash(&self, at: usize) -> String {
        self.app
            .get_runtime(&self.ids[at])
            .await
            .expect("runtime")
            .config_hash
            .clone()
    }

    async fn runtime(&self, at: usize) -> Arc<SessionRuntime> {
        self.app.get_runtime(&self.ids[at]).await.expect("runtime")
    }

    /// Every event session `at` has been sent so far, in order.
    fn events(&mut self, at: usize) -> &[ServerEvent] {
        while let Ok(message) = self.listeners[at].try_recv() {
            self.seen[at].extend(message.to_server_events());
        }
        &self.seen[at]
    }

    /// How many reload results session `at` has been sent.
    fn reloaded_notices(&mut self, at: usize) -> usize {
        notices_in(self.events(at))
    }

    fn edit_init(&self, line: &str) {
        let path = self.dir.path().join("init.lua");
        let mut source = std::fs::read_to_string(&path).unwrap_or_default();
        source.push_str(line);
        source.push('\n');
        std::fs::write(path, source).expect("edit init.lua");
    }

    async fn submit(&self, at: usize, text: &str, id: &str) {
        self.submit_as(at, text, id, rb_ipc::Delivery::default())
            .await;
    }

    async fn submit_as(&self, at: usize, text: &str, id: &str, delivery: rb_ipc::Delivery) {
        let admitted = self
            .app
            .submit_input(
                &self.ids[at],
                "tui",
                Submission {
                    content: text.to_string(),
                    mentions: Vec::new(),
                    images: Vec::new(),
                    delivery,
                    client_msg_id: id.to_string(),
                },
            )
            .await
            .expect("admitted");
        assert!(matches!(admitted, ServerEvent::InputAdmitted { .. }));
    }

    async fn hold(&self, at: usize) {
        self.submit(at, "hold", "m1").await;
    }

    /// Wait until no session runs a turn and no reload waits, so nothing
    /// writes into the test's directory after the test ends.
    async fn settle(&self) {
        let (app, ids) = (self.app.clone(), self.ids.clone());
        wait_until("the fleet never settled", async || {
            let mut busy = false;
            for id in &ids {
                busy |= app.turn_running(id);
            }
            !busy
        })
        .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    /// Wait for session `at` to run on config `hash` with no turn running.
    async fn wait_for_hash(&self, at: usize, hash: &str) {
        let (app, id, hash) = (self.app.clone(), self.ids[at].clone(), hash.to_string());
        wait_until("the session never followed", async || {
            app.get_runtime(&id)
                .await
                .is_some_and(|r| r.config_hash == hash)
                && !app.turn_running(&id)
        })
        .await;
    }
}

fn notices_in(events: &[ServerEvent]) -> usize {
    assert!(
        !events.iter().any(|event| {
            matches!(event, ServerEvent::MessageAdded { message }
            if message.content.iter().any(|block| {
                matches!(block, ContentBlock::Text { text } if text == "config reloaded")
            }))
        }),
        "the typed reload result must not be echoed as a second transcript line"
    );
    events
        .iter()
        .filter(|event| matches!(event, ServerEvent::PermissionsReloaded { .. }))
        .count()
}

async fn wait_until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    for _ in 0..1000 {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_in_one_session_brings_an_idle_one_along_and_a_busy_one_after_its_turn() {
    let scratch = TestDir::new();
    let (started, gate) = (scratch.path().join("started"), scratch.path().join("gate"));
    let mut fleet = Fleet::new(&started, &gate).await;
    let before = fleet.hash(1).await;
    assert!(
        !before.is_empty(),
        "an opened session keeps its fingerprint"
    );
    assert_eq!(fleet.hash(0).await, before);
    let daemon_before = fleet.app.daemon_config_hash();

    // C is mid-turn when the file changes.
    fleet.hold(2).await;
    wait_for_file(&started).await;
    fleet.edit_init("-- edited");
    let busy_runtime = fleet.runtime(2).await;

    let reply = fleet
        .app
        .reload_config(&fleet.ids[0])
        .await
        .expect("reload");

    let after = fleet.hash(0).await;
    assert_ne!(after, before, "A reloaded");
    assert_ne!(
        fleet.app.daemon_config_hash(),
        daemon_before,
        "the daemon VM too"
    );
    assert_eq!(notices_in(&reply), 1, "A's reply carries its notice");
    fleet.wait_for_hash(1, &after).await;
    assert_eq!(fleet.reloaded_notices(1), 1, "the idle session B followed");
    assert_eq!(
        fleet.hash(2).await,
        before,
        "C is mid-turn and keeps its VM"
    );
    assert!(Arc::ptr_eq(&busy_runtime, &fleet.runtime(2).await));
    assert_eq!(fleet.reloaded_notices(2), 0);

    std::fs::write(&gate, "").expect("open the gate");
    fleet.wait_for_hash(2, &after).await;
    assert_eq!(fleet.reloaded_notices(2), 1, "one notice, after the turn");
    let events = fleet.events(2);
    let ready = events
        .iter()
        .rposition(|e| matches!(e, ServerEvent::TurnReady { .. }))
        .expect("TurnReady");
    let notice = events
        .iter()
        .position(|e| notices_in(std::slice::from_ref(e)) == 1)
        .expect("notice");
    assert!(ready < notice, "the reload does not delay TurnReady");
    assert!(
        fleet.app.reload_pending.lock().unwrap().is_empty(),
        "nothing waits"
    );
    assert!(
        !fleet.spawns.started_this_binary(),
        "a reload starts no process of this binary: {:?}",
        fleet.spawns.started()
    );
    fleet.settle().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_leaves_alone_a_session_whose_files_did_not_change() {
    let scratch = TestDir::new();
    let (started, gate) = (scratch.path().join("started"), scratch.path().join("gate"));
    let mut fleet = Fleet::new(&started, &gate).await;
    let b = fleet.runtime(1).await;
    // Same bytes, new mtime: a touch is no edit.
    let init = fleet.dir.path().join("init.lua");
    let bytes = std::fs::read(&init).expect("init.lua");
    std::fs::write(&init, bytes).expect("rewrite");
    let reply = fleet
        .app
        .reload_config(&fleet.ids[0])
        .await
        .expect("reload");
    fleet.app.follow_reload(Some(&fleet.ids[0])).await;
    assert!(
        Arc::ptr_eq(&b, &fleet.runtime(1).await),
        "B was not rebuilt"
    );
    assert_eq!(fleet.reloaded_notices(1), 0);
    assert_eq!(notices_in(&reply), 1, "the session that asked reloads");
    fleet.settle().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_reload_brings_every_stale_session_along() {
    let scratch = TestDir::new();
    let (started, gate) = (scratch.path().join("started"), scratch.path().join("gate"));
    let mut fleet = Fleet::new(&started, &gate).await;
    let before = fleet.hash(0).await;
    fleet.edit_init("-- edited");
    fleet.app.reload_all_config().await.expect("reload");
    let (app, id, old) = (fleet.app.clone(), fleet.ids[0].clone(), before.clone());
    wait_until("session 0 never reloaded", async || {
        app.get_runtime(&id)
            .await
            .is_some_and(|r| r.config_hash != old)
    })
    .await;
    let after = fleet.hash(0).await;
    assert_ne!(after, before);
    for at in 0..3 {
        fleet.wait_for_hash(at, &after).await;
        assert_eq!(fleet.reloaded_notices(at), 1);
    }
    fleet.settle().await;
}

/// Wait for session `at` to run on a config other than `old`.
async fn wait_for_change(fleet: &Fleet, at: usize, old: &str) -> String {
    let (app, id, old) = (fleet.app.clone(), fleet.ids[at].clone(), old.to_string());
    wait_until("the session never reloaded", async || {
        app.get_runtime(&id)
            .await
            .is_some_and(|r| r.config_hash != old)
    })
    .await;
    fleet.hash(at).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_submit_in_the_slot_free_window_runs_on_the_new_config() {
    let scratch = TestDir::new();
    let (started, gate) = (scratch.path().join("started"), scratch.path().join("gate"));
    let fleet = Fleet::new(&started, &gate).await;
    let before = fleet.hash(1).await;
    fleet.edit_init("-- edited");
    // Marked, and nothing has run the reload yet.
    fleet
        .app
        .reload_pending
        .lock()
        .unwrap()
        .insert(fleet.ids[1].clone(), before.clone().into());
    fleet.submit(1, "hi", "m1").await;
    let after = wait_for_change(&fleet, 1, &before).await;
    assert_ne!(after, before);
    assert!(!fleet.app.is_reload_pending(&fleet.ids[1]));
    fleet.settle().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_non_turn_claim_that_releases_reloads_the_marked_session() {
    let scratch = TestDir::new();
    let (started, gate) = (scratch.path().join("started"), scratch.path().join("gate"));
    let fleet = Fleet::new(&started, &gate).await;
    let before = fleet.hash(1).await;
    let runner = TurnRunner::new(fleet.app.clone());
    let held = runner.claim(&fleet.ids[1]).await.expect("the slot is free");
    fleet.edit_init("-- edited");
    fleet
        .app
        .reload_config(&fleet.ids[0])
        .await
        .expect("reload");
    fleet.app.follow_reload(Some(&fleet.ids[0])).await;
    assert_eq!(fleet.hash(1).await, before, "the claim holds the slot");
    assert!(fleet.app.is_reload_pending(&fleet.ids[1]));
    runner.release(held).await;
    let after = wait_for_change(&fleet, 1, &before).await;
    assert_ne!(after, before, "release reloads it");
    fleet.settle().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_to_a_session_paused_on_an_approval_runs_on_the_new_config() {
    let scratch = TestDir::new();
    let (started, gate) = (scratch.path().join("started"), scratch.path().join("gate"));
    let dir = TestDir::new();
    let fleet = Fleet::in_dir(dir, &started, &gate, &["a", "b"], "regular").await;
    let before = fleet.hash(1).await;
    fleet.hold(1).await;
    let (app, id) = (fleet.app.clone(), fleet.ids[1].clone());
    wait_until("no approval was asked", async || {
        app.session_awaiting_approval(&id).await
    })
    .await;
    fleet.edit_init("-- edited");
    fleet
        .app
        .reload_config(&fleet.ids[0])
        .await
        .expect("reload");
    fleet.app.follow_reload(Some(&fleet.ids[0])).await;
    assert_eq!(fleet.hash(1).await, before, "paused is not idle");
    assert!(fleet.app.is_reload_pending(&fleet.ids[1]));
    // Only an interrupt starts a turn over a pending approval.
    fleet
        .submit_as(1, "next", "m2", rb_ipc::Delivery::Interrupt)
        .await;
    let after = wait_for_change(&fleet, 1, &before).await;
    assert_ne!(after, before);
    fleet.settle().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_concurrent_reloads_reload_each_session_once() {
    let scratch = TestDir::new();
    let (started, gate) = (scratch.path().join("started"), scratch.path().join("gate"));
    let mut fleet = Fleet::new(&started, &gate).await;
    let before = fleet.hash(1).await;
    fleet.edit_init("-- edited");
    let (first, second) = tokio::join!(
        fleet.app.reload_config(&fleet.ids[0]),
        fleet.app.reload_config(&fleet.ids[2]),
    );
    first.expect("first");
    second.expect("second");
    let after = wait_for_change(&fleet, 1, &before).await;
    for at in 0..3 {
        fleet.wait_for_hash(at, &after).await;
    }
    fleet.app.follow_reload(None).await;
    assert_eq!(fleet.reloaded_notices(1), 1, "B reloaded once");
    fleet.settle().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_session_does_not_come_back_and_forgets_its_mark() {
    let scratch = TestDir::new();
    let (started, gate) = (scratch.path().join("started"), scratch.path().join("gate"));
    let fleet = Fleet::new(&started, &gate).await;
    let id = fleet.ids[1].clone();
    let before = fleet.hash(1).await;
    fleet
        .app
        .reload_pending
        .lock()
        .unwrap()
        .insert(id.clone(), before.into());
    let cwd = fleet.dir.path().join("b").to_string_lossy().to_string();
    fleet.app.close_session(&id).await.expect("close");
    assert!(!fleet.app.is_reload_pending(&id), "close forgets the mark");
    let rebuilt = fleet.app.rebuild_runtime(&id, Some(&cwd), true).await;
    assert!(rebuilt.is_err(), "a rebuild does not resurrect it");
    assert!(fleet.app.get_runtime(&id).await.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trusting_a_workspace_marks_its_other_sessions() {
    let scratch = TestDir::new();
    let (started, gate) = (scratch.path().join("started"), scratch.path().join("gate"));
    let dir = TestDir::new();
    dir.create_dir("shared/.rustbucket");
    std::fs::write(
        dir.path().join("shared/.rustbucket/init.lua"),
        "-- project\n",
    )
    .unwrap();
    let fleet = Fleet::in_dir(dir, &started, &gate, &["shared", "shared"], "dangerous").await;
    let before = fleet.hash(1).await;
    fleet.app.trust_project(&fleet.ids[0]).await.expect("trust");
    let after = wait_for_change(&fleet, 1, &before).await;
    assert_ne!(after, before, "the other session loads the project too");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_inside_a_user_plugin_makes_sessions_stale() {
    let scratch = TestDir::new();
    let (started, gate) = (scratch.path().join("started"), scratch.path().join("gate"));
    let dir = TestDir::new();
    dir.create_dir("plugins/p/plugin");
    std::fs::write(
        dir.path().join("plugins/p/plugin.json"),
        r#"{"default_enabled":true}"#,
    )
    .unwrap();
    let file = dir.path().join("plugins/p/plugin/a.lua");
    std::fs::write(&file, "-- one\n").unwrap();
    let fleet = Fleet::in_dir(dir, &started, &gate, &["a", "b"], "dangerous").await;
    let before = fleet.hash(1).await;
    std::fs::write(&file, "-- two\n").unwrap();
    fleet
        .app
        .reload_config(&fleet.ids[0])
        .await
        .expect("reload");
    let after = wait_for_change(&fleet, 1, &before).await;
    assert_ne!(after, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_that_loses_the_session_to_a_close_does_not_publish() {
    let scratch = TestDir::new();
    let (started, gate) = (scratch.path().join("started"), scratch.path().join("gate"));
    let fleet = Fleet::new(&started, &gate).await;
    let id = fleet.ids[1].clone();
    let cwd = fleet.dir.path().join("b").to_string_lossy().to_string();
    let reached = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    *fleet.app.rebuild_gate.lock().unwrap() = Some((reached.clone(), resume.clone()));
    let rebuild = {
        let (app, id) = (fleet.app.clone(), id.clone());
        tokio::spawn(async move { app.rebuild_runtime(&id, Some(&cwd), true).await.map(|_| ()) })
    };
    // The fresh runtime is built and waits to be published.
    reached.notified().await;
    fleet.app.close_session(&id).await.expect("close");
    resume.notify_one();
    let result = rebuild.await.expect("task");
    assert!(result.is_err(), "the rebuild finds the session gone");
    assert!(
        fleet.app.get_runtime(&id).await.is_none(),
        "not resurrected"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_during_a_long_turn_returns_at_once_and_the_session_reloads_after_it() {
    let scratch = TestDir::new();
    let (started, gate) = (scratch.path().join("started"), scratch.path().join("gate"));
    let mut fleet = Fleet::new(&started, &gate).await;
    let before = fleet.hash(0).await;
    fleet.hold(0).await;
    wait_for_file(&started).await;
    fleet.edit_init("-- edited");

    let reply = tokio::time::timeout(HANG_LIMIT, fleet.app.reload_config(&fleet.ids[0]))
        .await
        .expect("a /reload does not wait for the turn")
        .expect("reload");
    assert_eq!(notices_in(&reply), 0, "not reloaded mid-turn");
    assert_eq!(fleet.hash(0).await, before);
    assert!(fleet.app.is_reload_pending(&fleet.ids[0]));
    // The others are not held up by it.
    let after = wait_for_change(&fleet, 1, &before).await;

    std::fs::write(&gate, "").expect("open the gate");
    fleet.wait_for_hash(0, &after).await;
    assert_eq!(fleet.reloaded_notices(0), 1, "reloaded when the turn ended");
    fleet.settle().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_reload_from_inside_a_turn_does_not_hang() {
    let scratch = TestDir::new();
    let (started, gate) = (scratch.path().join("started"), scratch.path().join("gate"));
    let fleet = Fleet::new(&started, &gate).await;
    fleet.hold(0).await;
    wait_for_file(&started).await;
    fleet.edit_init("-- edited");
    // What `rustbucket server reload` in the turn's shell asks of the daemon, and a
    // /reload in another session, while the turn runs.
    let (all, other) = tokio::join!(
        tokio::time::timeout(HANG_LIMIT, fleet.app.reload_all_config()),
        tokio::time::timeout(HANG_LIMIT, fleet.app.reload_config(&fleet.ids[1])),
    );
    all.expect("server reload returns").expect("reload");
    other.expect("/reload returns").expect("reload");
    std::fs::write(&gate, "").expect("open the gate");
    fleet.settle().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn marked_sessions_still_start_their_turns_while_another_runs_a_long_one() {
    let scratch = TestDir::new();
    let (started, gate) = (scratch.path().join("started"), scratch.path().join("gate"));
    let fleet = Fleet::new(&started, &gate).await;
    let (b_before, c_before) = (fleet.hash(1).await, fleet.hash(2).await);
    fleet.hold(0).await;
    wait_for_file(&started).await;
    fleet.edit_init("-- edited");
    // A's /reload and two marked sessions, all while A's turn runs.
    tokio::time::timeout(HANG_LIMIT, fleet.app.reload_config(&fleet.ids[0]))
        .await
        .expect("returns")
        .expect("reload");
    for (at, hash) in [(1, &b_before), (2, &c_before)] {
        fleet
            .app
            .reload_pending
            .lock()
            .unwrap()
            .insert(fleet.ids[at].clone(), hash.clone().into());
        fleet.submit(at, "hi", &format!("m{at}")).await;
    }
    for (at, hash) in [(1, &b_before), (2, &c_before)] {
        wait_for_change(&fleet, at, hash).await;
    }
    std::fs::write(&gate, "").expect("open the gate");
    fleet.settle().await;
}

fn effort_change() -> Vec<rb_ipc::SettingChange> {
    vec![rb_ipc::SettingChange {
        path: "permissions.modes.auto.reviewer.effort".into(),
        value: Some(json!("high")),
    }]
}

/// A saved setting reloads every session, but not one paused on an
/// approval: it is marked, and reloads, quietly, when a turn takes it on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_setting_waits_for_a_session_paused_on_an_approval() {
    let scratch = TestDir::new();
    let (started, gate) = (scratch.path().join("started"), scratch.path().join("gate"));
    let dir = TestDir::new();
    let mut fleet = Fleet::in_dir(dir, &started, &gate, &["a", "b"], "regular").await;
    let before = fleet.hash(1).await;
    fleet.hold(1).await;
    let (app, id) = (fleet.app.clone(), fleet.ids[1].clone());
    wait_until("no approval was asked", async || {
        app.session_awaiting_approval(&id).await
    })
    .await;
    fleet
        .app
        .set_settings(&fleet.ids[0], effort_change(), Vec::new())
        .await
        .expect("saved");
    assert_eq!(fleet.hash(1).await, before, "paused is not idle");
    assert!(fleet.app.reload_pending.lock().unwrap()[&fleet.ids[1]].quiet);
    fleet
        .submit_as(1, "next", "m2", rb_ipc::Delivery::Interrupt)
        .await;
    wait_for_change(&fleet, 1, &before).await;
    fleet.settle().await;
    assert_eq!(fleet.reloaded_notices(1), 0, "a setting is no /reload");
}

/// A session in a turn when a setting is saved reloads when the turn ends,
/// with no reload notice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_setting_reloads_a_busy_session_quietly_after_its_turn() {
    let scratch = TestDir::new();
    let (started, gate) = (scratch.path().join("started"), scratch.path().join("gate"));
    let mut fleet = Fleet::new(&started, &gate).await;
    let before = fleet.hash(2).await;
    fleet.hold(2).await;
    wait_for_file(&started).await;
    fleet
        .app
        .set_settings(&fleet.ids[0], effort_change(), Vec::new())
        .await
        .expect("saved");
    assert_eq!(fleet.hash(2).await, before, "a turn is not idle");
    assert!(fleet.app.reload_pending.lock().unwrap()[&fleet.ids[2]].quiet);
    std::fs::write(&gate, "").expect("gate");
    wait_for_change(&fleet, 2, &before).await;
    fleet.settle().await;
    assert_eq!(fleet.reloaded_notices(2), 0, "a setting is no /reload");
}

/// A saved setting reloads an idle session quietly: the mode it runs in and
/// nothing else, not the files' notices again, though its config has an
/// error those notices told when it loaded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_setting_tells_an_idle_session_its_mode_and_no_notice() {
    let scratch = TestDir::new();
    let (started, gate) = (scratch.path().join("started"), scratch.path().join("gate"));
    let dir = TestDir::new();
    let mut fleet = Fleet::in_dir(dir, &started, &gate, &["a", "b"], "regular").await;
    let loaded = fleet.hash(1).await;
    fleet.edit_init("rb.opt.nope = 1");
    fleet
        .app
        .reload_config(&fleet.ids[0])
        .await
        .expect("reload");
    let before = wait_for_change(&fleet, 1, &loaded).await;
    let app = fleet.app.clone();
    wait_until("the follow never ended", async || {
        app.reload_pending.lock().unwrap().is_empty()
    })
    .await;
    fleet.settle().await;
    let seen = fleet.events(1).len();
    assert!(
        fleet
            .events(1)
            .iter()
            .any(|e| matches!(e, ServerEvent::MessageAdded { .. })),
        "the error was told once: {:?}",
        fleet.events(1)
    );
    fleet
        .app
        .set_settings(&fleet.ids[0], effort_change(), Vec::new())
        .await
        .expect("saved");
    assert_ne!(fleet.hash(1).await, before, "it reloaded");
    let after: Vec<ServerEvent> = fleet.events(1)[seen..].to_vec();
    assert!(
        after
            .iter()
            .any(|e| matches!(e, ServerEvent::PermissionModeChanged { .. })),
        "{after:?}"
    );
    assert!(
        !after.iter().any(|e| matches!(
            e,
            ServerEvent::MessageAdded { .. } | ServerEvent::PermissionsReloaded { .. }
        )),
        "{after:?}"
    );
}

/// A session whose init.lua changed since it loaded is not reloaded quietly
/// by a saved setting: that would take the edit and leave its clients with
/// the old lists. It reloads in full, as `/reload` does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_setting_reloads_in_full_a_session_whose_files_changed() {
    let scratch = TestDir::new();
    let (started, gate) = (scratch.path().join("started"), scratch.path().join("gate"));
    let dir = TestDir::new();
    let mut fleet = Fleet::in_dir(dir, &started, &gate, &["a", "b"], "regular").await;
    let seen = fleet.events(1).len();
    fleet.edit_init("-- edited");
    fleet
        .app
        .set_settings(&fleet.ids[0], effort_change(), Vec::new())
        .await
        .expect("saved");
    let after: Vec<ServerEvent> = fleet.events(1)[seen..].to_vec();
    assert!(
        after
            .iter()
            .any(|e| matches!(e, ServerEvent::PermissionsReloaded { .. })),
        "{after:?}"
    );
    assert!(
        after
            .iter()
            .any(|e| matches!(e, ServerEvent::CommandList { .. }))
    );
    assert_eq!(notices_in(&after), 1, "the reload says so");
    assert!(fleet.app.stale_since(&fleet.ids[1]).await.is_none());
}
