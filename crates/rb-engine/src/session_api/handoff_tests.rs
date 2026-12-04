use super::*;
use crate::Engine;
use rb_agent::session::SessionRecord;
use std::sync::Arc;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn setup(dir: &std::path::Path, daemon: &tokio::runtime::Runtime) -> (Arc<Engine>, EngineSessions) {
    let cfg = crate::testing::fake_config_in(dir, &[]);
    let app = Arc::new(Engine::builder(cfg.paths, cfg.settings).build().unwrap());
    app.adopt_vm_watch();
    let host = EngineSessions {
        watch: app.vm_watch.clone(),
        store: app.store.clone(),
        runtime: Some(daemon.handle().clone()),
        flushing: Arc::default(),
    };
    (app, host)
}

// Not driving the daemon puts a deterministic barrier before persistence,
// without adding a production test hook or relying on a slow filesystem.
fn finish_after_daemon_runs(
    app: &Engine,
    caller: &tokio::runtime::Runtime,
    daemon: &tokio::runtime::Runtime,
) {
    let generation = app.begin_handoff().unwrap();
    // The drain's own budget and the wait below are hang guards: what the
    // persistence costs on a loaded machine is not what these tests assert.
    let mut drain = Box::pin(app.drain_handoff(generation, Duration::from_secs(600)));
    caller.block_on(async {
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut drain)
                .await
                .is_err(),
            "drain completed while detached persistence had not run"
        );
    });
    daemon.block_on(async {
        (&mut drain).await.unwrap();
    });
}

#[test]
fn detached_set_title_retains_admission_after_caller_drops() {
    let dir = rb_testing::TestDir::new();
    let caller = runtime();
    let daemon = runtime();
    let (app, host) = setup(&dir, &daemon);
    let record = SessionRecord::new("test", "test", "/work");
    caller.block_on(app.store.save(&record)).unwrap();

    // Callback cancellation drops this future; its task must still finish.
    drop(host.set_title(&record.id, "test", "persisted after cancellation"));
    finish_after_daemon_runs(&app, &caller, &daemon);
    caller.block_on(async {
        assert!(
            host.set_title(&record.id, "test", "fenced")
                .await
                .unwrap_err()
                .contains("admission is closed")
        );
        assert_eq!(
            app.store.load(&record.id).await.unwrap().title,
            Some(SessionTitle::auto("persisted after cancellation"))
        );
    });
}

#[test]
fn detached_work_inherits_admission_for_nested_engine_mutation() {
    let dir = rb_testing::TestDir::new();
    let caller = runtime();
    let daemon = runtime();
    let (app, host) = setup(&dir, &daemon);
    let record = SessionRecord::new("test", "test", "/work");
    caller.block_on(app.store.save(&record)).unwrap();
    let engine = app.clone();
    let id = record.id.clone();
    let result = host.on_daemon(async move {
        engine
            .rename_session(&id, "nested")
            .await
            .map_err(|e| e.to_string())
    });
    finish_after_daemon_runs(&app, &caller, &daemon);
    caller.block_on(result).unwrap();
    assert_eq!(
        caller.block_on(app.store.load(&record.id)).unwrap().title,
        Some(SessionTitle::user("nested"))
    );
}

#[test]
fn coalesced_flush_retains_admission_until_entries_are_persisted() {
    let dir = rb_testing::TestDir::new();
    let caller = runtime();
    let daemon = runtime();
    let (app, host) = setup(&dir, &daemon);
    let record = SessionRecord::new("test", "test", "/work");
    caller.block_on(app.store.save(&record)).unwrap();
    host.append(&record.id, "test", "first", serde_json::json!(1))
        .unwrap();
    host.append(&record.id, "test", "second", serde_json::json!(2))
        .unwrap();
    assert_eq!(lock(&host.flushing).len(), 1);
    finish_after_daemon_runs(&app, &caller, &daemon);
    assert!(
        host.append(&record.id, "test", "fenced", serde_json::json!(3))
            .is_err()
    );
    let path = app
        .store
        .session_dir(&record.id)
        .unwrap()
        .join(rb_agent::session::layout::LOG_FILE);
    let log = std::fs::read_to_string(path).unwrap();
    assert!(log.contains("first"));
    assert!(log.contains("second"));
    assert!(!log.contains("fenced"));
}
