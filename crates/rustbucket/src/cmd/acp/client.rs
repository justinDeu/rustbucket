//! Invoke a trusted local agent chosen by the user. One stdio transport
//! per command, with a separate stdout answer and stderr progress stream.

use super::{MAX_LINE, error, frame, info, response, valid_id};
use anyhow::{Context, Result, bail, ensure};
use rb_tools::exec::{BoxRead, BoxWrite, ExecPurpose, ProcessSpec, Signal, StdinSpec};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::{BufRead, IsTerminal, Read, Write};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::timeout;

fn read_prompt() -> Result<String> {
    let mut prompt = String::new();
    let stdin = std::io::stdin();
    let mut reader = stdin.lock().take(MAX_LINE as u64 + 1);
    if stdin.is_terminal() {
        write!(std::io::stderr(), "ACP prompt> ")?;
        reader.read_line(&mut prompt)?;
    } else {
        reader.read_to_string(&mut prompt)?;
    }
    ensure!(prompt.len() <= MAX_LINE, "ACP prompt too large");
    ensure!(!prompt.trim().is_empty(), "An ACP prompt cannot be empty");
    Ok(prompt)
}

pub(super) async fn run(data: &Path, command: &[OsString], ask: bool) -> Result<()> {
    ensure!(
        !ask || (std::io::stdin().is_terminal() && std::io::stderr().is_terminal()),
        "--ask requires an interactive terminal"
    );
    let prompt = read_prompt()?;
    let cwd = std::env::current_dir()?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let spec = ProcessSpec::new(&command[0], &cwd, ExecPurpose::Helper)
        .args(command[1..].iter().cloned())
        .stdin(StdinSpec::Piped);
    let mut process = crate::run::production_exec(data)?.spawn(spec).await?;
    let mut stderr = process.take_stderr().context("Missing agent stderr")?;
    // Child diagnostics may carry credentials or terminal escapes.
    let drain =
        tokio::spawn(async move { tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await });
    let mut client = Client {
        writer: process.take_stdin().context("Missing agent stdin")?,
        reader: BufReader::new(process.take_stdout().context("Missing agent stdout")?),
        session: None,
        asking: None,
        ask,
    };
    let result = tokio::select! {
        result = client.converse(&cwd, &prompt) => Some(result),
        _ = interrupt.recv() => None,
        _ = terminate.recv() => None,
    };
    if result.is_none() {
        let _ = timeout(Duration::from_secs(2), client.cancel()).await;
    }
    drop(client);
    // Allow EOF to end the agent, but bound the wait and reap its group
    // even for a peer that ignores the protocol and remains in read().
    let status = match timeout(Duration::from_secs(3), process.wait()).await {
        Ok(status) => status?,
        Err(_) => {
            process.control().signal(Signal::Kill);
            timeout(Duration::from_secs(3), process.wait())
                .await
                .context("ACP process group did not stop")??
        }
    };
    drain.abort();
    result.context("ACP prompt cancelled")??;
    ensure!(status.success(), "ACP agent exited with {status}");
    Ok(())
}

struct Client {
    reader: BufReader<BoxRead>,
    writer: BoxWrite,
    session: Option<String>,
    asking: Option<Value>,
    ask: bool,
}

impl Client {
    async fn send(&mut self, message: Value) -> Result<()> {
        self.writer.write_all(&frame(&message)?).await?;
        self.writer.flush().await?;
        Ok(())
    }

