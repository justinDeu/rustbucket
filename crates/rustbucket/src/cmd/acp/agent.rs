//! The stdio agent. An editor may run prompts in several sessions at once.
//! Only sessions created over this connection can be addressed by the peer.

use super::mcp::Plugins;
use super::session::Session;
use super::{MAX_LINE, error, frame, info, input, response, valid_id};
use anyhow::{Result, ensure};
use rb_client::client::Incoming;
use rb_client::daemon::DaemonPaths;
use rb_engine::config::AppConfig;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use tokio::sync::mpsc;

const MAX_SESSIONS: usize = 16;

pub(super) type Feed = mpsc::Sender<(String, Option<Incoming>)>;

pub(super) fn emit(message: Value) -> Result<()> {
    let mut output = std::io::stdout().lock();
    output.write_all(&frame(&message)?)?;
    output.flush()?;
    Ok(())
}

pub(super) async fn serve(config: &AppConfig, paths: &DaemonPaths, plugins: Plugins) -> Result<()> {
    let mut lines = input(MAX_LINE, false);
    let (feed, mut events) = mpsc::channel(16);
    let mut agent = Agent {
        config,
        paths,
        plugins,
        feed,
        initialized: false,
        sessions: HashMap::new(),
    };
    loop {
        tokio::select! {
            line = lines.recv() => {
                let Some(line) = line else { break };
                match serde_json::from_slice(&line?) {
                    Ok(value) => agent.handle(value).await?,
                    Err(_) => emit(error(&Value::Null, -32700, "Invalid JSON"))?,
                }
            }
            Some((id, incoming)) = events.recv() => {
                if let Some(session) = agent.sessions.get_mut(&id)
                    && !session.handle(incoming).await? {
                    agent.sessions.remove(&id);
                }
            }
        }
    }
    // Each owned session also has CloseSessionOnDisconnect, so a broken
    // output pipe or a killed adapter releases its turns just like EOF.
    Ok(())
}

struct Agent<'a> {
    config: &'a AppConfig,
    paths: &'a DaemonPaths,
    plugins: Plugins,
    feed: Feed,
    initialized: bool,
    sessions: HashMap<String, Session>,
}

impl Agent<'_> {
    async fn handle(&mut self, value: Value) -> Result<()> {
        let id = &value["id"];
        let invalid = || emit(error(&Value::Null, -32600, "Invalid JSON-RPC request"));
        if value["jsonrpc"] != "2.0" {
            return invalid();
        }
        let Some(method) = value.get("method") else {
            // A reply may arrive after cancellation, or after session/close.
            if let Some(key) = id.as_str() {
                for session in self.sessions.values_mut() {
                    if session.answer(key, &value).await? {
                        break;
                    }
                }
            }
            return Ok(());
        };
        let Some(method) = method.as_str() else {
            return invalid();
        };
        let params = &value["params"];
        let target = params["sessionId"].as_str();
        if value.get("id").is_none() {
            // Notifications never receive responses.
            if method == "session/cancel"
                && let Some(session) = target.and_then(|s| self.sessions.get_mut(s))
            {
                session.cancel().await?;
            }
            return Ok(());
        }
        if !valid_id(id) || self.sessions.values().any(|session| session.busy_with(id)) {
            return invalid();
        }
        if method == "initialize" {
            if self.initialized
                || params["protocolVersion"]
                    .as_u64()
                    .is_none_or(|version| u16::try_from(version).is_err())
            {
                return emit(error(
                    id,
                    -32602,
                    "Expected one initialization with protocolVersion",
                ));
            }
            self.initialized = true;
            return emit(response(
                id,
                json!({
                    "protocolVersion":1, "agentInfo":info(), "authMethods":[],
                    "agentCapabilities":{"sessionCapabilities":{"close":{}}}
                }),
            ));
        }
        if !self.initialized {
            return emit(error(id, -32600, "Initialize the connection first"));
        }
        match method {
            "session/new" => {
                let cwd = match working_directory(params) {
                    Ok(path) => path,
                    Err(e) => return emit(error(id, -32602, &e.to_string())),
                };
                if self.sessions.len() >= MAX_SESSIONS {
                    return emit(error(
                        id,
                        -32603,
                        "Too many open sessions, close an idle session",
                    ));
                }
                let plugins = match self.plugins.select(&params["mcpServers"]) {
                    Ok(plugins) => plugins,
                    Err(e) => return emit(error(id, -32602, &e.to_string())),
                };
                match Session::open(self.config, self.paths, cwd, plugins, self.feed.clone()).await
                {
                    Ok(session) => {
                        let session_id = session.id.clone();
                        self.sessions.insert(session_id.clone(), session);
                        emit(response(id, json!({"sessionId":session_id})))
                    }
                    Err(e) => emit(error(
                        id,
                        -32603,
                        &format!("Could not open RustBucket session: {e}"),
                    )),
                }
            }
            "session/prompt" | "session/close" => {
                let Some(target) = target else {
                    return emit(error(id, -32602, "Missing sessionId"));
                };
                if method == "session/close" {
                    if let Some(mut session) = self.sessions.remove(target) {
                        session.close().await?;
                    }
                    return emit(response(id, json!({})));
                }
                let Some(session) = self.sessions.get_mut(target) else {
                    return emit(error(id, -32002, "Unknown session"));
                };
                match prompt_text(&params["prompt"]) {
                    Ok(text) => session.prompt(id, text).await,
                    Err(e) => emit(error(id, -32602, &e.to_string())),
                }
            }
            _ => emit(error(id, -32601, "Method not supported")),
        }
    }
}

