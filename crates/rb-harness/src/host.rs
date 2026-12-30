//! One harness: the daemon's engine, the TUI linked to it over a socket
//! pair, and the scripted model. The verbs either work the UI as a user
//! would or tell the model what to do next; the cards, approvals, retries
//! and reviews that follow come from the engine.

use crate::socket::{Reply, Request};
use anyhow::{Context, Result, anyhow};
use rb_client::client::DaemonClient;
use rb_engine::SharedApp;
use rb_engine::config::{Paths, Settings};
use rb_providers::fake::{Piece, REVIEW_MODEL, SCRIPTED_MODEL, Script, Verdict, scripted_kinds};
use rb_tui::runtime::harness::{HarnessUi, UI_BUILD, Words};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The provider the harness registers, its only one.
pub const PROVIDER: &str = "harness";

/// The verbs that script the model.
pub const MODEL_VERBS: &[&str] = &[
    "prompt", "say", "think", "tool", "ask", "approve", "retry", "job", "review",
];

/// Every verb, for the error an unknown one gets.
pub const VERBS: &[&str] = &[
    "prompt", "say", "think", "tool", "ask", "approve", "retry", "job", "review", "file", "type",
    "key", "paste", "cmd", "resize", "theme", "wait", "screen", "state", "snapshot", "stop",
];

/// How a harness starts.
#[derive(Clone, Debug)]
pub struct Options {
    /// Where the config, the state and the workspace go.
    pub root: PathBuf,
    pub size: (u16, u16),
    pub theme: Option<String>,
    /// The permission mode the session starts in.
    pub mode: Option<String>,
    /// The checkout whose harness this is, when `start` named none: a verb
    /// from another checkout is refused.
    pub checkout: Option<String>,
}

/// The user's `init.lua` of a harness: the scripted fake as the only
/// provider, for turns and for the auto reviewer, and no network.
const INIT_LUA: &str = r#"
rb.opt.providers = { enabled = false }
rb.providers.setup({
  harness = { kind = "fake", default_model = "fake", models = { "fake", "fake-review" } },
})
rb.opt.models = {
  default = "harness/fake",
  aliases = { small = { model = "harness/fake-small" } },
  registry = { fetch = false },
}
rb.opt.permissions = {
  default_mode = "regular",
  modes = { auto = { reviewer = { provider = "harness", model = "fake-review" } } },
}
"#;

/// The engine, the UI and the script of one harness.
pub struct Host {
    pub ui: HarnessUi,
    pub app: SharedApp,
    pub script: Arc<Script>,
    checkout: Option<String>,
    /// The UI's link to the engine, shared: what it sent and read.
    client: DaemonClient,
    workspace: PathBuf,
    session: String,
    next_call: u64,
    /// The files this verb has the caller write.
    writes: Vec<crate::socket::Write>,
    daemon: tokio::task::JoinHandle<()>,
}

impl Drop for Host {
    fn drop(&mut self) {
        self.daemon.abort();
    }
}

impl Host {
    /// Build the engine and the UI under `options.root`, and open a session
    /// in its workspace.
    pub async fn start(options: &Options) -> Result<Self> {
        let config = options.root.join("config");
        let data = options.root.join("state");
        let workspace = options.root.join("project");
        for dir in [&config, &data, &workspace] {
            std::fs::create_dir_all(dir).with_context(|| dir.display().to_string())?;
        }
        std::fs::write(config.join("init.lua"), INIT_LUA)?;
        let script = Arc::new(Script::default());
        let settings = Settings {
            provider: PROVIDER.into(),
            model: SCRIPTED_MODEL.into(),
            ..Settings::default()
        };
        let app: SharedApp = Arc::new(
            rb_engine::Engine::builder(Paths::new(data, config.clone()), settings)
                .bundled_plugins(rb_engine::plugins::bundled(rb_bundle::FILES))
                .provider_kinds(scripted_kinds(script.clone()))
                .build()?,
        );
        let (ui_end, daemon_end) = tokio::net::UnixStream::pair()?;
        let daemon = {
            let app = app.clone();
            tokio::spawn(async move {
                let _ = rb_daemon::serve_stream(daemon_end, app, UI_BUILD).await;
            })
        };
        let client = DaemonClient::connect_stream(
            ui_end,
            &options.root.join("no-daemon.sock"),
            "rb-harness",
            rb_ipc::ClientKind::Tui,
        )
        .await?;
        let ui = HarnessUi::start(
            rb_bundle::FILES,
            &config,
            options.size,
            Box::new(client.clone()),
            PROVIDER,
            SCRIPTED_MODEL,
            &workspace,
        )
        .await?;
        let session = ui
            .session_id()
            .ok_or_else(|| anyhow!("the daemon opened no session"))?;
        let mut host = Self {
            ui,
            app,
            script,
            checkout: options.checkout.clone(),
            client,
            workspace,
            session,
            next_call: 0,
            writes: Vec::new(),
            daemon,
        };
        if let Some(theme) = &options.theme {
            host.ui_verb("theme", std::slice::from_ref(theme)).await?;
        }
        if let Some(mode) = &options.mode {
            host.ui_verb("cmd", &[format!("/mode {mode}")]).await?;
            host.settle(Duration::from_secs(5), false).await?;
        }
        Ok(host)
    }

