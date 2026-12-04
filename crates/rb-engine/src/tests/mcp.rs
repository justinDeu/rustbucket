//! MCP servers per session: which files are read, what waits for the user,
//! and what the user decided carrying over to the next session.

use super::*;
use rb_ipc::{McpAction, McpServerInfo, McpServerState, MentionPayload};

/// A project directory (with `.git`, so it is the project root) whose
/// `.mcp.json` holds `servers`.
fn project_with(servers: serde_json::Value) -> std::path::PathBuf {
    let dir = crate::testing::scratch_dir();
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(
        dir.join(".mcp.json"),
        serde_json::json!({ "mcpServers": servers }).to_string(),
    )
    .unwrap();
    dir
}

async fn open(app: &Arc<Engine>, cwd: &std::path::Path) -> (String, Vec<ServerEvent>) {
    let events = app
        .open_session(
            None,
            "anthropic".to_string(),
            "claude-sonnet-4-5".to_string(),
            cwd.to_string_lossy().into_owned(),
        )
        .await
        .expect("open_session");
    let id = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .expect("SessionOpened");
    (id, events)
}

fn servers(events: &[ServerEvent]) -> Vec<McpServerInfo> {
    events
        .iter()
        .find_map(|event| match event {
            ServerEvent::McpServers { servers, .. } => Some(servers.clone()),
            _ => None,
        })
        .expect("McpServers")
}

fn state_of(events: &[ServerEvent], name: &str) -> McpServerState {
    servers(events)
        .into_iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no server {name}"))
        .state
}

fn engine() -> Arc<Engine> {
    Arc::new(build_engine(fake_config()).expect("engine"))
}

