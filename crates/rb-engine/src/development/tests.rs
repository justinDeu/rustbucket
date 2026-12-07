use super::*;
use rb_testing::TestDir;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn development_lua_workflow_uses_typed_permission_gated_pipeline() {
    use crate::script::api::test_support::{host_in, plugins, run_as};
    use crate::testing::{FnProvider, fake_config, test_session, text};
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let host = host_in(&s.work, &s.work);
    s.app.bind_session_api(&host, &s.id);
    let r = request(&s.work, "lua-one", "printf candidate > output");
    host.lua()
        .globals()
        .set(
            "request",
            rb_lua::json::to_lua(host.lua(), &serde_json::to_value(&r).unwrap()).unwrap(),
        )
        .unwrap();
    host.lua()
        .load(include_str!(
            "../../../../runtime/selfdev/lua/rb/selfdev.lua"
        ))
        .eval::<mlua::Table>()
        .map(|module| host.lua().globals().set("dev", module))
        .unwrap()
        .unwrap();
    let row = run_as(&host, "user", &s.id, "dev.register('fixture', function() return request.stages end); return dev.submit('fixture', request.operation_id, request.source)").await.unwrap();
    assert_eq!(row["request"]["operation_id"], "lua-one");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = run_as(&host, "user", &s.id, "return dev.status('lua-one')")
                .await
                .unwrap();
            if status["state"] == "succeeded" {
                assert_eq!(status["artifacts"][0]["activation_eligible"], false);
                break;
            }
            assert_ne!(status["state"], "failed", "{status}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    plugins(
        &host,
        &[(
            "limited",
            serde_json::json!({"process":["/bin/false"]}),
            serde_json::json!([]),
        )],
    );
    assert!(
        run_as(
            &host,
            "plugin:limited",
            &s.id,
            "return rb.development.submit(request)"
        )
        .await
        .is_err()
    );
    s.app.shutdown_jobs().await;
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "plan", "").await;
    assert!(
        s.app
            .run_development(
                &s.id,
                DevelopmentOp::Submit(Box::new(request(
                    &s.work,
                    "denied",
                    "touch should-not-exist"
                )))
            )
            .await
            .is_err()
    );
    assert!(!s.work.join("should-not-exist").exists());
    s.app.shutdown_jobs().await;
}

#[tokio::test]
async fn handoff_waits_for_development_without_interrupting_it() {
    let dir = TestDir::new();
    let root = dir.join("work");
    fs::create_dir(&root).unwrap();
    let queue = Development::open(dir.join("queue")).unwrap();
    queue
        .submit(
            "session",
            request(&root, "drain", "sleep 0.2; printf done > output"),
            Exec::local(),
        )
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(10), queue.drain_handoff())
            .await
            .is_err()
    );
    let status = queue.status("session", "drain").await.unwrap();
    assert!(matches!(
        status.state,
        DevelopmentState::Queued | DevelopmentState::Running
    ));
    tokio::time::timeout(Duration::from_secs(5), queue.drain_handoff())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        queue.status("session", "drain").await.unwrap().state,
        DevelopmentState::Succeeded
    );
    queue.shutdown().await;
}