    async fn ui_verb(&mut self, verb: &str, words: &[String]) -> Result<()> {
        let mut words = Words::new(words, Default::default());
        self.ui.verb(verb, &mut words).await?;
        Ok(())
    }

    /// Stop the engine's work the way a daemon that shuts down does: turns,
    /// sessions saved, jobs and servers stopped.
    pub async fn shutdown(&self) {
        self.app
            .stop_turns_for_shutdown(Duration::from_secs(2), Duration::from_secs(1))
            .await;
        self.app.save_all_sessions().await;
        self.app.close_all_mcp().await;
        self.app.shutdown_monitors().await;
        self.app.shutdown_jobs().await;
    }

    /// Take one verb and say how it went. A failure is the reply's error:
    /// the harness goes on.
    pub async fn handle(&mut self, request: &Request) -> Reply {
        match self.act(request).await {
            Ok((output, stopped)) => Reply {
                ok: true,
                output,
                error: None,
                stopped,
                writes: std::mem::take(&mut self.writes),
            },
            Err(e) => Reply::error(format!("{e:#}")),
        }
    }

    /// Whether a turn runs: the engine holds its slot, or the UI shows it
    /// at work (a turn an approval resumed runs outside the slot).
    fn turn_running(&self) -> bool {
        self.app.turn_running(&self.session) || self.ui.busy()
    }

    /// Whether the UI has all the engine said: every request it sent was
    /// answered, it took every event it got, and the session's stream sent
    /// nothing past the last event it read.
    async fn caught_up(&mut self) -> Result<bool> {
        // Read before the drain: a reply's events are in the inbox before
        // the reply counts.
        let answered = self.client.unanswered() == 0;
        self.ui.pump().await?;
        let sent = self.app.last_seq(&self.session).await;
        let seen = self.client.last_seq(&self.session);
        let level = match (sent, seen) {
            (None, _) => true,
            (Some(sent), Some(seen)) => seen >= sent,
            // Nothing sent in this epoch yet.
            (Some(sent), None) => sent & 0xffff_ffff == 0,
        };
        Ok(answered && level)
    }

    /// Whether the engine can go no further on its own: the model waits on
    /// the script, a failed request waits out its retry, a card waits on
    /// the user, or no turn runs or waits to.
    fn resting(&self) -> bool {
        self.script.starved()
            || self.script.failed()
            || self.ui.waits_on_user()
            || (!self.app.turn_running(&self.session)
                && !self.ui.busy()
                && self.app.queued_inputs(&self.session).is_empty())
    }

    /// Run the engine and the UI until the UI has caught up and, with
    /// `rest`, the engine rests ([`Self::resting`]). After `limit` a strict
    /// settle fails; any other returns: a tool or a retry runs on.
    pub async fn settle(&mut self, limit: Duration, strict: bool) -> Result<()> {
        self.settle_until(limit, strict, true).await
    }