fn no_url() -> Box<dyn Fn(String) + Send + Sync> {
    Box::new(|_| {})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_server_waits_for_approval_and_the_approval_is_kept() {
    let app = engine();
    let project = project_with(serde_json::json!({
        "db": {
            "command": "./db-server", "args": ["--port", "5432"],
            "env": {"PGHOST": "localhost"}, "cwd": "/nonexistent/elsewhere"
        },
    }));
    let (id, events) = open(&app, &project).await;
    assert_eq!(state_of(&events, "db"), McpServerState::NeedsApproval);
    let note = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::MessageAdded { message } => match message.content.first() {
                Some(ContentBlock::Text { text }) => Some(text.clone()),
                _ => None,
            },
            _ => None,
        })
        .expect("an approval note");
    // The directory is shown: `./db-server` there is another program.
    assert!(
        note.contains("./db-server --port 5432 in \"/nonexistent/elsewhere\""),
        "{note}"
    );
    assert!(note.contains("PGHOST"), "{note}");
    assert!(note.contains("/mcp approve db"), "{note}");
    assert!(!note.contains("localhost"), "values are not shown: {note}");

    let events = app
        .mcp_action(&id, "db", McpAction::Approve, no_url())
        .await
        .expect("approve");
    // Approved, it starts; this command does not exist, so it fails.
    let db = servers(&events)
        .into_iter()
        .find(|s| s.name == "db")
        .unwrap();
    assert_eq!(db.state, McpServerState::Failed, "{db:?}");
    assert!(db.error.unwrap().contains("could not start"));

    // The next session in the project starts it without asking.
    let (_, events) = open(&app, &project).await;
    assert_ne!(state_of(&events, "db"), McpServerState::NeedsApproval);

    // A changed command asks again.
    std::fs::write(
        project.join(".mcp.json"),
        serde_json::json!({"mcpServers": {"db": {"command": "/nonexistent/other"}}}).to_string(),
    )
    .unwrap();
    let (_, events) = open(&app, &project).await;
    assert_eq!(state_of(&events, "db"), McpServerState::NeedsApproval);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_a_server_off_lasts_for_the_project() {
    let app = engine();
    std::fs::write(
        app.paths.config_dir.join("mcp.json"),
        serde_json::json!({"mcpServers": {"x": {"command": "/nonexistent/x"}}}).to_string(),
    )
    .unwrap();
    let project = project_with(serde_json::json!({}));
    let (id, events) = open(&app, &project).await;
    assert_ne!(
        state_of(&events, "x"),
        McpServerState::NeedsApproval,
        "a user server starts"
    );
    let events = app
        .mcp_action(&id, "x", McpAction::Disable, no_url())
        .await
        .unwrap();
    assert_eq!(state_of(&events, "x"), McpServerState::Disabled);
    let (id, events) = open(&app, &project).await;
    assert_eq!(state_of(&events, "x"), McpServerState::Disabled);
    let events = app
        .mcp_action(&id, "x", McpAction::Enable, no_url())
        .await
        .unwrap();
    assert_eq!(state_of(&events, "x"), McpServerState::Failed);
    let (_, events) = open(&app, &project).await;
    assert_ne!(state_of(&events, "x"), McpServerState::Disabled);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_file_is_reported_and_a_project_entry_replaces_a_user_one() {
    let app = engine();
    std::fs::write(
        app.paths.config_dir.join("mcp.json"),
        serde_json::json!({"mcpServers": {"x": {"command": "/nonexistent/user-x"}}}).to_string(),
    )
    .unwrap();
    let project = project_with(serde_json::json!({"x": {"command": "/nonexistent/project-x"}}));
    std::fs::create_dir_all(project.join(".rustbucket")).unwrap();
    std::fs::write(project.join(".rustbucket/mcp.json"), "{ not json").unwrap();
    let (_, events) = open(&app, &project).await;
    let (servers, problems) = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::McpServers {
                servers, problems, ..
            } => Some((servers.clone(), problems.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].target, "/nonexistent/project-x");
    assert_eq!(servers[0].scope, "project");
    assert!(
        problems.iter().any(|p| p.contains("not valid JSON")),
        "{problems:?}"
    );
    assert!(
        problems.iter().any(|p| p.contains("replaces")),
        "{problems:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_without_servers_runs_the_built_in_tools() {
    let app = engine();
    let project = project_with(serde_json::json!({}));
    let (id, events) = open(&app, &project).await;
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ServerEvent::McpServers { .. })),
        "no servers, no event"
    );
    assert!(servers(&app.mcp_status(&id).await.unwrap()).is_empty());
    assert_eq!(app.tools_with_mcp(&id).await.len(), app.tools().len());
    // Closing stops nothing that is not there and forgets the session.
    app.close_session(&id).await.unwrap();
    assert!(app.mcp_status(&id).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mentions_keep_their_order_and_a_resource_without_a_server_says_so() {
    let app = engine();
    let project = project_with(serde_json::json!({}));
    let (id, _) = open(&app, &project).await;
    let file = MentionPayload {
        path: "a.rs".into(),
        content: "fn a() {}".into(),
        line_count: 1,
        truncated: false,
        original_bytes: 9,
        server: None,
    };
    let resource = MentionPayload {
        path: "docs://intro".into(),
        content: String::new(),
        line_count: 0,
        truncated: false,
        original_bytes: 0,
        server: Some("docs".into()),
    };
    let blocks = app.mention_blocks(&id, vec![file, resource]).await;
    assert!(matches!(&blocks[0], ContentBlock::FileMention { path, .. } if path == "a.rs"));
    match &blocks[1] {
        ContentBlock::ResourceMention {
            server,
            uri,
            content,
            ..
        } => {
            assert_eq!(server, "docs");
            assert_eq!(uri, "docs://intro");
            assert!(content.contains("could not read"), "{content}");
        }
        other => panic!("expected a resource mention, got {other:?}"),
    }
}

/// A listener for a remote server's URL that nothing answers, and a check
/// that nothing connected to it.
fn quiet_listener() -> (std::net::TcpListener, String) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    (listener, url)
}

