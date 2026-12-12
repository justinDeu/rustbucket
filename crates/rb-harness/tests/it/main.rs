//! The harness's namespaces and start, through its binary: a namespace
//! needs a process of its own with one thread. The tests in `userns` need
//! unprivileged user namespaces.

use rb_testing::TestDir;
use std::io::BufRead;
use std::process::{Command, Output, Stdio};

const HARNESS: &str = env!("CARGO_BIN_EXE_rb-harness");

fn harness(runtime_dir: &std::path::Path) -> Command {
    let mut command = Command::new(HARNESS);
    command.env("XDG_RUNTIME_DIR", runtime_dir);
    command
}

/// Run `script` in the harness's namespaces with a /tmp of `size` and
/// `inodes`. Fails, saying why, when this machine refuses unprivileged
/// user namespaces: CI skips the `userns` tests by name instead (see
/// `.gitlab-ci.yml`).
fn in_namespace(size: &str, inodes: u64, script: &str) -> Output {
    let dir = TestDir::new();
    let out = harness(&dir)
        .args([
            "ns-exec",
            "--tmp-size",
            size,
            "--tmp-inodes",
            &inodes.to_string(),
            "--",
        ])
        .args(["sh", "-c", script])
        .output()
        .expect("runs the harness");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("needs unprivileged user namespaces"),
        "the userns tests need unprivileged user namespaces: {stderr}"
    );
    out
}

/// A start that fails after the socket was bound takes the socket away,
/// and a background start's log goes with it: the error says what it said.
#[test]
fn a_failed_start_leaves_no_file_on_the_host() {
    let dir = TestDir::new();
    let foreground = harness(&dir)
        .args([
            "--name",
            "f",
            "start",
            "--headless",
            "--foreground",
            "--tmp-size",
            "lots!",
        ])
        .output()
        .unwrap();
    assert!(!foreground.status.success());
    assert!(String::from_utf8_lossy(&foreground.stderr).contains("--tmp-size takes a size"));
    let background = harness(&dir)
        .args(["--name", "b", "start", "--headless", "--tmp-size", "lots!"])
        .output()
        .unwrap();
    assert!(!background.status.success());
    assert!(String::from_utf8_lossy(&background.stderr).contains("--tmp-size takes a size"));
    let left: Vec<_> = std::fs::read_dir(dir.join("rb-harness"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

mod userns;
