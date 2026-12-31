use anyhow::{Result, anyhow};
use rb_client::client::DaemonClient;
use rb_client::daemon::{DaemonPaths, cleanup_state, query_daemon_info, read_pid};
use rb_daemon::control::{self, Request, Response};
use rb_daemon::handoff::{Journal, Phase};
use rb_engine::SharedApp;
use rb_engine::config::AppConfig;
use rb_ipc::{ClientKind, ClientRequest, ServerEvent};
use rb_sys::process::is_live;
use std::process::Stdio;
use tokio::process::Command;
use tokio::time::{Duration, sleep};

pub async fn run_server(
    config: AppConfig,
    app: SharedApp,
    build_id: &str,
    swaps: std::sync::Arc<dyn rb_daemon::SwapProcesses>,
) -> Result<()> {
    rb_daemon::serve(config, app, build_id, Some(swaps)).await
}

pub async fn print_daemon_list(paths: &DaemonPaths) -> Result<()> {
    match read_pid(paths).await? {
        Some(pid) if is_live(pid) => {
            println!("running pid={pid} socket={}", paths.socket_path.display());
        }
        Some(pid) => {
            println!("stale pid={pid} socket={}", paths.socket_path.display());
        }
        None => println!("no daemon running"),
    }

    Ok(())
}

/// `rustbucket server reload`: the running daemon builds its Lua VM again from the
/// files on disk. A daemon that is not running has nothing to reload. A file
/// that errs is a diagnostic: each problem prints to stderr with its
/// `file:line`, the new VM runs, and the exit code is 0. Only a VM that
/// cannot be built leaves the daemon on the scripts it has.
pub async fn reload_daemon(paths: &DaemonPaths) -> Result<()> {
    match read_pid(paths).await? {
        Some(pid) if is_live(pid) => {}
        _ => return Err(anyhow!("no daemon running: nothing to reload")),
    }
    let client =
        DaemonClient::connect_with(&paths.socket_path, "rustbucket-server", ClientKind::Client)
            .await?;
    let events = client.request(ClientRequest::ReloadDaemonScripts).await?;
    for event in events {
        match event {
            ServerEvent::DaemonScriptsReloaded { plugins, problems } => {
                for problem in &problems {
                    eprintln!("{problem}");
                }
                let with_problems = if problems.is_empty() {
                    String::new()
                } else {
                    format!(" with {} problem(s)", problems.len())
                };
                let with_service = plugins
                    .iter()
                    .filter(|plugin| plugin.enabled && plugin.halves.daemon)
                    .count();
                println!(
                    "reloaded the daemon scripts{with_problems}: {} plugin(s) enabled, \
                     {with_service} with a service half",
                    plugins.iter().filter(|plugin| plugin.enabled).count()
                );
                return Ok(());
            }
            ServerEvent::Error { message, .. } => return Err(anyhow!("{message}")),
            _ => {}
        }
    }
    Err(anyhow!("the daemon did not answer the reload"))
}

/// The exit code of `rustbucket server status` with no daemon running, as
/// `systemctl status` gives for a unit that is not active.
pub const NOT_RUNNING: i32 = 3;

/// Print the daemon's status. Returns whether a daemon is running.
pub async fn print_daemon_status(paths: &DaemonPaths, build_id: &str) -> Result<bool> {
    let running = match read_pid(paths).await? {
        Some(pid) if is_live(pid) => {
            // A dormant daemon does not accept session IPC. Bound both probes so
            // status remains usable while an activation is awaiting recovery.
            let (info, handoff) = tokio::join!(
                tokio::time::timeout(
                    Duration::from_secs(2),
                    query_daemon_info(&paths.socket_path)
                ),
                query_handoff_status(paths, pid),
            );
            let info = info.ok().flatten();
            print!("running pid={pid} socket={}", paths.socket_path.display());
            if let Some(ref i) = info {
                print!(" version={}", i.version);
                if let Some(turns) = i.active_turns {
                    print!(" active_turns={turns}");
                }
                if let Some(clients) = i.attached_clients {
                    // Subtract the status query's own connection.
                    print!(" clients={}", clients.saturating_sub(1));
                }
            }
            println!(" {handoff}");

            let client_version = build_id;
            if let Some(ref i) = info
                && i.version != client_version
            {
                eprintln!(
                    "WARNING: daemon version ({}) != client version ({client_version}).\n\
                     Run `rustbucket server restart` to switch builds and keep sessions.",
                    i.version
                );
            }
            true
        }
        Some(pid) => {
            println!("stale pid={pid} socket={}", paths.socket_path.display());
            print_recovery_needed(paths).await;
            false
        }
        None => {
            println!("no daemon running");
            print_recovery_needed(paths).await;
            false
        }
    };
    Ok(running)
}

