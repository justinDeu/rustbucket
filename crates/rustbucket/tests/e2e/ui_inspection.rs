//! Inspection through real CLI parsing, without daemon or provider startup.
use rb_testing::TestDir;
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{ChildStdin, ChildStdout, Command},
    time::timeout,
};

/// `rustbucket` with an empty stdin. `ui-inspect` reads its stdin to the end,
/// so one inherited from a shell that keeps it open hangs the test.
fn command(data: &Path, ambient: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rustbucket"));
    cmd.env("RUSTBUCKET_DATA_DIR", data)
        .env("RUSTBUCKET_CONFIG_DIR", ambient)
        .current_dir(ambient)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    cmd
}

async fn exchange(
    input: &mut ChildStdin,
    output: &mut Lines<BufReader<ChildStdout>>,
    request: Value,
) -> Value {
    input
        .write_all(format!("{request}\n").as_bytes())
        .await
        .unwrap();
    input.flush().await.unwrap();
    let line = timeout(Duration::from_secs(30), output.next_line())
        .await
        .expect("inspection reply timed out")
        .unwrap()
        .expect("inspection closed before replying");
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["ok"], true, "{reply}");
    reply
}

fn token(frame: &Value) -> Value {
    json!({
        "instance_id": frame["instance_id"],
        "frame_id": frame["frame_id"],
        "action_id": frame["action_id"],
    })
}

fn text(frame: &Value) -> String {
    frame["cells"]
        .as_array()
        .unwrap()
        .iter()
        .map(|cell| cell["symbol"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn ui_inspection_cli_loads_modules_and_settles_lifecycle_before_frames() {
    let data = TestDir::new();
    let ambient = TestDir::new();
    let config = TestDir::new();
    std::fs::write(ambient.join("init.lua"), "error('ambient must not load')").unwrap();
    std::fs::create_dir_all(config.join("lua/custom")).unwrap();
    std::fs::write(config.join("init.lua"), "require('custom.chrome')").unwrap();
    std::fs::write(
        config.join("lua/custom/chrome.lua"),
        r#"
        rb.opt.teams_ui.enabled = false
        rb.on('turn.start', function() error('must not start session') end)
        do
          local ready, resized = false, false
          rb.ui.on('ui.ready', function() ready = true end)
          rb.ui.on('resize', function() resized = true end)
          rb.ui.panel.register('cli-proof', { render = function()
            return { kind = 'text', text = (ready and 'ready' or 'NOT READY')
              .. (resized and ' resized' or ' initial') }
          end })
          rb.ui.layout.register('cli-proof', { root = { panel = 'cli-proof' } })
          rb.ui.layout.activate('cli-proof')
        end
        "#,
    )
    .unwrap();
    let before = std::fs::read(config.join("lua/custom/chrome.lua")).unwrap();
    let mut child = command(data.path(), ambient.path())
        .args(["ui-inspect", "--config-dir"])
        .arg(config.path())
        .args(["--width", "60", "--height", "20"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = exchange(&mut input, &mut output, json!({"op":"frame"})).await;
    assert!(text(&first["frame"]).contains("ready initial"));
    let resized = exchange(
        &mut input,
        &mut output,
        json!({"op":"resize", "expected":token(&first["frame"]), "width":40,"height":12}),
    )
    .await;
    assert!(text(&resized["frame"]).contains("ready resized"));
    assert_eq!(resized["frame"]["width"], 40);
    assert_eq!(resized["frame"]["height"], 12);
    assert_ne!(first["frame"]["action_id"], resized["frame"]["action_id"]);
    let closed = exchange(
        &mut input,
        &mut output,
        json!({"op":"close", "expected":token(&resized["frame"])}),
    )
    .await;
    assert_eq!(closed["closed"], true);
    drop(input);
    let result = timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        std::fs::read(config.join("lua/custom/chrome.lua")).unwrap(),
        before
    );
    assert_eq!(std::fs::read_dir(data.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn ui_inspection_cli_rejects_invalid_config_without_ambient_loading() {
    let data = TestDir::new();
    let ambient = TestDir::new();
    let config = TestDir::new();
    std::fs::write(config.join("init.lua"), "require('missing')").unwrap();
    let invalid = timeout(
        Duration::from_secs(30),
        command(data.path(), ambient.path())
            .args(["ui-inspect", "--config-dir"])
            .arg(config.path())
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("missing"));
    assert_eq!(std::fs::read_dir(data.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn ui_inspection_cli_renders_a_frame_for_a_broken_config_and_exits_nonzero() {
    let data = TestDir::new();
    let ambient = TestDir::new();
    let config = TestDir::new();
    std::fs::write(config.join("init.lua"), "error('a typo')").unwrap();
    let mut child = command(data.path(), ambient.path())
        .args(["ui-inspect", "--config-dir"])
        .arg(config.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"{\"op\":\"frame\"}\n").await.unwrap();
    drop(input);
    let output = timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("a typo"));
    let frame: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(frame["ok"], true, "the frame renders: {frame}");
}

#[tokio::test]
async fn ui_inspection_cli_default_ignores_ambient_config() {
    let data = TestDir::new();
    let ambient = TestDir::new();
    std::fs::write(ambient.join("init.lua"), "error('ambient must not load')").unwrap();
    let mut child = command(data.path(), ambient.path())
        .arg("ui-inspect")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"{\"op\":\"frame\"}\n").await.unwrap();
    drop(input);
    let output = timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let frame: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(frame["ok"], true);
    assert_eq!(std::fs::read_dir(data.path()).unwrap().count(), 0);
}