    async fn cancel(&mut self) -> Result<()> {
        if let Some(session) = &self.session {
            self.send(
                json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}),
            )
            .await?;
        }
        if let Some(id) = self.asking.take() {
            self.send(response(&id, cancelled())).await?;
        }
        // Let the peer finish its interrupted request before EOF. Never
        // ask a new question while shutting down. The caller bounds this.
        if self.session.take().is_some() {
            let _ = self.receive(3, "session/prompt").await;
        }
        Ok(())
    }

    async fn converse(&mut self, cwd: &Path, prompt: &str) -> Result<()> {
        let cwd = cwd
            .to_str()
            .context("ACP requires a UTF-8 working directory")?;
        let setup = Duration::from_secs(30);
        let initialized = timeout(
            setup,
            self.call(
                1,
                "initialize",
                json!({
                    "protocolVersion":1, "clientInfo":info(), "clientCapabilities":{}
                }),
            ),
        )
        .await
        .context("Agent did not initialize")??;
        ensure!(
            initialized["protocolVersion"] == 1,
            "Agent cannot speak ACP v1"
        );
        let session = timeout(
            setup,
            self.call(2, "session/new", json!({"cwd":cwd,"mcpServers":[]})),
        )
        .await
        .context("Agent did not open a session")??;
        let id = session["sessionId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("Agent omitted its session id")?;
        self.session = Some(id.to_string());
        let result = self
            .call(
                3,
                "session/prompt",
                json!({
                    "sessionId":id,"prompt":[{"type":"text","text":prompt}]
                }),
            )
            .await?;
        writeln!(std::io::stdout())?;
        self.session = None;
        if initialized["agentCapabilities"]["sessionCapabilities"]["close"].is_object() {
            timeout(
                Duration::from_secs(3),
                self.call(4, "session/close", json!({"sessionId":id})),
            )
            .await
            .context("Agent did not close its session")??;
        }
        let stop = result["stopReason"]
            .as_str()
            .context("Agent omitted stopReason")?;
        match stop {
            "end_turn" => {}
            "cancelled" | "refusal" | "max_turn_requests" | "max_tokens" => {
                bail!("ACP agent stopped with {stop}")
            }
            _ => bail!("Unknown ACP stop reason"),
        }
        Ok(())
    }

    async fn call(&mut self, id: u32, method: &str, params: Value) -> Result<Value> {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        self.receive(id, method).await
    }

    async fn receive(&mut self, id: u32, method: &str) -> Result<Value> {
        let mut bytes = Vec::new();
        loop {
            bytes.clear();
            let size = (&mut self.reader)
                .take(MAX_LINE as u64 + 1)
                .read_until(b'\n', &mut bytes)
                .await?;
            ensure!(size != 0, "Agent closed its connection during {method}");
            ensure!(size <= MAX_LINE, "ACP message is too large");
            let mut message: Value =
                serde_json::from_slice(&bytes).context("Invalid JSON from agent")?;
            ensure!(
                message["jsonrpc"] == "2.0",
                "Invalid JSON-RPC message from agent"
            );
            let Some(peer_method) = message["method"].as_str() else {
                ensure!(message["id"] == id, "Unexpected response id from agent");
                if let Some(err) = message.get("error") {
                    // Peer diagnostics can echo prompts and credentials.
                    bail!(
                        "Agent rejected {method} (JSON-RPC error {})",
                        err["code"].as_i64().unwrap_or(-32603)
                    );
                }
                ensure!(message.get("result").is_some(), "Missing result from agent");
                return Ok(message["result"].take());
            };
            let params = &message["params"];
            let current = self
                .session
                .as_deref()
                .is_some_and(|s| params["sessionId"] == s);
            if let Some(req) = message.get("id") {
                ensure!(valid_id(req), "Invalid request id from agent");
                let reply = match peer_method {
                    "session/request_permission" if current => {
                        self.asking = Some(req.clone());
                        let choice = permission(params, self.ask).await?;
                        self.asking = None;
                        response(req, choice)
                    }
                    "session/request_permission" => response(req, cancelled()),
                    _ => error(req, -32601, "Unsupported client method"),
                };
                self.send(reply).await?;
            } else if current && peer_method == "session/update" {
                display(&params["update"])?;
            }
        }
    }
}

fn visible(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .filter(|c| !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .collect()
}

fn display(update: &Value) -> Result<()> {
    match update["sessionUpdate"].as_str() {
        Some("agent_message_chunk") if update["content"]["type"] == "text" => {
            let value = update["content"]["text"]
                .as_str()
                .context("Expected text in agent_message_chunk")?;
            let mut out = std::io::stdout().lock();
            write!(out, "{}", visible(value))?;
            out.flush()?;
        }
        Some("tool_call" | "tool_call_update") => {
            let name = update["title"]
                .as_str()
                .or_else(|| update["toolCallId"].as_str())
                .unwrap_or("Tool");
            let status = update["status"].as_str().unwrap_or("pending");
            writeln!(std::io::stderr(), "{} ({})", visible(name), visible(status))?;
        }
        _ => {}
    }
    Ok(())
}

fn cancelled() -> Value {
    json!({"outcome":{"outcome":"cancelled"}})
}

fn pick(params: &Value, allow: bool) -> Value {
    let Some(options) = params["options"].as_array() else {
        return cancelled();
    };
    let kind = if allow { "allow_once" } else { "reject_once" };
    for option in options {
        let Some(id) = option["optionId"].as_str() else {
            continue;
        };
        if option["kind"] == kind
            && !id.is_empty()
            && options.iter().filter(|o| o["optionId"] == id).count() == 1
        {
            return json!({"outcome":{"outcome":"selected","optionId":id}});
        }
    }
    cancelled()
}

async fn permission(params: &Value, ask: bool) -> Result<Value> {
    let tool = &params["toolCall"];
    // Serialize the full invocation on one line, escaping control bytes.
    // Never ask for approval on an opaque id alone.
    let detailed = tool["rawInput"].is_object()
        && tool["toolCallId"].as_str().is_some_and(|id| !id.is_empty())
        && tool["title"]
            .as_str()
            .is_some_and(|name| !name.trim().is_empty());
    let allow = if ask && detailed && pick(params, true) != cancelled() {
        writeln!(
            std::io::stderr(),
            "ACP permission request\n{}\nType allow to permit this operation once. Enter denies.",
            visible(&tool.to_string())
        )?;
        let mut lines = super::input(256, true);
        // Abort on a truncated line. Its tail must not answer another call.
        lines
            .recv()
            .await
            .transpose()?
            .is_some_and(|line| line == b"allow\n")
    } else {
        false
    };
    if !allow {
        writeln!(std::io::stderr(), "Denied ACP permission request")?;
    }
    Ok(pick(params, allow))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_ids_are_selected_by_kind_and_remembered_decisions_are_never_used() {
        let params = json!({"options":[
            {"optionId":"deny","kind":"allow_once"},
            {"optionId":"allow","kind":"reject_once"},
            {"optionId":"remember","kind":"allow_always"}
        ]});
        assert_eq!(pick(&params, false)["outcome"]["optionId"], "allow");
        assert_eq!(pick(&params, true)["outcome"]["optionId"], "deny");
        for bad in [
            json!({"options":[{"optionId":"remember","kind":"allow_always"}]}),
            json!({"options":[{"optionId":"a","kind":"allow_once"},{"optionId":"a","kind":"reject_once"}]}),
        ] {
            assert_eq!(pick(&bad, true), cancelled());
            assert_eq!(pick(&bad, false), cancelled());
        }
    }
}