async fn query_handoff_status(paths: &DaemonPaths, pid: u32) -> String {
    let response = tokio::time::timeout(
        Duration::from_secs(2),
        control::call(&paths.socket_path, Request::Status),
    )
    .await;
    match response {
        Ok(Ok(Response::Status(status)))
            if status.pid == pid && status.protocol == rb_ipc::PROTOCOL_VERSION =>
        {
            // A live daemon draining its own next generation is a handoff in
            // progress, not a journal to recover.
            let pending = recovery_generation(paths)
                .await
                .filter(|generation| !(status.draining && *generation > status.generation));
            let state = if status.dormant {
                "dormant"
            } else if status.draining {
                "draining"
            } else if status.fenced {
                "fenced"
            } else if pending.is_some() {
                "pending"
            } else {
                "ready"
            };
            let mut message = format!("handoff={state} generation={}", status.generation);
            if let Some(generation) = pending {
                message.push_str(&format!(" activation-pending generation={generation}; if interrupted, run `rustbucket server handoff recover` in an owner terminal"));
            } else if status.draining {
                if let Some(supervisor) = status.supervisor {
                    message.push_str(&format!(" supervisor={supervisor}"));
                }
            } else if status.dormant || status.fenced {
                message.push_str(
                    "; if no swap is in progress, run `rustbucket server handoff recover`",
                );
            }
            message
        }
        // The daemon handles control requests one at a time: during a drain
        // it does not answer for up to a minute. An unfinished journal then
        // means a handoff in progress far more often than one to recover.
        _ => match unfinished(paths).await {
            Some((generation, phase)) => format!(
                "handoff=in-progress generation={generation} phase={phase:?} (the daemon answers \
                 control requests again after this step; if no `rustbucket server handoff` process runs, \
                 run `rustbucket server handoff recover`)"
            ),
            None => String::from(
                "handoff=unavailable (control inspection unavailable; an older daemon may need restarting)",
            ),
        },
    }
}

// Read the journal directly: opening a Supervisor would acquire a lease and
// create state, which a status query must never do.
async fn recovery_generation(paths: &DaemonPaths) -> Option<u64> {
    unfinished(paths).await.map(|(generation, _)| generation)
}

async fn unfinished(paths: &DaemonPaths) -> Option<(u64, Phase)> {
    let bytes = tokio::fs::read(paths.data_dir.join("handoff/journal.json"))
        .await
        .ok()?;
    let journal: Journal = serde_json::from_slice(&bytes).ok()?;
    (journal.version == 1
        && !matches!(
            journal.phase,
            Phase::Committed | Phase::RolledBack | Phase::Aborted
        ))
    .then_some((journal.generation, journal.phase))
}

async fn print_recovery_needed(paths: &DaemonPaths) {
    if let Some(generation) = recovery_generation(paths).await {
        println!(
            "handoff=unavailable recovery-needed generation={generation}; run `rustbucket server handoff recover` in an owner terminal"
        );
    }
}

/// `auth_killed` says whether the caller already stopped a stale OAuth
/// listener, so the report names it.
pub async fn kill_daemon(paths: &DaemonPaths, force: bool, auth_killed: bool) -> Result<()> {
    let Some(pid) = read_pid(paths).await? else {
        if auth_killed {
            println!("killed auth-login process");
        } else {
            println!("no daemon running");
        }
        return Ok(());
    };

    if !is_live(pid) {
        cleanup_state(paths).await?;
        if auth_killed {
            println!("removed stale daemon state for pid={pid}; killed auth-login process");
        } else {
            println!("removed stale daemon state for pid={pid}");
        }
        return Ok(());
    }

    // A kill severs every attached client and cuts off in-flight turns,
    // so refuse while the daemon is in use unless forced. Older daemons
    // that don't report activity are killed as before.
    if !force && let Some(info) = query_daemon_info(&paths.socket_path).await {
        check_kill_activity(pid, info.active_turns, info.attached_clients)?;
    }

    Command::new("kill")
        .arg(pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await?;

    for _ in 0..50 {
        if !is_live(pid) {
            cleanup_state(paths).await?;
            if auth_killed {
                println!("killed daemon pid={pid}; killed auth-login process");
            } else {
                println!("killed daemon pid={pid}");
            }
            return Ok(());
        }
        sleep(Duration::from_millis(100)).await;
    }

    Err(anyhow!("daemon pid={pid} did not exit after kill"))
}

/// GetVersion counts the connection making the query. Only the other
/// clients would be disconnected by a kill.
fn check_kill_activity(pid: u32, turns: Option<usize>, connections: Option<usize>) -> Result<()> {
    let turns = turns.unwrap_or_default();
    let clients = connections.unwrap_or_default().saturating_sub(1);
    if turns == 0 && clients == 0 {
        return Ok(());
    }
    let reason = if turns == 0 {
        format!(
            "no active turns, but {clients} client(s) still connected. Close attached clients, including idle terminals"
        )
    } else {
        format!(
            "{turns} active turn(s), {clients} other client(s) connected. Finish the turns and close attached clients"
        )
    };
    Err(anyhow!(
        "daemon pid={pid} is busy: {reason}, or run `rustbucket server kill --force`."
    ))
}

#[cfg(test)]
mod tests {
    use super::check_kill_activity;

    #[test]
    fn the_query_is_excluded_and_idle_connections_are_distinct_from_turns() {
        for connections in [None, Some(0), Some(1)] {
            check_kill_activity(123, Some(0), connections).unwrap();
        }
        let idle = check_kill_activity(123, Some(0), Some(2))
            .unwrap_err()
            .to_string();
        assert!(idle.contains("no active turns, but 1 client"), "{idle}");
        let active = check_kill_activity(123, Some(2), Some(1))
            .unwrap_err()
            .to_string();
        assert!(
            active.contains("2 active turn(s), 0 other client"),
            "{active}"
        );
    }
}