#[tokio::test]
async fn development_snapshot_excludes_undeclared_and_refuses_symlinks_secrets_and_size() {
    let dir = TestDir::new();
    let root = dir.join("work");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("undeclared"), b"secret").unwrap();
    let q = Development::open(dir.join("queue")).unwrap();
    let r = request(
        &root,
        "snapshot",
        "sleep 0.1; test ! -e undeclared; cat input > output",
    );
    q.submit("session", r.clone(), Exec::local()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !dir.join("queue/candidate-0/source/input").exists() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    fs::write(root.join("input"), b"live changed").unwrap();
    let row = done(&q, "snapshot").await;
    assert_eq!(row.state, DevelopmentState::Succeeded, "{}", row.detail);
    assert_eq!(fs::read(&row.artifacts[0].path).unwrap(), b"source");
    let mut bad = r;
    bad.operation_id = "bad".into();
    std::os::unix::fs::symlink(&root, root.join("link")).unwrap();
    bad.source.inputs = BTreeMap::from([("link/undeclared".into(), digest(b"secret"))]);
    assert!(
        q.submit("session", bad.clone(), Exec::local())
            .await
            .is_err()
    );
    fs::write(root.join(".env"), b"secret").unwrap();
    bad.source.inputs = BTreeMap::from([(".env".into(), digest(b"secret"))]);
    assert!(
        q.submit("session", bad.clone(), Exec::local())
            .await
            .is_err()
    );
    fs::create_dir(root.join("target")).unwrap();
    fs::write(root.join("target/cache"), b"cache").unwrap();
    bad.source.inputs = BTreeMap::from([("target/cache".into(), digest(b"cache"))]);
    assert!(q.submit("session", bad, Exec::local()).await.is_err());
    let r = request(&root, "large", "true");
    fs::File::create(root.join("input"))
        .unwrap()
        .set_len(33 * 1024 * 1024)
        .unwrap();
    assert!(
        snapshot(&root, &dir.join("large"), &r)
            .unwrap_err()
            .to_string()
            .contains("32 MiB")
    );
    q.shutdown().await;
}

