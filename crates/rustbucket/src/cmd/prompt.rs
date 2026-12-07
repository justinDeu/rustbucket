//! `rustbucket prompt show`: the report of the system prompt (plugins 16.7)
//! for a script, without a terminal UI or a turn. It is `GetPrompt`, sent to
//! the daemon.
//!
//! Without `--session` it opens a session in the working directory, asks for
//! the prompt that session would send, and deletes it, so the report is what
//! a new session there gets and nothing of it stays.

use crate::cli::{PromptAction, PromptShowArgs};
use anyhow::{Context, Result, anyhow, bail};
use rb_agent::session::store::SessionStore;
use rb_client::client::DaemonClient;
use rb_client::daemon::DaemonPaths;
use rb_engine::config::AppConfig;
use rb_ipc::{ClientKind, ClientRequest, ServerEvent};
use rb_schema::prompt::{PromptReport, owner_word};
use std::fmt::Write as _;
use std::time::Duration;

/// How long the daemon may take to answer one request.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);

pub async fn run(
    config: &AppConfig,
    paths: &DaemonPaths,
    action: &PromptAction,
    add_dirs: Vec<String>,
    plugin_dirs: Vec<String>,
) -> Result<()> {
    match action {
        PromptAction::Show(args) => {
            let report = report(config, paths, args, add_dirs, plugin_dirs).await?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", render(&report));
            }
            Ok(())
        }
    }
}

async fn report(
    config: &AppConfig,
    paths: &DaemonPaths,
    args: &PromptShowArgs,
    add_dirs: Vec<String>,
    plugin_dirs: Vec<String>,
) -> Result<PromptReport> {
    if let Some(named) = &args.session {
        // A session that is open lives in a daemon that runs: naming one
        // never starts a daemon.
        if !config.socket_path.exists() {
            bail!("no daemon is running: open the session first");
        }
        let client = connect(config).await?;
        // The id as typed may be the start of one.
        let store = SessionStore::new(config.paths.sessions_dir.clone());
        let session_id = match store.resolve(named).await {
            Ok(entry) => entry.id,
            Err(_) => named.clone(),
        };
        return get_prompt(&client, &session_id, args.agent.clone())
            .await
            .map_err(|e| anyhow!("session {session_id}: {e}"));
    }

    crate::run::ensure_daemon(paths, &crate::run::daemon_launcher())
        .await
        .context("cannot start the daemon")?;
    let client = connect(config).await?;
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
    let report = async {
        ask(
            &client,
            ClientRequest::CloseSessionOnDisconnect {
                session_id: session_id.clone(),
            },
        )
        .await?;
        get_prompt(&client, &session_id, args.agent.clone()).await
    }
    .await;
    // The session was only for the report: nothing of it stays on disk.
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
    report
}

/// No person is at this connection: it is not one of a session's clients.
async fn connect(config: &AppConfig) -> Result<DaemonClient> {
    DaemonClient::connect_with(&config.socket_path, "prompt-show", ClientKind::Headless)
        .await
        .context("cannot reach the daemon")
}

async fn get_prompt(
    client: &DaemonClient,
    session_id: &str,
    agent: Option<String>,
) -> Result<PromptReport> {
    let reply = ask(
        client,
        ClientRequest::GetPrompt {
            session_id: session_id.to_string(),
            agent,
        },
    )
    .await?;
    reply
        .into_iter()
        .find_map(|event| match event {
            ServerEvent::PromptReport { report, .. } => Some(report),
            _ => None,
        })
        .ok_or_else(|| anyhow!("the daemon sent no prompt report"))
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

/// The report as a table: a row per section in the order the prompt has
/// them, then the totals and what did not go as configured.
fn render(report: &PromptReport) -> String {
    let rows: Vec<[String; 4]> = report
        .sections
        .iter()
        .map(|s| {
            let mut owner = owner_word(&s.owner);
            if !s.shadowed.is_empty() {
                let shadowed: Vec<String> = s.shadowed.iter().map(owner_word).collect();
                let _ = write!(owner, " (over {})", shadowed.join(", "));
            }
            let size = match &s.omitted {
                Some(why) => format!("- {why}"),
                None => s.bytes.to_string(),
            };
            [s.id.clone(), owner, s.band.as_str().to_string(), size]
        })
        .collect();
    let header = ["section", "owner", "band", "bytes"].map(str::to_string);
    let widths: Vec<usize> = (0..3)
        .map(|i| {
            std::iter::once(&header)
                .chain(&rows)
                .map(|row| row[i].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut out = String::new();
    if let Some(agent) = &report.agent {
        let _ = writeln!(out, "agent {agent}");
    }
    for row in std::iter::once(&header).chain(&rows) {
        let _ = writeln!(
            out,
            "{:w0$}  {:w1$}  {:w2$}  {}",
            row[0],
            row[1],
            row[2],
            row[3],
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
        );
    }
    let _ = writeln!(
        out,
        "\n{} bytes, about {} tokens (an estimate)",
        report.total_bytes, report.est_tokens
    );
    for conflict in &report.conflicts {
        let _ = writeln!(
            out,
            "conflict on {}: {} (neither applies)",
            conflict.section,
            conflict.owners.join(", ")
        );
    }
    for id in &report.dropped {
        let _ = writeln!(out, "dropped over the total: {id}");
    }
    for patch in &report.agent_patches {
        let _ = writeln!(
            out,
            "agent {} {} patched by {}",
            patch.agent, patch.field, patch.patched_by
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::prompt::{Band, PromptSectionInfo, Shape, SnapshotFrom};
    use rb_schema::registry::{Layer, Origin};

    fn section(id: &str, owner: Origin, band: Band, bytes: u64) -> PromptSectionInfo {
        PromptSectionInfo {
            id: id.to_string(),
            band,
            owner,
            replaced: None,
            shadowed: Vec::new(),
            offered: Vec::new(),
            bytes,
            sha256: String::new(),
            omitted: None,
        }
    }

    #[test]
    fn the_table_lists_each_section_with_its_owner_band_and_size() {
        let plugin = Origin {
            layer: Layer::Plugin,
            plugin: Some("git".into()),
            source: None,
        };
        let mut base = section("core.base", Origin::new(Layer::User), Band::Role, 5);
        base.shadowed = vec![plugin.clone()];
        let mut removed = section("git.rules", plugin, Band::Context, 0);
        removed.omitted = Some("removed by user".into());
        let report = PromptReport {
            agent: None,
            shape: Shape::TopLevel,
            sections: vec![base, removed],
            bands: Vec::new(),
            total_bytes: 5,
            est_tokens: 1,
            conflicts: Vec::new(),
            dropped: Vec::new(),
            agent_patches: Vec::new(),
            snapshot_from: SnapshotFrom::AssembledNow,
            changes: Vec::new(),
            texts: Vec::new(),
        };
        assert_eq!(
            render(&report),
            "section    owner                   band     bytes\n\
             core.base  user (over plugin:git)  role     5\n\
             git.rules  plugin:git              context  - removed by user\n\
             \n5 bytes, about 1 tokens (an estimate)\n"
        );
    }
}
