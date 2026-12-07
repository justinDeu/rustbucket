//! The execution substrate at the engine: every process the engine starts for
//! a session goes through the engine's `Exec`, so a wrapper (the sandbox
//! seam) sees all of them.

use super::*;
use crate::testing::{FnProvider, test_session_on, text, tool_calls};
use rb_tools::exec::{Exec, ExecError, ExecPurpose, ExecWrapper, ProcessSpec};
use serde_json::json;
use std::sync::Mutex;

/// Records every spec and marks the process, as a sandbox launcher would
/// rewrite it.
#[derive(Default)]
struct Recorder {
    seen: Mutex<Vec<(ExecPurpose, String)>>,
}

impl Recorder {
    fn saw(&self, purpose: &ExecPurpose, containing: &str) -> bool {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .any(|(p, line)| p == purpose && line.contains(containing))
    }
}

impl ExecWrapper for Recorder {
    fn wrap(&self, mut spec: ProcessSpec) -> Result<ProcessSpec, ExecError> {
        let line = std::iter::once(spec.program.clone())
            .chain(spec.args.iter().cloned())
            .map(|part| part.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        self.seen.lock().unwrap().push((spec.purpose.clone(), line));
        spec.env.set("RB_WRAPPED", "1");
        Ok(spec)
    }
}

async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !done() {
        assert!(Instant::now() < deadline, "never saw {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn shell() -> ExecPurpose {
    ExecPurpose::Tool {
        name: "shell".to_string(),
    }
}

/// A wrapper that prefixes argv sees every shell, job, monitor, command hook
/// (from a plugin's hooks.json or from a script) and MCP server process, and
/// what it rewrites is what runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrapper_sees_every_shell_job_monitor_hook_and_mcp_server_process() {
    let recorder = Arc::new(Recorder::default());
    let config = fake_config();
    let config_dir = config.paths.config_dir.clone();
    // A user plugin's command hook, and a stdio MCP server and a remote one
    // with a headers helper, both user-level so none waits for an approval.
    let hooker = config_dir.join("plugins").join("hooker");
    std::fs::create_dir_all(&hooker).unwrap();
    std::fs::write(
        hooker.join("plugin.json"),
        json!({ "name": "hooker", "default_enabled": true }).to_string(),
    )
    .unwrap();
    std::fs::write(
        hooker.join("hooks.json"),
        json!({ "hooks": [{
            "id": "seen",
            "event": "turn.complete",
            "command": ["sh", "-c", "echo hook-ran-marker >/dev/null"]
        }] })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        config_dir.join("mcp.json"),
        json!({ "mcpServers": {
            "local": { "command": "/bin/sh", "args": ["-c", "echo mcp-ran-marker >&2"] },
            "remote": {
                "url": "http://127.0.0.1:9/mcp",
                "headersHelper": "echo '{}' # helper-ran-marker"
            }
        } })
        .to_string(),
    )
    .unwrap();

    let (provider, _) = FnProvider::new(|n, _| match n {
        0 => tool_calls(&[
            (
                "fg",
                "shell",
                json!({ "command": "echo \"fg:$RB_WRAPPED\"" }),
            ),
            (
                "bg",
                "shell",
                json!({
                    "command": "echo \"bg:$RB_WRAPPED\"; sleep 0.3",
                    "run_in_background": true
                }),
            ),
        ]),
        _ => text("done"),
    });
    let wrapper = recorder.clone();
    let s = test_session_on(
        config,
        move |config| {
            Engine::builder(config.paths, config.settings)
                .bundled_plugins(crate::testing::bundled_plugins())
                .exec(Exec::local().with_wrapper(wrapper))
                .build()
        },
        provider,
        "dangerous",
        // A command hook a script registers reaches the Exec by another path
        // than a plugin's: through the Lua host.
        r#"rb.hooks.register_command({
            id = "from-lua",
            event = "turn.complete",
            command = { "sh", "-c", "echo lua-hook-ran-marker >/dev/null" },
        })"#,
    )
    .await;

    // Shell, job and command hook, through a turn.
    s.send("go", CancellationToken::new()).await;
    let (fg, fg_error) = s.result_of("fg").await;
    assert!(!fg_error && fg.contains("fg:1"), "{fg}");
    assert!(recorder.saw(&shell(), "echo \"fg:$RB_WRAPPED\""));
    assert!(recorder.saw(&shell(), "echo \"bg:$RB_WRAPPED\""));
    let jobs = s.app.job_snapshot(&s.id);
    assert_eq!(jobs.len(), 1);
    eventually("the job's output", || {
        std::fs::read_to_string(&jobs[0].log_path).is_ok_and(|log| log.contains("bg:1"))
    })
    .await;
    eventually("the command hook", || {
        recorder.saw(&ExecPurpose::Hook, "hook-ran-marker")
    })
    .await;
    eventually("the command hook a script registered", || {
        recorder.saw(&ExecPurpose::Hook, "lua-hook-ran-marker")
    })
    .await;

    // A monitor check.
    s.app
        .clone()
        .monitor_register(MonitorCall {
            session_id: s.id.clone(),
            cwd: s.work.clone(),
            input: json!({
                "command": "echo monitor-ran-marker",
                "success": { "output_contains": "monitor-ran-marker" }
            }),
        })
        .await
        .expect("register");
    eventually("the monitor check", || {
        recorder.saw(&ExecPurpose::Monitor, "monitor-ran-marker")
    })
    .await;

    // The MCP servers of a session opened the usual way.
    s.app
        .open_session(
            None,
            "anthropic".to_string(),
            "claude-sonnet-4-5".to_string(),
            s.work.to_string_lossy().into_owned(),
        )
        .await
        .expect("open_session");
    eventually("the stdio MCP server", || {
        recorder.saw(&ExecPurpose::McpServer, "mcp-ran-marker")
    })
    .await;
    eventually("the headers helper", || {
        recorder.saw(&ExecPurpose::Helper, "helper-ran-marker")
    })
    .await;

    s.app.jobs.shutdown().await;
}

/// Regression: the image converter took the engine's `Exec` at the moment
/// `image_helper` was called, so a host that set its sandbox wrapper after
/// naming the helper ran every image decode outside the sandbox.
#[tokio::test]
async fn the_image_helper_runs_through_the_exec_set_after_it() {
    let recorder = Arc::new(Recorder::default());
    let config = fake_config();
    let engine = Engine::builder(config.paths, config.settings)
        .image_helper(rb_agent::images::ImageHelper::new(
            "sh",
            ["-c", "cat >/dev/null; exit 3", "image-helper-marker"],
        ))
        .exec(Exec::local().with_wrapper(recorder.clone()))
        .build()
        .unwrap();
    let converter = engine.image_converter.clone().expect("a converter");
    let dir = tempfile::tempdir().unwrap();
    let refused = converter
        .convert(
            dir.path(),
            b"not a picture",
            &rb_schema::model::ImageLimits::DEFAULT,
        )
        .await;
    assert!(refused.is_err());
    assert!(
        recorder.saw(&ExecPurpose::Helper, "image-helper-marker"),
        "the wrapper never saw the image helper"
    );
}
