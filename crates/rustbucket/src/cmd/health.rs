//! `rustbucket health`: the checks of the `health` runtime component for a script or
//! a terminal without the UI. It opens a throwaway session in the working
//! directory, asks the component's `run` method (the one `/health` asks),
//! prints the report and deletes the session, so the checks see what a new
//! session there gets and nothing of it stays.
//!
//! Exit status: 0 when no check reported an error, 1 when one did, 2 when the
//! checks could not run.

use crate::cli::HealthArgs;
use anyhow::{Context, Result, anyhow, bail};
use rb_client::client::DaemonClient;
use rb_client::daemon::DaemonPaths;
use rb_engine::config::AppConfig;
use rb_ipc::{ClientKind, ClientRequest, ServerEvent};
use serde_json::{Value, json};
use std::time::Duration;

/// How long a run of the checks may take. A check may start programs.
const RUN_TIMEOUT_MS: u64 = 60_000;

/// How long the daemon may take to answer one request: the run, and a little
/// more.
const REPLY_TIMEOUT: Duration = Duration::from_secs(70);

pub async fn run(
    config: &AppConfig,
    paths: &DaemonPaths,
    args: &HealthArgs,
    add_dirs: Vec<String>,
    plugin_dirs: Vec<String>,
) -> i32 {
    match report(config, paths, args, add_dirs, plugin_dirs).await {
        Ok(result) => {
            let (text, errors, sections) = summary(&result);
            if sections == 0 {
                eprintln!(
                    "rustbucket health: nothing to check named {}",
                    args.name.as_deref().unwrap_or("?")
                );
                return 2;
            }
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "report": result["report"],
                        "counts": result["counts"],
                    }))
                    .unwrap_or_default()
                );
            } else {
                println!("{text}");
            }
            i32::from(errors > 0)
        }
        Err(error) => {
            eprintln!("rustbucket health: {error:#}");
            2
        }
    }
}

/// The text of the report, the number of errors in it and its sections.
fn summary(result: &Value) -> (String, u64, usize) {
    let text = result["text"].as_str().unwrap_or_default().to_string();
    let errors = result["counts"]["error"].as_u64().unwrap_or(0);
    let sections = result["report"]["sections"]
        .as_array()
        .map_or(0, |sections| sections.len());
    (text, errors, sections)
}

async fn report(
    config: &AppConfig,
    paths: &DaemonPaths,
    args: &HealthArgs,
    add_dirs: Vec<String>,
    plugin_dirs: Vec<String>,
) -> Result<Value> {
    crate::run::ensure_daemon(paths, &crate::run::daemon_launcher())
        .await
        .context("cannot start the daemon")?;
    let client = DaemonClient::connect_with(&config.socket_path, "health", ClientKind::Headless)
        .await
        .context("cannot reach the daemon")?;
    let cwd = match &args.cwd {
        Some(path) => std::path::absolute(path)
            .with_context(|| format!("cannot resolve --cwd {}", path.display()))?,
        None => std::env::current_dir().context("no working directory")?,
    };
    let (provider, model) = crate::run::defaults(client.handshake(), config);
    let reply = ask(
        &client,
        ClientRequest::OpenSession {
            resume: None,
            provider,
            model,
            cwd: cwd.to_string_lossy().into_owned(),
            add_dirs,
            plugin_dirs,
            trust_workspace: false,
            grants: Vec::new(),
            session_id: None,
            selection_override: None,
            self_dev: false,
            dangerous: false,
            unlock: false,
        },
    )
    .await?;
    let session_id = reply
        .iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .ok_or_else(|| anyhow!("the daemon did not open a session"))?;
    // A process that is killed cannot close the session it made: the daemon
    // does, when this connection ends.
    let result = async {
        ask(
            &client,
            ClientRequest::CloseSessionOnDisconnect {
                session_id: session_id.clone(),
            },
        )
        .await?;
        let events = ask(
            &client,
            ClientRequest::PluginRequest {
                session_id: Some(session_id.clone()),
                plugin: "health".to_string(),
                method: "run".to_string(),
                params: match &args.name {
                    Some(name) => json!({ "name": name }),
                    None => json!({}),
                },
                id: 1,
                timeout_ms: Some(RUN_TIMEOUT_MS),
            },
        )
        .await?;
        events
            .into_iter()
            .find_map(|event| match event {
                ServerEvent::PluginReply { error: Some(e), .. } => {
                    Some(Err(anyhow!("the health component failed: {e}")))
                }
                ServerEvent::PluginReply { result, .. } => Some(Ok(result)),
                _ => None,
            })
            .unwrap_or_else(|| {
                Err(anyhow!(
                    "the daemon sent no answer: is the `health` component turned off \
                     (rb.opt.health.enabled)?"
                ))
            })
    }
    .await;
    // The session was only for the checks: nothing of it stays on disk.
    if ask(
        &client,
        ClientRequest::DeleteSession {
            session_id: session_id.clone(),
        },
    )
    .await
    .is_err()
    {
        let _ = ask(&client, ClientRequest::CloseSession { session_id }).await;
    }
    result
}

/// One request and its reply. An `Error` in the reply is the request's
/// failure.
async fn ask(client: &DaemonClient, request: ClientRequest) -> Result<Vec<ServerEvent>> {
    let events = tokio::time::timeout(REPLY_TIMEOUT, client.request(request))
        .await
        .map_err(|_| anyhow!("the daemon did not answer"))??;
    for event in &events {
        if let ServerEvent::Error { message, .. } = event {
            bail!("{message}");
        }
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_summary_counts_errors_and_sections() {
        let result = json!({
            "text": "## config\n- OK ran init.lua",
            "counts": { "ok": 1, "info": 0, "warn": 0, "error": 2 },
            "report": { "sections": [{ "name": "config", "items": [] }] },
        });
        let (text, errors, sections) = summary(&result);
        assert!(text.starts_with("## config"));
        assert_eq!((errors, sections), (2, 1));
        assert_eq!(summary(&json!({})), (String::new(), 0, 0));
    }
}
