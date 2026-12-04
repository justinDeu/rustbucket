//! `rustbucket send <session> [--wake] [--kind K] TEXT`: put a note in front of
//! an open session's model from outside, through the daemon's `Inject`
//! request. A script, a CI job or an editor plugin tells a session what
//! happened without typing into it.
//!
//! It never starts a daemon: a session that is not open in one has no next
//! request to carry the note.

use crate::cli::SendArgs;
use anyhow::{Context, Result, anyhow, bail};
use rb_client::client::DaemonClient;
use rb_engine::config::AppConfig;
use rb_ipc::{ClientRequest, ServerEvent};
use rb_schema::hook::{Framing, NoteSpec};
use std::io::Read;
use std::time::Duration;

/// How long `send` waits for the daemon's answer.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn run(config: &AppConfig, args: &SendArgs) -> Result<()> {
    let text = match args.text.as_deref() {
        Some(text) if text != "-" => text.to_string(),
        _ => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .context("reading the note from stdin")?;
            text
        }
    };
    if text.trim().is_empty() {
        bail!("the note is empty");
    }
    // The id as typed may be the start of one.
    let store = config.paths.session_store();
    let session_id = match store.resolve(&args.session).await {
        Ok(entry) => entry.id,
        Err(_) => args.session.clone(),
    };
    if !config.socket_path.exists() {
        bail!("no daemon is running: open the session first");
    }
    let client = DaemonClient::connect_as(&config.socket_path, &args.client)
        .await
        .context("connecting to the daemon")?;
    let note = NoteSpec::new(
        args.key.clone().unwrap_or_else(|| args.kind.clone()),
        text.trim_end(),
    )
    .kind(args.kind.clone());
    let reply = tokio::time::timeout(
        REPLY_TIMEOUT,
        client.request(ClientRequest::Inject {
            session_id: session_id.clone(),
            note,
            wake: args.wake,
            framing: Framing::Reminder,
        }),
    )
    .await
    .map_err(|_| anyhow!("the daemon did not answer"))??;
    for event in reply {
        if let ServerEvent::Error { message, .. } = event {
            bail!(message);
        }
    }
    let short: String = session_id.chars().take(8).collect();
    if args.wake {
        println!("sent to {short}, which wakes when idle");
    } else {
        println!("sent to {short}, for its next request");
    }
    Ok(())
}