    async fn settle_until(&mut self, limit: Duration, strict: bool, rest: bool) -> Result<()> {
        let started = Instant::now();
        loop {
            if self.caught_up().await? && (!rest || self.resting()) {
                self.ui.tick().await?;
                return Ok(());
            }
            self.ui.tick().await?;
            if started.elapsed() > limit {
                if strict {
                    return Err(anyhow!(
                        "still busy after {} s: a turn runs and nothing waits on the user",
                        limit.as_secs()
                    ));
                }
                return Ok(());
            }
            // The next event, or a fresh look at the engine's state.
            tokio::select! {
                event = self.ui.next_event() => {
                    if let Some(event) = event {
                        self.ui.deliver(event).await?;
                    }
                }
                () = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
    }

    /// Run the UI until no toast is on screen: each leaves when its time is
    /// up, on the real clock.
    async fn toasts_gone(&mut self, limit: Duration) -> Result<()> {
        let started = Instant::now();
        while self.ui.toasts_up()? {
            if started.elapsed() > limit {
                return Err(anyhow!("a toast is still up after {} s", limit.as_secs()));
            }
            self.ui.pump().await?;
            self.ui.tick().await?;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }

    /// Start a turn for what was just scripted, unless one runs: the user's
    /// message is `prompt`.
    async fn go(&mut self, prompt: Option<String>) -> Result<()> {
        if !self.turn_running() {
            self.script.forget_failure();
            let prompt = prompt.unwrap_or_else(|| "Go on.".into());
            let taken = self.script.taken();
            if self.ui.submit(&prompt).await? {
                return Err(anyhow!("the UI quit"));
            }
            self.turn_begun(taken, Duration::from_secs(10)).await?;
        }
        self.settle(Duration::from_secs(30), false).await
    }

    /// Run until the turn a message started shows: the engine holds the
    /// session's slot, the UI shows it at work, or the model took a request
    /// (`taken` counts those before it).
    async fn turn_begun(&mut self, taken: usize, limit: Duration) -> Result<()> {
        let started = Instant::now();
        while !(self.turn_running() || self.script.taken() > taken) {
            if started.elapsed() > limit {
                return Err(anyhow!(
                    "the message started no turn in {} s",
                    limit.as_secs()
                ));
            }
            tokio::select! {
                event = self.ui.next_event() => {
                    if let Some(event) = event {
                        self.ui.deliver(event).await?;
                    }
                }
                () = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
        Ok(())
    }

    fn call_id(&mut self) -> String {
        self.next_call += 1;
        format!("toolu_harness_{}", self.next_call)
    }

    fn tool(&mut self, name: &str, input: Value) -> Piece {
        Piece::Tool {
            id: self.call_id(),
            name: name.to_string(),
            input,
        }
    }

    async fn act(&mut self, request: &Request) -> Result<(String, bool)> {
        if let Some(asked) = &request.checkout {
            anyhow::ensure!(
                self.checkout.as_ref() == Some(asked),
                "this harness was started {}, not from {asked}: name the one you mean with --name",
                match &self.checkout {
                    Some(own) => format!("from {own}"),
                    None => "with --name".into(),
                }
            );
        }
        let Some((verb, rest)) = request.args.split_first() else {
            return Err(anyhow!("name a verb: one of {}", VERBS.join(", ")));
        };
        let mut words = Words::new(rest, request.files.clone());
        match verb.as_str() {
            "ping" => return Ok(("pong\n".into(), false)),
            "stop" => {
                words.done()?;
                return Ok((String::new(), true));
            }
            "wait" => {
                let max = words.number::<u64>("--max")?.unwrap_or(120_000);
                let toasts = words.flag("--toasts");
                match words.is_empty() {
                    true => {
                        let limit = Duration::from_millis(max);
                        self.settle(limit, true).await?;
                        if toasts {
                            self.toasts_gone(limit).await?;
                        }
                    }
                    false if toasts => {
                        anyhow::bail!("wait --toasts takes no milliseconds")
                    }
                    false => {
                        let ms: u64 = words.positional("")?.parse().context(
                            "wait takes milliseconds, or nothing to run until the engine rests",
                        )?;
                        let until = Instant::now() + Duration::from_millis(ms);
                        while Instant::now() < until {
                            self.ui.pump().await?;
                            self.ui.tick().await?;
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                    }
                }
            }
            "snapshot" => {
                let name = words.text("snapshot needs a file name ending in .svg or .png")?;
                let bytes = self.ui.snapshot(&name)?;
                use base64::Engine as _;
                self.writes.push(crate::socket::Write {
                    path: name,
                    base64: base64::engine::general_purpose::STANDARD.encode(bytes),
                });
            }
            "file" => {
                let path = words.positional("file names a path in the workspace")?;
                let text = words.content("file needs its text, or @file")?;
                let target = self.workspace.join(&path);
                anyhow::ensure!(
                    !Path::new(&path).is_absolute() && !path.split('/').any(|p| p == ".."),
                    "file takes a path inside the workspace"
                );
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&target, text)?;
            }
            verb if MODEL_VERBS.contains(&verb) => self.model_verb(verb, &mut words).await?,
            verb => match self.ui.verb(verb, &mut words).await? {
                Some((out, quit)) => {
                    if quit {
                        return Ok((out, true));
                    }
                    // A key or a command can answer a card or start a turn:
                    // the engine goes on. Typing only waits for the UI's
                    // requests (completions) to be answered.
                    match verb {
                        "key" | "cmd" => self.settle(Duration::from_secs(10), false).await?,
                        "type" | "paste" => {
                            self.settle_until(Duration::from_secs(10), false, false)
                                .await?
                        }
                        _ => {}
                    }
                    return Ok((out, false));
                }
                None => return Err(anyhow!("no verb {verb:?}: one of {}", VERBS.join(", "))),
            },
        }
        words.done()?;
        Ok((String::new(), false))
    }

    async fn model_verb(&mut self, verb: &str, words: &mut Words) -> Result<()> {
        let pause = |words: &mut Words| -> Result<Duration> {
            Ok(if words.flag("--stream") {
                Duration::from_millis(60)
            } else {
                Duration::ZERO
            })
        };
        let prompt = words.value("--prompt")?;
        match verb {
            "prompt" => {
                let text = words.text("prompt needs text")?;
                if self.ui.submit(&text).await? {
                    return Err(anyhow!("the UI quit"));
                }
                self.settle(Duration::from_secs(30), false).await?;
            }
            "say" => {
                let partial = words.flag("--partial");
                let pause = pause(words)?;
                let text = words.text("say needs text")?;
                // Leave the same request waiting between packets so the
                // terminal keeps drawing while a driver controls the timing.
                self.script.push(
                    std::iter::once(Piece::Text { text, pause })
                        .chain((!partial).then_some(Piece::End)),
                );
                self.go(prompt).await?;
            }
            "think" => {
                let pause = pause(words)?;
                let text = words.text("think needs text")?;
                self.script.push([Piece::Thinking { text, pause }]);
                self.go(prompt).await?;
            }
            "tool" => {
                let then = words.value("--then")?;
                let name =
                    words.positional("tool names a tool: tool read_file '{\"path\":\"a.rs\"}'")?;
                let input = json_content(words, "tool")?;
                let mut pieces = vec![self.tool(&name, input)];
                if let Some(text) = then {
                    pieces.extend([
                        Piece::Text {
                            text,
                            pause: Duration::ZERO,
                        },
                        Piece::End,
                    ]);
                }
                self.script.push(pieces);
                self.go(prompt).await?;
            }
            "ask" => {
                let input = json_content(words, "ask")?;
                // The tool's input, or its list of questions alone.
                let input = if input.is_array() {
                    json!({ "questions": input })
                } else {
                    input
                };
                anyhow::ensure!(
                    input["questions"].is_array(),
                    "ask takes the ask tool's input: {{\"questions\": [...]}}"
                );
                let piece = self.tool("ask", input);
                self.script.push([piece]);
                self.go(prompt).await?;
            }
            "approve" => {
                let name =
                    words.positional("approve names a tool: approve edit_file @args.json")?;
                let input = json_content(words, "approve")?;
                let piece = self.tool(&name, input);
                self.script.push([piece]);
                self.go(prompt).await?;
            }
            "retry" => {
                let (status, times, retry_after) = failure(words, "retry")?;
                self.script.push((0..times).map(|_| Piece::Fail {
                    status,
                    retry_after,
                }));
                self.go(prompt).await?;
            }
            "job" => {
                let command = words.text("job needs a command")?;
                let piece = self.tool(
                    "shell",
                    json!({ "command": command, "run_in_background": true }),
                );
                self.script.push([piece]);
                self.go(prompt).await?;
            }
            "review" => {
                let decision = words.positional("review takes allow, deny, defer or fail")?;
                if decision == "fail" {
                    let (status, times, retry_after) = failure(words, "review fail")?;
                    for _ in 0..times {
                        self.script.review_failure(status, retry_after);
                    }
                    return Ok(());
                }
                anyhow::ensure!(
                    matches!(decision.as_str(), "allow" | "deny" | "defer"),
                    "{decision:?} is not allow, deny, defer or fail"
                );
                let reason = words.text("review needs the reviewer's reason")?;
                self.script.verdict(Verdict { decision, reason });
            }
            other => return Err(anyhow!("no verb {other:?}")),
        }
        Ok(())
    }
}

/// A scripted failure's words: `<status|reset> [--times n]
/// [--retry-after s]`.
fn failure(words: &mut Words, verb: &str) -> Result<(Option<u16>, u32, Option<f64>)> {
    let times = words.number::<u32>("--times")?.unwrap_or(1).max(1);
    let retry_after = words.number::<f64>("--retry-after")?;
    anyhow::ensure!(
        retry_after.is_none_or(|secs| Duration::try_from_secs_f64(secs).is_ok()),
        "--retry-after takes a nonnegative number of seconds"
    );
    let status = match words
        .positional(&format!(
            "{verb} takes an HTTP status (429, 529, 503) or reset"
        ))?
        .as_str()
    {
        "reset" => None,
        word => Some(
            word.parse::<u16>()
                .ok()
                .filter(|s| (400..=599).contains(s))
                .ok_or_else(|| {
                    anyhow!("{word:?} is not an HTTP status from 400 to 599 or reset")
                })?,
        ),
    };
    Ok((status, times, retry_after))
}

/// The rest of the words as JSON, or the file `@path` names.
fn json_content(words: &mut Words, verb: &str) -> Result<Value> {
    let text = words.content(&format!("{verb} needs the call's input as JSON, or @file"))?;
    serde_json::from_str(&text).with_context(|| format!("{verb}: the input must be JSON"))
}

/// The reviewer's model, for a test that checks the config.
pub const REVIEWER: &str = REVIEW_MODEL;

#[cfg(test)]
mod tests;