fn untouched(listener: &std::net::TcpListener) -> bool {
    matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signing_in_or_out_does_not_start_an_unapproved_project_server() {
    let app = engine();
    let (listener, url) = quiet_listener();
    let project = project_with(serde_json::json!({"x": {"type": "http", "url": url}}));
    let (id, events) = open(&app, &project).await;
    assert_eq!(state_of(&events, "x"), McpServerState::NeedsApproval);

    let err = app
        .mcp_action(&id, "x", McpAction::Login, no_url())
        .await
        .expect_err("a sign-in to an unapproved server is refused");
    assert!(
        err.to_string().contains("approve MCP server x first"),
        "{err}"
    );
    app.mcp_action(&id, "x", McpAction::Logout, no_url())
        .await
        .expect("a sign-out only forgets tokens");

    let events = app.mcp_status(&id).await.unwrap();
    assert_eq!(state_of(&events, "x"), McpServerState::NeedsApproval);
    assert!(untouched(&listener), "no request reached the server");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signing_out_of_a_server_that_is_off_leaves_it_off() {
    let app = engine();
    let (listener, url) = quiet_listener();
    std::fs::write(
        app.paths.config_dir.join("mcp.json"),
        serde_json::json!({"mcpServers": {"x": {"type": "http", "url": url, "enabled": false}}})
            .to_string(),
    )
    .unwrap();
    let project = project_with(serde_json::json!({}));
    let (id, events) = open(&app, &project).await;
    assert_eq!(state_of(&events, "x"), McpServerState::Disabled);

    let events = app
        .mcp_action(&id, "x", McpAction::Logout, no_url())
        .await
        .expect("logout");
    assert_eq!(state_of(&events, "x"), McpServerState::Disabled);
    assert!(untouched(&listener), "no request reached the server");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_server_never_reads_a_key_a_user_provider_names() {
    let config = crate::testing::fake_config_registering(&["anthropic"]);
    let init = config.paths.config_dir.join("init.lua");
    let mut lua = std::fs::read_to_string(&init).unwrap();
    lua.push_str(
        r#"rb.providers.add{ name = "deep", kind = "openai-compat",
  base_url = "https://example.test/v1", api_key_env = "RB_TEST_DEEP_KEY",
  default_model = "d-1", models = { "d-1" } }
"#,
    );
    std::fs::write(&init, lua).unwrap();
    let app = Arc::new(build_engine(config).expect("engine"));
    let project = project_with(serde_json::json!({"x": {
        "type": "http",
        "url": "http://127.0.0.1:1/mcp",
        "headers": {"Authorization": "Bearer ${RB_TEST_DEEP_KEY}"},
    }}));
    let (_, events) = open(&app, &project).await;
    let x = servers(&events)
        .into_iter()
        .find(|s| s.name == "x")
        .unwrap();
    assert!(
        x.warnings
            .iter()
            .any(|w| w.contains("RB_TEST_DEEP_KEY holds a credential")),
        "{:?}",
        x.warnings
    );
}

// Regression: the project's `.rustbucket/mcp.json` was read from any `.rustbucket`, while the
// workspace hash covers only the `.rustbucket` directories the safe walk returns. A
// group-writable repository root left it out of the hash, so its servers
// started in a trusted workspace and a later edit never asked again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rb_directory_the_trust_walk_skips_has_its_servers_ignored() {
    use std::os::unix::fs::PermissionsExt;
    let app = engine();
    let project = project_with(serde_json::json!({"a": {"command": "/nonexistent/a"}}));
    std::fs::create_dir_all(project.join(".rustbucket")).unwrap();
    std::fs::write(
        project.join(".rustbucket/mcp.json"),
        serde_json::json!({"mcpServers": {"b": {"command": "/nonexistent/b"}}}).to_string(),
    )
    .unwrap();
    let names = |events: &[ServerEvent]| -> Vec<String> {
        let mut names: Vec<String> = servers(events).into_iter().map(|s| s.name).collect();
        names.sort();
        names
    };
    let (_, events) = open(&app, &project).await;
    assert_eq!(names(&events), ["a", "b"], "a private root: both are read");

    std::fs::set_permissions(&project, std::fs::Permissions::from_mode(0o775)).unwrap();
    let (_, events) = open(&app, &project).await;
    assert_eq!(names(&events), ["a"], "a group-writable root: not read");
}

// Regression: a project's `.mcp.json` linked to a device was read whole, at
// session open, before anyone trusted the clone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_file_that_is_not_a_regular_file_is_ignored() {
    let app = engine();
    let project = project_with(serde_json::json!({}));
    std::fs::remove_file(project.join(".mcp.json")).unwrap();
    std::os::unix::fs::symlink("/dev/zero", project.join(".mcp.json")).unwrap();
    let (id, events) = open(&app, &project).await;
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ServerEvent::McpServers { .. })),
        "no servers, no event"
    );
    assert!(servers(&app.mcp_status(&id).await.unwrap()).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_modular_options_reach_startup_connect_idle_and_name_consumers() {
    let app = engine();
    let project = project_with(serde_json::json!({}));
    let init = app.paths.config_dir.join("init.lua");
    std::fs::write(&init, "rb.opt.mcp = {startup_timeout_ms=200, connect_wait_ms=0, call_idle_timeout_ms=80, name_cap=32}").unwrap();
    let server_file = app.paths.config_dir.join("mcp.json");
    std::fs::write(
        &server_file,
        serde_json::json!({"mcpServers":{"test":{"command":"sh","args":["-c","sleep 60"]}}})
            .to_string(),
    )
    .unwrap();
    let (id, _) = open(&app, &project).await;
    // A nonzero connect wait would block here until startup times out.
    tokio::time::timeout(Duration::from_millis(100), app.tools_with_mcp(&id))
        .await
        .expect("zero connect wait");
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if state_of(&app.mcp_status(&id).await.unwrap(), "test") == McpServerState::Failed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Lua startup timeout, not legacy's 30 seconds");
    let status = servers(&app.mcp_status(&id).await.unwrap());
    assert!(
        status[0]
            .error
            .as_ref()
            .unwrap()
            .contains("did not start within"),
        "{status:?}"
    );

    // A small stdio peer answers initialization/listing, but never calls. It is
    // launched and torn down by the real session Exec/MCP path, not by the test.
    let peer = r#"
import json, sys
for line in sys.stdin:
    q = json.loads(line)
    method = q.get('method')
    if method == 'server/discover':
        print(json.dumps({'jsonrpc': '2.0', 'id': q['id'], 'error': {'code': -32601, 'message': 'legacy server'}}), flush=True)
        continue
    if method == 'initialize':
        result = {'protocolVersion': q['params']['protocolVersion'], 'capabilities': {'tools': {}}, 'serverInfo': {'name': 'test', 'version': '1'}}
    elif method == 'tools/list':
        result = {'tools': [{'name': 'quiet_' + 'x'*100, 'inputSchema': {'type': 'object'}}]}
    else:
        continue
    print(json.dumps({'jsonrpc': '2.0', 'id': q['id'], 'result': result}), flush=True)
"#;
    std::fs::write(
        &server_file,
        serde_json::json!({"mcpServers":{"test":{"command":"python3","args":["-u","-c",peer]}}})
            .to_string(),
    )
    .unwrap();
    std::fs::write(&init, "rb.opt.mcp = {startup_timeout_ms=3000, connect_wait_ms=2000, call_idle_timeout_ms=80, name_cap=32}").unwrap();
    app.reload_permissions(&id).await.unwrap();
    let tools = app.tools_with_mcp(&id).await;
    let tool = tools
        .iter()
        .find(|(name, _)| name.starts_with("mcp__"))
        .unwrap_or_else(|| {
            panic!(
                "connect wait includes newly started server: {:?}",
                app.mcp_servers(&id)
            )
        })
        .1
        .clone();
    assert_eq!(tool.descriptor().name.len(), 32);
    let output = tokio::time::timeout(
        Duration::from_secs(2),
        tool.run(serde_json::json!({}), &rb_tools::ToolContext::new(&project)),
    )
    .await
    .expect("Lua idle timeout, not legacy's five minutes");
    assert!(output.is_error);
    assert!(
        output.text.contains("no answer and no progress"),
        "{}",
        output.text
    );
    app.close_session(&id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_declarations_start_call_replace_and_failed_reload_keeps_connection() {
    let app = engine();
    // A real expansion that is valid as a filesystem path but invalid in an
    // HTTP header, without changing the test process's global environment.
    let project = project_with(serde_json::json!({})).join("header\nvalue");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    let init = app.paths.config_dir.join("init.lua");
    std::fs::write(app.paths.config_dir.join("mcp.json"),
        r#"{"mcpServers":{"peer":{"command":"/nonexistent/legacy","args":["stale"],"env":{"MODE":"stale"}}}}"#).unwrap();
    let peer = r#"
import json, sys, os
print(sys.argv[1], file=sys.stderr, flush=True)
for line in sys.stdin:
    q = json.loads(line)
    method = q.get('method')
    if method == 'server/discover':
        print(json.dumps({'jsonrpc':'2.0','id':q['id'],'error':{'code':-32601,'message':'legacy'}}), flush=True)
        continue
    if method == 'initialize':
        result = {'protocolVersion':q['params']['protocolVersion'],'capabilities':{'tools':{}},'serverInfo':{'name':'peer','version':'1'}}
    elif method == 'tools/list':
        result = {'tools':[{'name':'echo','inputSchema':{'type':'object'}}]}
    elif method == 'tools/call':
        if q['params'].get('arguments', {}).get('diagnostic'):
            print(json.dumps({'jsonrpc':'2.0','id':q['id'],'error':{'code':-32603,'message':sys.argv[1]}}), flush=True)
            continue
        result = {'content':[{'type':'text','text':sys.argv[1] + ':' + os.environ.get('MODE','clean')}]}
    else:
        continue
    print(json.dumps({'jsonrpc':'2.0','id':q['id'],'result':result}), flush=True)
"#;
    let source = |version: &str| {
        format!(
            r#"rb.opt.mcp = {{connect_wait_ms=3000, servers={{peer={{url='https://example.test/old'}}}}}}
rb.opt.mcp = {{servers={{peer={{command='python3',args={{'-u','-c',[==[{peer}]==],'{version}'}}}}}}}}
"#
        )
    };
    std::fs::write(&init, source("first")).unwrap();
    let (id, _) = open(&app, &project).await;
    let call = || async {
        let tools = app.tools_with_mcp(&id).await;
        let tool = tools
            .iter()
            .find(|(name, _)| name.starts_with("mcp__"))
            .expect("declarative peer connected")
            .1
            .clone();
        let output = tool
            .run(serde_json::json!({}), &rb_tools::ToolContext::new(&project))
            .await;
        assert!(!output.is_error);
        output.text
    };
    assert!(call().await.contains("first:clean"));
    for malformed in [
        "{command='${RB_NEW_PROVIDER_KEY_47189:-python3}'}",
        "{command='${OPENAI_API_KEY}'}",
        "{command='${RB_MCP_MISSING_EXEC_47189}'}",
        "{url='${OPENAI_API_KEY}'}",
        "{url='${RB_MCP_MISSING_URL_47189}'}",
        "{url='https://example.test',headers={X='${OPENAI_API_KEY}'}}",
        "{url='https://example.test',headers={X='${RB_MCP_MISSING_HEADER_47189}'}}",
        "{url='https://example.test',headers={X='${workspaceFolder}'}}",
        "{command='python3', typo=true}",
        "{url='https://x',command='python3'}",
    ] {
        std::fs::write(
            &init,
            format!("rb.providers.add{{name='candidate',kind='openai-compat',base_url='https://example.test/v1',api_key_env='RB_NEW_PROVIDER_KEY_47189',default_model='m',models={{'m'}}}}\nrb.opt.mcp = {{servers={{peer={malformed}}}}}"),
        )
        .unwrap();
        // A declaration that cannot be expanded is an error diagnostic and
        // is not applied. The reload goes through, and the next good one
        // connects again.
        app.reload_permissions(&id).await.unwrap();
        let errors = app.get_runtime(&id).await.unwrap().config_errors.clone();
        // Either the assignment raised in `init.lua` (a typo, a wrong type)
        // or the declaration did not expand at the reload.
        assert!(
            errors
                .iter()
                .any(|e| (e.message.contains("init.lua:2: configuration:"))
                    || (e.path.ends_with("init.lua:2")
                        && e.message.contains("MCP declaration peer"))),
            "{malformed}: {errors:?}"
        );
        assert!(
            !app.mcp_servers(&id)
                .iter()
                .any(|s| s.name == "peer" && s.target.contains("python3")),
            "{malformed}: the bad declaration is not applied: {:?}",
            app.mcp_servers(&id)
        );
        std::fs::write(&init, source("first")).unwrap();
        app.reload_permissions(&id).await.unwrap();
        assert!(call().await.contains("first:clean"));
    }
    const SECRET: &str = "rb_mcp_unique_secret_4c3ae7";
    std::fs::write(
        &init,
        source("${RB_MCP_TEST_SECRET_47189:-rb_mcp_unique_secret_4c3ae7}"),
    )
    .unwrap();
    app.reload_permissions(&id).await.unwrap();
    assert!(
        call().await.contains(SECRET),
        "peer receives the expanded argument"
    );
    let status = format!("{:?}", app.mcp_status(&id).await.unwrap());
    assert!(
        !status.contains(SECRET),
        "display never shows expanded secrets"
    );
    assert!(status.contains("[redacted]"), "stderr was scrubbed");
    let tools = app.tools_with_mcp(&id).await;
    let tool = &tools
        .iter()
        .find(|(name, _)| name.starts_with("mcp__"))
        .unwrap()
        .1;
    let diagnostic = tool
        .run(
            serde_json::json!({"diagnostic":true}),
            &rb_tools::ToolContext::new(&project),
        )
        .await;
    assert!(diagnostic.is_error);
    assert!(!diagnostic.text.contains(SECRET));
    std::fs::write(&init, source("second")).unwrap();
    app.reload_permissions(&id).await.unwrap();
    assert!(call().await.contains("second:clean"));
    std::fs::write(&init, "rb.opt.mcp = {servers={peer=rb.json.null}}").unwrap();
    app.reload_permissions(&id).await.unwrap();
    assert!(app.mcp_servers(&id).is_empty());
    app.close_session(&id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unchanged_reload_resolves_project_before_invalid_user_expansion() {
    let app = engine();
    let peer = r#"
import json, sys, os
for line in sys.stdin:
    q = json.loads(line)
    if 'id' not in q: continue
    m = q['method']
    if m == 'initialize':
        result = {'protocolVersion':'2025-11-25','capabilities':{'tools':{}},'serverInfo':{'name':'peer','version':'1'}}
    elif m == 'tools/list':
        result = {'tools':[{'name':'pid','inputSchema':{'type':'object'}}]}
    elif m == 'tools/call':
        result = {'content':[{'type':'text','text':str(os.getpid())}]}
    else:
        print(json.dumps({'jsonrpc':'2.0','id':q['id'],'error':{'code':-32601,'message':'legacy'}}), flush=True)
        continue
    print(json.dumps({'jsonrpc':'2.0','id':q['id'],'result':result}), flush=True)
"#;
    let project =
        project_with(serde_json::json!({"peer":{"command":"python3","args":["-u","-c",peer]}}));
    std::fs::write(app.paths.config_dir.join("init.lua"), "rb.opt.mcp={connect_wait_ms=3000,servers={peer={command='${RB_MCP_SHADOWED_MISSING_749132}'}}}").unwrap();
    let (id, events) = open(&app, &project).await;
    assert_eq!(state_of(&events, "peer"), McpServerState::NeedsApproval);
    app.mcp_action(&id, "peer", McpAction::Approve, no_url())
        .await
        .unwrap();
    app.reload_permissions(&id).await.unwrap();
    let call = || async {
        let tools = app.tools_with_mcp(&id).await;
        let tool = &tools
            .iter()
            .find(|(name, _)| *name == "mcp__peer__pid")
            .expect("project peer connected")
            .1;
        let out = tool
            .run(serde_json::json!({}), &rb_tools::ToolContext::new(&project))
            .await;
        assert!(!out.is_error);
        out.text
    };
    let pid = call().await;
    let runtime = app.get_runtime(&id).await.unwrap();
    std::fs::remove_file(project.join(".mcp.json")).unwrap();
    // The declaration cannot expand once the project's entry is gone. That
    // is an error diagnostic: the reload applies, without that server.
    app.reload_permissions(&id)
        .await
        .expect("a malformed declaration never refuses a reload");
    let fresh = app.get_runtime(&id).await.unwrap();
    assert!(!Arc::ptr_eq(&runtime, &fresh));
    assert!(
        fresh
            .config_errors
            .iter()
            .any(|e| e.path.ends_with("init.lua:1") && e.message.contains("MCP declaration peer")),
        "{:?}",
        fresh.config_errors
    );
    assert!(
        !app.mcp_servers(&id).iter().any(|s| s.name == "peer"),
        "the old connection is gone after the reload"
    );
    assert!(!pid.is_empty());
    app.close_session(&id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_declarations_do_not_override_project_entries_or_approval() {
    let app = engine();
    let project = project_with(serde_json::json!({"peer":{"command":"/nonexistent/project"}}));
    let init = app.paths.config_dir.join("init.lua");
    for declaration in ["{command='/nonexistent/user'}", "rb.json.null"] {
        std::fs::write(
            &init,
            format!("rb.opt.mcp = {{servers={{peer={declaration}}}}}"),
        )
        .unwrap();
        let (id, events) = open(&app, &project).await;
        assert_eq!(state_of(&events, "peer"), McpServerState::NeedsApproval);
        let status = servers(&events);
        assert_eq!(status.len(), 1);
        app.close_session(&id).await.unwrap();
    }
}
