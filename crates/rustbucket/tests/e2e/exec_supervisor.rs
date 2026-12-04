#![cfg(target_os = "linux")]

use rb_tools::exec::{
    Exec, ExecError, ExecOutcome, ExecPurpose, ProcessSpec, Run, RunOptions, Signal,
};
use rb_tools::exec_supervisor::SupervisedLocalBackend;
use std::os::unix::process::ExitStatusExt;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};

fn exec() -> Exec {
    Exec::with_backend(Arc::new(SupervisedLocalBackend::new(env!(
        "CARGO_BIN_EXE_rustbucket"
    ))))
}

fn spec(command: &str) -> ProcessSpec {
    ProcessSpec::new("sh", env!("CARGO_MANIFEST_DIR"), ExecPurpose::Helper).args(["-c", command])
}

#[test]
fn the_internal_supervisor_refuses_to_signal_its_callers_process_group() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rustbucket"))
        .args(["exec-supervisor", "0", "1", "2", "sh", "-c", "exit 0"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("must own its process group"));
}

#[tokio::test]
async fn supervised_exec_reports_the_targets_status_and_spawn_failure() {
    let outcome = exec().capture(spec("exit 23"), None).await.unwrap();
    let ExecOutcome::Completed(capture) = outcome else {
        panic!("target did not complete")
    };
    assert_eq!(capture.exit.code(), Some(23));

    for _ in 0..100 {
        let run = exec()
            .run(
                spec("echo fast"),
                RunOptions {
                    cancel: None,
                    live: None,
                    linger: true,
                },
            )
            .await
            .unwrap();
        let Run::Finished(ExecOutcome::Completed(capture)) = run else {
            panic!("fast command was mistaken for a lingering job")
        };
        assert!(capture.exit.success());
        assert_eq!(capture.stdout.bytes, b"fast\n");
    }

    let error = exec()
        .spawn(ProcessSpec::new(
            "/definitely/not/a/program",
            env!("CARGO_MANIFEST_DIR"),
            ExecPurpose::Helper,
        ))
        .await
        .err()
        .expect("target exec fails");
    assert!(matches!(error, ExecError::Spawn { .. }), "{error}");
}

#[tokio::test]
async fn target_status_is_prompt_while_an_ordinary_child_continues() {
    let run = exec()
        .run(
            spec("sleep 30 >/dev/null 2>&1 & exit 17"),
            RunOptions {
                cancel: None,
                live: None,
                linger: true,
            },
        )
        .await
        .unwrap();
    let Run::Lingering(lingering) = run else {
        panic!("continuing redirected child was not adopted as a job")
    };
    assert_eq!(lingering.exit.code(), Some(17));
    assert!(lingering.handle.control().group_alive());
    lingering.handle.control().signal(Signal::Kill);
    drop(lingering);
}

#[tokio::test]
async fn dropping_a_supervised_handle_kills_its_ordinary_process_group() {
    let mut handle = exec().spawn(spec("sleep 30 & wait")).await.unwrap();
    let pgid = handle.pid().unwrap();
    let control = handle.control();
    assert!(control.group_alive());
    drop(handle.take_stdout());
    drop(handle.take_stderr());
    drop(handle);

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if !control.group_alive() && unsafe { libc::killpg(pgid as libc::pid_t, 0) } == -1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("supervised group survived its owner");
    control.signal(Signal::Kill);
    assert!(!control.group_alive());
}

#[tokio::test(flavor = "current_thread")]
async fn owner_sigkill_kills_the_leader_and_ordinary_grandchild() {
    const OWNER: &str = "RB_EXEC_SUPERVISOR_TEST_OWNER";
    if let Some(path) = std::env::var_os(OWNER) {
        let handle = exec()
            .spawn(spec("sleep 30 & wait"))
            .await
            .expect("owner starts target");
        std::fs::write(path, handle.pid().unwrap().to_string()).unwrap();
        std::future::pending::<()>().await;
        return;
    }

    let dir = rb_testing::TestDir::new();
    let ready = dir.join("pgid");
    let mut owner = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "exec_supervisor::owner_sigkill_kills_the_leader_and_ordinary_grandchild",
            "--nocapture",
        ])
        .env(OWNER, &ready)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pgid = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&ready) {
                break text.parse::<libc::pid_t>().unwrap();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("owner did not start supervised target");

    assert_eq!(
        unsafe { libc::kill(owner.id() as libc::pid_t, libc::SIGKILL) },
        0
    );
    owner.wait().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if unsafe { libc::killpg(pgid, 0) } == -1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("ordinary process group survived owner SIGKILL");
}

#[tokio::test]
async fn term_leaves_the_supervisor_reaping_and_group_kill_reports_sigkill() {
    let mut handle = exec()
        .spawn(spec("trap '' TERM; sleep 30 & echo ready; wait"))
        .await
        .unwrap();
    let pgid = handle.pid().unwrap() as libc::pid_t;
    let control = handle.control();
    let mut stdout = BufReader::new(handle.take_stdout().unwrap());
    let mut ready = String::new();
    tokio::time::timeout(Duration::from_secs(3), stdout.read_line(&mut ready))
        .await
        .expect("target did not become ready")
        .unwrap();
    assert_eq!(ready, "ready\n");

    control.signal(Signal::Term);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(control.group_alive());
    assert!(handle.try_wait().unwrap().is_none());

    control.signal(Signal::Kill);
    let status = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(status) = handle.try_wait().unwrap() {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("group SIGKILL did not complete the handle");
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert_eq!(handle.wait().await.unwrap().signal(), Some(libc::SIGKILL));

    tokio::time::timeout(Duration::from_secs(3), async {
        while control.group_alive() || unsafe { libc::killpg(pgid, 0) } == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("target or ordinary child survived group SIGKILL");
}

#[tokio::test]
async fn supervised_exec_preserves_stdio_timeout_cancel_and_retires_controls() {
    let io = spec("cat; printf err >&2").stdin(rb_tools::exec::StdinSpec::Bytes(b"input".to_vec()));
    let ExecOutcome::Completed(capture) = exec().capture(io, None).await.unwrap() else {
        panic!("stdio command did not complete")
    };
    assert_eq!(capture.stdout.bytes, b"input");
    assert_eq!(capture.stderr.bytes, b"err");

    let timed = exec()
        .capture(
            spec("sleep 30 & wait").timeout(Duration::from_millis(100)),
            None,
        )
        .await
        .unwrap();
    assert!(matches!(timed, ExecOutcome::TimedOut(_)));

    let cancel = tokio_util::sync::CancellationToken::new();
    let firing = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        firing.cancel();
    });
    let cancelled = exec()
        .capture(spec("sleep 30 & wait"), Some(&cancel))
        .await
        .unwrap();
    assert!(matches!(cancelled, ExecOutcome::Cancelled(_)));

    let mut handle = exec().spawn(spec("exit 0")).await.unwrap();
    let control = handle.control();
    assert!(handle.wait().await.unwrap().success());
    tokio::time::timeout(Duration::from_secs(3), async {
        while control.group_alive() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("retained control kept a retired process-group identity live");
    control.signal(Signal::Kill);
}