fn working_directory(params: &Value) -> Result<&str> {
    let cwd = params["cwd"].as_str().unwrap_or_default();
    ensure!(
        Path::new(cwd).is_absolute() && Path::new(cwd).is_dir(),
        "cwd must be an existing absolute directory"
    );
    ensure!(
        params["additionalDirectories"].is_null()
            || params["additionalDirectories"]
                .as_array()
                .is_some_and(Vec::is_empty),
        "Additional directories are unsupported"
    );
    ensure!(
        params["systemPrompt"].is_null(),
        "Custom system prompts are unsupported"
    );
    Ok(cwd)
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Content<'a> {
    Text { text: &'a str },
    ResourceLink { name: &'a str, uri: &'a str },
}

fn prompt_text(blocks: &Value) -> Result<String> {
    let mut text = String::new();
    for value in blocks
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("Expected prompt array"))?
    {
        let block = Content::deserialize(value)
            .map_err(|_| anyhow::anyhow!("Expected text or resource_link with name and uri"))?;
        match block {
            Content::Text { text: part } => text.push_str(part),
            // A link is a reference, never an instruction to dereference a
            // URI, read a local file, or add a directory to the workspace.
            Content::ResourceLink { name, uri } => {
                ensure!(
                    !name.is_empty() && url::Url::parse(uri).is_ok(),
                    "Invalid resource link"
                );
                text.push_str(&format!("\n[Resource: {name} <{uri}>]\n"));
            }
        }
    }
    ensure!(!text.trim().is_empty(), "Empty prompt");
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompts_keep_text_and_references_in_order_and_refuse_unadvertised_blocks() {
        let prompt = json!([
            {"type":"text","text":"Read "},{"type":"text","text":"this"},
            {"type":"resource_link","name":"book","uri":"file:///book"},
            {"type":"text","text":"first"}
        ]);
        assert_eq!(
            prompt_text(&prompt).unwrap(),
            "Read this\n[Resource: book <file:///book>]\nfirst"
        );
        for invalid in [
            json!([]),
            json!([{"type":"image"}]),
            json!([{"type":"resource_link","name":"x"}]),
        ] {
            assert!(prompt_text(&invalid).is_err());
        }
    }

    #[test]
    fn a_client_cannot_add_programs_or_instructions_to_a_workspace() {
        for invalid in [
            json!({"cwd":"."}),
            json!({"cwd":"/","additionalDirectories":["/tmp"]}),
            json!({"cwd":"/","systemPrompt":{"mode":"override"}}),
        ] {
            assert!(working_directory(&invalid).is_err());
        }
        assert!(
            Plugins::default()
                .select(&json!([{"name":"x","command":"/bin/sh","args":[],"env":[]}]))
                .is_err()
        );
    }
}
