//! `rustbucket ps` and `rustbucket detach`: the sessions that are live in the
//! daemon, with the agents under each and the clients attached to it, and a
//! way to detach a client.
//!
//! Both are clients of a running daemon and start none: with no daemon,
//! nothing is live.

use super::sessions::{age, home_relative, keep_tail};
use crate::cli::{DetachArgs, PsArgs};
use anyhow::{Context, Result, anyhow, bail};
use rb_client::client::DaemonClient;
use rb_engine::config::AppConfig;
use rb_ipc::{ClientInfo, ClientKind, ClientRequest, LiveChild, LiveSession, ServerEvent};
use std::time::Duration;

/// How long the daemon is given to answer.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// The name these commands give the daemon: what a detached client is told.
const NAME: &str = "rustbucket-cli";

pub async fn ps(config: &AppConfig, args: &PsArgs) -> Result<()> {
    let directory = args.dir.as_deref().map(|dir| {
        std::path::absolute(dir)
            .unwrap_or_else(|_| dir.to_path_buf())
            .to_string_lossy()
            .into_owned()
    });
    let sessions = match connect(config).await? {
        Some(client) => live_sessions(&client, directory).await?,
        None => Vec::new(),
    };
    let out = if args.json {
        render_json(&sessions)?
    } else {
        render_table(
            &sessions,
            rb_agent::session::now_unix(),
            std::env::var("HOME").ok(),
        )
    };
    print!("{out}");
    Ok(())
}

pub async fn detach(config: &AppConfig, args: &DetachArgs) -> Result<()> {
    let client = connect(config)
        .await?
        .ok_or_else(|| anyhow!("no daemon is running, so no session is live"))?;
    let live = live_sessions(&client, None).await?;
    let session = pick_session(&live, &args.session)?;
    let target = session
        .clients
        .iter()
        .find(|client| client.id == args.client)
        .ok_or_else(|| {
            anyhow!(
                "session {} has no client {}: `rustbucket ps` lists them",
                short(&session.id),
                args.client
            )
        })?;
    let described = describe_client(target);
    let session_id = session.id.clone();
    let reply = tokio::time::timeout(
        REPLY_TIMEOUT,
        client.request(ClientRequest::DetachClient {
            session_id: session_id.clone(),
            client_id: args.client,
        }),
    )
    .await
    .map_err(|_| anyhow!("the daemon did not answer"))??;
    for event in reply {
        if let ServerEvent::Error { message, .. } = event {
            bail!(message);
        }
    }
    println!("detached {described} from {}", short(&session_id));
    Ok(())
}

/// A client of the running daemon, or `None` when there is no daemon.
async fn connect(config: &AppConfig) -> Result<Option<DaemonClient>> {
    if !config.socket_path.exists() {
        return Ok(None);
    }
    let client = DaemonClient::connect_with(&config.socket_path, NAME, ClientKind::Client)
        .await
        .context("connecting to the daemon")?;
    Ok(Some(client))
}

async fn live_sessions(
    client: &DaemonClient,
    directory: Option<String>,
) -> Result<Vec<LiveSession>> {
    let reply = tokio::time::timeout(
        REPLY_TIMEOUT,
        client.request(ClientRequest::ListLive { directory }),
    )
    .await
    .map_err(|_| anyhow!("the daemon did not answer"))??;
    for event in reply {
        match event {
            ServerEvent::LiveSessions { sessions } => return Ok(sessions),
            ServerEvent::Error { message, .. } => bail!(message),
            _ => {}
        }
    }
    bail!("the daemon sent no list of live sessions")
}

/// The live session `typed` names: its id, or the start of it when only one
/// starts with it.
fn pick_session<'a>(live: &'a [LiveSession], typed: &str) -> Result<&'a LiveSession> {
    if let Some(exact) = live.iter().find(|session| session.id == typed) {
        return Ok(exact);
    }
    let mut starts = live.iter().filter(|session| session.id.starts_with(typed));
    match (starts.next(), starts.next()) {
        (Some(only), None) if !typed.is_empty() => Ok(only),
        (Some(_), Some(_)) => bail!("{typed} starts more than one live session: type more of it"),
        _ => bail!("no live session {typed}: `rustbucket ps` lists them"),
    }
}

fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

fn describe_client(client: &ClientInfo) -> String {
    let name = if client.name.is_empty() {
        kind_name(client.kind)
    } else {
        client.name.as_str()
    };
    match client.pid {
        Some(pid) => format!("{name} (client {}, pid {pid})", client.id),
        None => format!("{name} (client {})", client.id),
    }
}

fn kind_name(kind: ClientKind) -> &'static str {
    match kind {
        ClientKind::Tui => "tui",
        ClientKind::Headless => "headless",
        ClientKind::Client => "client",
    }
}

pub fn render_json(sessions: &[LiveSession]) -> Result<String> {
    Ok(serde_json::to_string_pretty(sessions)? + "\n")
}