fn request(root: &Path, id: &str, script: &str) -> DevelopmentSubmit {
    fs::write(root.join("input"), b"source").unwrap();
    DevelopmentSubmit {
        operation_id: id.into(),
        workflow: "fixture".into(),
        params: BTreeMap::new(),
        source: SourceEvidence {
            worktree: root.to_string_lossy().into(),
            branch: "fixture".into(),
            revision: "full-revision".into(),
            inputs: BTreeMap::from([("input".into(), digest(b"source"))]),
        },
        stages: vec![DevelopmentStage {
            name: "build".into(),
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            env: BTreeMap::new(),
            timeout_secs: 2,
            artifacts: vec!["output".into()],
        }],
    }
}
async fn done(q: &Development, id: &str) -> DevelopmentStatus {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let row = q.status("session", id).await.unwrap();
            if terminal(&row.state) {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}
#[tokio::test]
async fn durable_dedup_private_artifact_and_recovery() {
    let dir = TestDir::new();
    let root = dir.join("source");
    fs::create_dir(&root).unwrap();
    let q = Development::open(dir.join("queue")).unwrap();
    let r = request(&root, "one", "printf binary > output; printf x >> count");
    q.submit("session", r.clone(), Exec::local()).await.unwrap();
    let row = done(&q, "one").await;
    assert_eq!(row.state, DevelopmentState::Succeeded);
    assert_eq!(row.artifacts.len(), 1);
    fs::write(root.join("output"), b"different").unwrap();
    assert_eq!(fs::read(&row.artifacts[0].path).unwrap(), b"binary");
    assert!(
        q.verify_artifacts("session", "one")
            .await
            .unwrap_err()
            .to_string()
            .contains("not eligible")
    );
    q.shutdown().await;
    let q = Development::open(dir.join("queue")).unwrap();
    assert_eq!(
        q.submit("session", r.clone(), Exec::local())
            .await
            .unwrap()
            .state,
        DevelopmentState::Succeeded
    );
    assert_eq!(
        fs::read(dir.join("queue/candidate-0/source/count")).unwrap(),
        b"x"
    );
    assert!(!root.join("count").exists());
    assert!(q.submit("other", r.clone(), Exec::local()).await.is_err());
    let mut changed = r;
    changed.workflow = "other".into();
    assert!(q.submit("session", changed, Exec::local()).await.is_err());
    fs::set_permissions(&row.artifacts[0].path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&row.artifacts[0].path, b"tampered").unwrap();
    assert!(
        q.verify_artifacts("session", "one")
            .await
            .unwrap_err()
            .to_string()
            .contains("mutated")
    );
    let mut state = q.state.lock().await;
    state.journal.records[0].state = DevelopmentState::Running;
    q.save(&state.journal).unwrap();
    drop(state);
    drop(q);
    let q = Development::open(dir.join("queue")).unwrap();
    assert_eq!(
        q.status("session", "one").await.unwrap().state,
        DevelopmentState::Interrupted
    );
    assert_eq!(
        fs::read(dir.join("queue/candidate-0/source/count")).unwrap(),
        b"x"
    );
    assert!(!root.join("count").exists());
}
#[tokio::test]
async fn cancel_queued_running_mutation_timeout_and_caps() {
    let dir = TestDir::new();
    let root = dir.join("source");
    fs::create_dir(&root).unwrap();
    let q = Development::open(dir.join("queue")).unwrap();
    q.submit(
        "session",
        request(&root, "slow", "sleep 10; touch output"),
        Exec::local(),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    q.submit(
        "session",
        request(&root, "queued", "touch output"),
        Exec::local(),
    )
    .await
    .unwrap();
    assert_eq!(
        q.cancel("session", "queued").await.unwrap().state,
        DevelopmentState::Cancelled
    );
    q.cancel("session", "slow").await.unwrap();
    q.shutdown().await;
    assert!(!root.join("output").exists());
    let q = Development::open(dir.join("second")).unwrap();
    q.submit(
        "session",
        request(
            &root,
            "mutate",
            "chmod u+w input; printf mutation > input; touch output",
        ),
        Exec::local(),
    )
    .await
    .unwrap();
    assert_eq!(done(&q, "mutate").await.state, DevelopmentState::Failed);
    q.submit(
        "session",
        request(&root, "timeout", "sleep 10"),
        Exec::local(),
    )
    .await
    .unwrap();
    assert_eq!(done(&q, "timeout").await.state, DevelopmentState::Failed);
    let mut bad = request(&root, "invalid", "true");
    bad.stages[0].artifacts = vec!["../outside".into()];
    assert!(q.submit("session", bad, Exec::local()).await.is_err());
    q.submit(
        "session",
        request(&root, "log", "yes long | head -c 100000; touch output"),
        Exec::local(),
    )
    .await
    .unwrap();
    assert!(done(&q, "log").await.log.len() <= LOG_BYTES);
    q.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn development_submission_keeps_session_exec_wrappers() {
    use crate::testing::{FnProvider, fake_config, test_session, text};
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        r#"rb.exec.register_wrapper("sandbox", function(spec) error("no container", 0) end)"#,
    )
    .await;
    let marker = s.work.join("stage-marker");
    let r = request(
        &s.work,
        "wrapped",
        &format!("touch {}; touch output", marker.display()),
    );
    s.app
        .run_development(&s.id, DevelopmentOp::Submit(Box::new(r)))
        .await
        .unwrap();
    let row = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let row = s.app.development.status(&s.id, "wrapped").await.unwrap();
            if terminal(&row.state) {
                break row;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(row.state, DevelopmentState::Failed);
    assert!(row.detail.contains("no container"), "{}", row.detail);
    assert!(!marker.exists());
    s.app.shutdown_jobs().await;

    // A synthetic tool context must not inherit its default local Exec.
    let dir = TestDir::new();
    let queue = Development::open(dir.join("queue")).unwrap();
    let tool = integration::tools(&queue).remove(0);
    let mut ctx = rb_tools::ToolContext::new(&*dir);
    ctx.session_id = "session".into();
    let output = tool
        .run(
            serde_json::to_value(request(&dir, "missing", "touch output")).unwrap(),
            &ctx,
        )
        .await;
    assert!(output.is_error);
    assert!(output.text.contains("authority unavailable"));
    assert!(queue.status("session", "missing").await.is_err());
}

#[tokio::test]
async fn development_recovery_accounts_for_unjournaled_copy_and_reservations() {
    let dir = TestDir::new();
    let root = dir.join("work");
    fs::create_dir(&root).unwrap();
    let queue_root = dir.join("queue");
    let q = Development::open(queue_root.clone()).unwrap();
    let r = request(&root, "old", "printf x > output");
    q.submit("session", r.clone(), Exec::local()).await.unwrap();
    let row = done(&q, "old").await;
    q.shutdown().await;
    // Simulate the old crash window: a copied file with no artifact checkpoint.
    // Sparse storage keeps this regression cheap while exercising the full limit.
    let copied_path = row.artifacts[0].path.clone();
    fs::set_permissions(&copied_path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&copied_path)
        .unwrap()
        .set_len(512 * 1024 * 1024)
        .unwrap();
    let mut state = q.state.lock().await;
    state.journal.records[0].artifacts.clear();
    state.journal.records[0].state = DevelopmentState::Running;
    q.save(&state.journal).unwrap();
    drop(state);
    drop(q);
    let q = Development::open(queue_root.clone()).unwrap();
    assert_eq!(q.state.lock().await.journal.orphan_bytes, 512 * 1024 * 1024);
    // Resubmission never retries interrupted stages under fresh authority.
    assert_eq!(
        q.submit("session", r, Exec::local()).await.unwrap().state,
        DevelopmentState::Interrupted
    );
    q.submit(
        "session",
        request(&root, "new", "printf x > output"),
        Exec::local(),
    )
    .await
    .unwrap();
    let row = done(&q, "new").await;
    assert_eq!(row.state, DevelopmentState::Failed);
    assert!(
        row.detail.contains("candidate storage full"),
        "{}",
        row.detail
    );
    assert!(row.artifacts.is_empty());
    q.shutdown().await;
    // A new-journal reservation also charges a copy that never got created.
    fs::remove_file(&copied_path).unwrap();
    let mut state = q.state.lock().await;
    state.journal.records[0]
        .artifacts
        .push(DevelopmentArtifact {
            stage: 0,
            name: "output".into(),
            sha256: digest(b"x"),
            bytes: 512 * 1024 * 1024,
            path: queue_root
                .join("candidate-0/missing")
                .to_string_lossy()
                .into(),
            activation_eligible: false,
        });
    q.save(&state.journal).unwrap();
    drop(state);
    drop(q);
    let q = Development::open(queue_root).unwrap();
    assert_eq!(q.state.lock().await.journal.orphan_bytes, 0);
    q.submit(
        "session",
        request(&root, "reserved", "printf x > output"),
        Exec::local(),
    )
    .await
    .unwrap();
    let row = done(&q, "reserved").await;
    assert_eq!(row.state, DevelopmentState::Failed);
    assert!(row.detail.contains("candidate storage full"));
    q.shutdown().await;
}

/// Every typed operation names the served tool that runs it, and its
/// arguments read back as the same operation: IPC, Lua and the model share
/// one mapping, so neither side can drift to a name or a shape the other
/// does not know.
#[tokio::test]
async fn development_ops_round_trip_through_their_served_tools() {
    let dir = TestDir::new();
    let queue = Development::open(dir.join("queue")).unwrap();
    let id = || "round-trip".to_string();
    let ops = [
        DevelopmentOp::Submit(Box::new(request(&dir, &id(), "true"))),
        DevelopmentOp::Status { operation_id: id() },
        DevelopmentOp::Cancel { operation_id: id() },
    ];
    let tools = integration::tools(&queue);
    assert_eq!(tools.len(), ops.len());
    for (op, tool) in ops.into_iter().zip(tools) {
        assert_eq!(tool.descriptor().name, op.action().tool_name());
        assert!(crate::tools::ENGINE_TOOL_NAMES.contains(&op.action().tool_name()));
        let arguments = super::integration::arguments(&op);
        assert_eq!(tool.validate_input(&arguments), Ok(()));
        assert_eq!(
            super::integration::from_arguments(op.action(), arguments).unwrap(),
            op
        );
    }
    queue.shutdown().await;
}
