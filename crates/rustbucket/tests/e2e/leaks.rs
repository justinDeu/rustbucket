//! What the harness leaves behind: nothing. A dropped [`Env`] stops the daemon
//! it started, kills one that will not stop, and only then removes its roots.

use crate::harness::{Env, Script, daemon_pids, signal};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_env_stops_its_daemon_and_removes_its_roots() {
    let env = Env::new(Script::new().text("hello")).await;
    let out = env.rb(&["run", "hi"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    let root = env.root().to_path_buf();
    let data = env.data_dir.clone();
    assert_eq!(daemon_pids(&data).len(), 1, "the run starts a daemon");

    drop(env);

    assert!(daemon_pids(&data).is_empty(), "the daemon outlived its Env");
    assert!(!root.exists(), "the roots outlived their Env");
}

/// A stopped process cannot answer `server kill`. The drop kills it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_that_will_not_stop_is_killed_on_drop() {
    let env = Env::new(Script::new().text("hello")).await;
    let daemon = env.serve().await;
    let root = env.root().to_path_buf();
    let data = env.data_dir.clone();
    assert_eq!(daemon_pids(&data).len(), 1);
    signal(&daemon, libc::SIGSTOP);

    drop(env);

    assert!(daemon_pids(&data).is_empty(), "the daemon outlived its Env");
    assert!(!root.exists(), "the roots outlived their Env");
    drop(daemon);
}