/// One block for each live session: its line, then the agents under it and
/// the clients attached to it, indented.
pub fn render_table(sessions: &[LiveSession], now: u64, home: Option<String>) -> String {
    if sessions.is_empty() {
        return "No live sessions.\n".to_string();
    }
    let mut out = String::new();
    for session in sessions {
        let dir = keep_tail(
            &home_relative(
                session.working_dir.as_deref().unwrap_or("-"),
                home.as_deref(),
            ),
            40,
        );
        out.push_str(&format!(
            "{}  {}  {}  {}  {}  {}\n",
            short(&session.id),
            session.mode,
            if session.turn { "turn" } else { "idle" },
            work(session),
            dir,
            rb_agent::session::text::collapse(&session.title, 60),
        ));
        agent_lines(&session.children, &mut out);
        for client in &session.clients {
            out.push_str(&client_line(client, session, now));
        }
    }
    out
}

fn work(session: &LiveSession) -> String {
    let w = &session.work;
    let parts: Vec<String> = [
        (w.agents, "agent"),
        (w.monitors, "monitor"),
        (w.jobs, "job"),
        (w.teams, "team"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, what)| format!("{n} {what}{}", if n == 1 { "" } else { "s" }))
    .collect();
    if parts.is_empty() {
        "no work".to_string()
    } else {
        parts.join(", ")
    }
}

fn agent_lines(children: &[LiveChild], out: &mut String) {
    fn walk(children: &[LiveChild], above: &str, out: &mut String) {
        for child in children {
            let address = if above.is_empty() {
                format!("@{}", child.alias)
            } else {
                format!("{above}{}", child.alias)
            };
            out.push_str(&format!(
                "  agent {address}  {}  {:?}  {}\n",
                child.agent,
                child.status,
                short(&child.id)
            ));
            walk(&child.children, &format!("{address}/"), out);
        }
    }
    walk(children, "", out);
}

fn client_line(client: &ClientInfo, session: &LiveSession, now: u64) -> String {
    let mut parts = vec![
        format!("client {}", client.id),
        kind_name(client.kind).to_string(),
        if client.name.is_empty() {
            "-".to_string()
        } else {
            client.name.clone()
        },
        client
            .pid
            .map_or("pid -".to_string(), |pid| format!("pid {pid}")),
    ];
    if client.owns_input {
        parts.push("input".into());
    }
    if client.return_hold {
        parts.push("return hold".into());
    }
    if client.owner_hold {
        parts.push("holds session".into());
    }
    if let Some(focus) = &client.focus {
        let path = LiveChild::path_of(&session.children, focus).unwrap_or_else(|| short(focus));
        parts.push(format!("focus {path}"));
    }
    parts.push(format!("attached {}", age(now, client.attached_at)));
    format!("  {}\n", parts.join("  "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_ipc::{AgentRunStatus, SessionWork};

    fn client(id: u64, focus: Option<&str>, hold: bool) -> ClientInfo {
        ClientInfo {
            id,
            kind: ClientKind::Tui,
            name: "rustbucket".into(),
            pid: Some(4000 + id as i32),
            instance: None,
            attached_at: 1_000,
            owns_input: id == 7,
            focus: focus.map(str::to_string),
            return_hold: hold,
            owner_hold: false,
        }
    }

    fn session() -> LiveSession {
        LiveSession {
            id: "aaaaaaaa-1111".into(),
            title: "Fix the parser".into(),
            working_dir: Some("/home/me/work".into()),
            mode: "regular".into(),
            turn: true,
            work: SessionWork {
                agents: 1,
                jobs: 2,
                ..SessionWork::default()
            },
            clients: vec![client(7, Some("c2"), false), client(9, None, true)],
            children: vec![LiveChild {
                id: "c1000000-x".into(),
                alias: "scout".into(),
                agent: "explore".into(),
                status: AgentRunStatus::Running,
                depth: 0,
                children: vec![LiveChild {
                    id: "c2".into(),
                    alias: "digger".into(),
                    agent: "explore".into(),
                    status: AgentRunStatus::Succeeded,
                    depth: 1,
                    children: Vec::new(),
                }],
            }],
        }
    }

    #[test]
    fn the_table_lists_the_agents_and_the_clients_under_each_session() {
        let text = render_table(&[session()], 1_120, Some("/home/me".into()));
        assert_eq!(
            text,
            "aaaaaaaa  regular  turn  1 agent, 2 jobs  ~/work  Fix the parser\n\
             \x20 agent @scout  explore  Running  c1000000\n\
             \x20 agent @scout/digger  explore  Succeeded  c2\n\
             \x20 client 7  tui  rustbucket  pid 4007  input  focus @scout/digger  attached 2m ago\n\
             \x20 client 9  tui  rustbucket  pid 4009  return hold  attached 2m ago\n"
        );
        assert_eq!(render_table(&[], 0, None), "No live sessions.\n");
    }

    #[test]
    fn the_json_is_the_list_the_daemon_sent() {
        let text = render_json(&[session()]).unwrap();
        let back: Vec<LiveSession> = serde_json::from_str(&text).unwrap();
        assert_eq!(back, vec![session()]);
    }

    #[test]
    fn a_session_is_picked_by_its_id_or_a_unique_start_of_it() {
        let mut other = session();
        other.id = "aabbbbbb-2222".into();
        let live = [session(), other];
        assert_eq!(
            pick_session(&live, "aaaaaaaa-1111").unwrap().id,
            "aaaaaaaa-1111"
        );
        assert_eq!(pick_session(&live, "aaa").unwrap().id, "aaaaaaaa-1111");
        assert!(pick_session(&live, "aa").is_err(), "two start with it");
        assert!(pick_session(&live, "zz").is_err());
        assert!(pick_session(&live, "").is_err());
    }
}
