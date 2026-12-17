//! `rustbucket run`: a prompt, the turns it starts, no terminal UI.
//!
//! A thin client of the daemon, as the TUI is. It starts the daemon when none
//! runs, opens a session, sends the prompt, follows the turn's events,
//! prints the outcome and returns the exit code. With `--input-format
//! stream-json` the run goes on after the first turn: the host sends more
//! messages, answers to approvals and interrupts on stdin.

/// One line on stderr. A closed stderr (`2>&1 | head -1`) is not an error
/// worth a panic: `eprintln!` panics on EPIPE, and the run's exit code must
/// be one of the documented ones on every path.
macro_rules! stderr_line {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

mod command;
mod control;
mod input;
mod output;
mod schema;
pub(super) mod tracker;

use crate::cli::{InputFormat, OnAsk, OutputFormat, RunArgs};
use command::Outgoing;
use control::Control;
use output::{EXIT_USAGE, event_line, exit_code, synthesized};
use rb_client::client::{DaemonClient, Handshake, Incoming};
use rb_engine::config::AppConfig;
use rb_ipc::stream::{
    Denial, Event, FailureKind, ResultSubtype, SessionEvent, SessionState, TurnResult,
};
use rb_ipc::{
    AskAction, ClientKind, ClientRequest, ContentBlock, ErrorCode, ImageInput, ProviderInfo, Role,
    SelectionOverride, ServerEvent, SessionSummary, TURN_IN_PROGRESS,
};
use std::collections::VecDeque;
use std::io::Write;
use std::time::{Duration, Instant};
use tokio::io::AsyncBufReadExt;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::mpsc;
use tracker::TurnTracker;

/// How long a request the daemon refuses before the turn began may take to
/// answer: such a request has no turn that ends. A turn that failed ends
/// right behind its error.
const REFUSAL_GRACE: Duration = Duration::from_millis(1500);

/// How long to wait before sending a message again that the daemon refused
/// because another turn held the session. The end of that turn, when the run
/// sees it, sends the message at once. The wait covers a turn whose end the
/// run saw before the refusal.
const RETRY_AFTER: Duration = Duration::from_millis(500);

/// How long a cancelled turn may take to wind down.
const CANCEL_GRACE: Duration = Duration::from_secs(10);

/// How long to wait for the daemon to confirm the session is closed. A
/// close stops the session's turn (the daemon gives it up to 10 s) and runs
/// its end hooks before it says so. A run that goes sooner leaves its close
/// running: the daemon's close at the run's disconnect waits for that one.
const CLOSE_WAIT: Duration = Duration::from_secs(15);

/// Run `args` to completion and return the process exit code.
pub async fn execute(
    args: RunArgs,
    config: &AppConfig,
    add_dirs: Vec<String>,
    plugin_dirs: Vec<String>,
) -> i32 {
    let started = Instant::now();

    let on_ask = match resolve_on_ask(&args) {
        Ok(on_ask) => on_ask,
        Err(message) => return usage_error(&message),
    };
    let schema = match args
        .output_schema
        .as_deref()
        .map(schema::OutputSchema::read)
        .transpose()
    {
        Ok(schema) => schema,
        Err(message) => return usage_error(&message),
    };
    let images = match input::read_images(&args.images) {
        Ok(images) => images,
        Err(message) => return usage_error(&message),
    };
    // The prompt: with input on stdin the first message is optional, and
    // stdin is never a prompt source.
    let first = if args.input_format == InputFormat::StreamJson {
        match input::resolve_without_stdin(&args) {
            Ok(prompt) => prompt,
            Err(message) => return usage_error(&message),
        }
    } else {
        match input::resolve(&args).await {
            Ok(prompt) => Some(prompt),
            Err(message) => return usage_error(&message),
        }
    };
    let cwd = match resolve_cwd(args.cwd.as_deref()) {
        Ok(cwd) => cwd,
        Err(message) => return usage_error(&message),
    };

    let mut run = match Run::start(&args, on_ask, config, started, schema).await {
        Ok(run) => run,
        Err(message) => return fail(&args, message),
    };
    let setup = run.open(&args, &cwd, add_dirs, plugin_dirs, config).await;
    if let Err(stop) = setup {
        return run.finish_early(stop).await;
    }
    if let Err(stop) = run.converse(first, images).await {
        return run.finish_early(stop).await;
    }
    run.finish().await
}

/// What a call that would ask does in this run. A run whose host answers
/// asks only when it can: the control lines are its way to.
fn resolve_on_ask(args: &RunArgs) -> Result<OnAsk, String> {
    let streaming_in = args.input_format == InputFormat::StreamJson;
    if streaming_in && args.output_format != OutputFormat::StreamJson {
        return Err("--input-format stream-json needs --output-format stream-json".to_string());
    }
    match args.on_ask {
        Some(OnAsk::Ask) if !streaming_in => {
            Err("--on-ask ask needs --input-format stream-json: nobody else can answer".to_string())
        }
        Some(on_ask) => Ok(on_ask),
        None if streaming_in => Ok(OnAsk::Ask),
        None => Ok(OnAsk::Deny),
    }
}

fn usage_error(message: &str) -> i32 {
    stderr_line!("rustbucket run: {message}");
    EXIT_USAGE
}

/// The run failed before a session existed and before a daemon answered:
/// the result alone, in the format asked for.
fn fail(args: &RunArgs, message: String) -> i32 {
    let result = TurnResult::failed(FailureKind::Internal, message.clone());
    if args.output_format != OutputFormat::Text {
        let event = synthesized(None, 0, result.clone());
        if let Ok(line) = event_line(&event) {
            let _ = writeln!(std::io::stdout(), "{line}");
        }
    }
    stderr_line!("error: {message}");
    exit_code(&result, None)
}

fn resolve_cwd(requested: Option<&std::path::Path>) -> Result<String, String> {
    let dir = match requested {
        Some(path) => std::path::absolute(path)
            .map_err(|err| format!("cannot resolve --cwd {}: {err}", path.display()))?,
        None => std::env::current_dir().map_err(|err| format!("no working directory: {err}"))?,
    };
    if !dir.is_dir() {
        return Err(format!("{} is not a directory", dir.display()));
    }
    Ok(dir.to_string_lossy().into_owned())
}

/// Why the run stopped before or during the turn, apart from the turn's own
/// events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cause {
    Interrupt,
    Terminate,
    Timeout,
    StdoutClosed,
}

/// Setup could not finish.
enum Stop {
    Cause(Cause),
    /// The daemon closed the connection.
    Closed,
    /// A setup step failed. `kind` says why, for the result. `code` is the
    /// daemon's, when it refused with one.
    Failed {
        message: String,
        kind: FailureKind,
        code: Option<ErrorCode>,
    },
}

impl Stop {
    fn failed(message: impl Into<String>) -> Self {
        Stop::Failed {
            message: message.into(),
            kind: FailureKind::Internal,
            code: None,
        }
    }

    /// A mistake of the command line: a name the daemon does not know.
    fn usage(message: impl Into<String>) -> Self {
        Stop::Failed {
            message: message.into(),
            kind: FailureKind::ConfigError,
            code: None,
        }
    }

    fn auth(message: impl Into<String>) -> Self {
        Stop::Failed {
            message: message.into(),
            kind: FailureKind::AuthError,
            code: None,
        }
    }
}

/// The next thing to react to.
enum Wake {
    Incoming(Box<Incoming>),
    Control(Option<Control>),
    Cause(Cause),
    Closed,
    Grace,
}

/// The message or command of a turn the run started, until the stream shows
/// the turn.
struct Pending {
    send: Outgoing,
    /// The daemon refused it because another turn holds the session.
    blocked: bool,
    /// When to send it again.
    retry_at: Option<Instant>,
    /// The daemon said the command started a turn. Its events are next.
    turn_follows: bool,
}

impl Pending {
    fn new(send: Outgoing) -> Self {
        Self {
            send,
            blocked: false,
            retry_at: None,
            turn_follows: false,
        }
    }

    /// A command whose end the run still waits for: the daemon answers it
    /// with `CommandDone`, or with an `Error` that no turn follows.
    fn awaits_command_end(&self) -> bool {
        matches!(self.send, Outgoing::Command { .. }) && !self.turn_follows
    }
}

/// A step of setup's view of one event.
enum Pick<T> {
    Done(T),
    Skip,
}

struct Run {
    client: DaemonClient,
    format: OutputFormat,
    schema: Option<schema::OutputSchema>,
    verbose: bool,
    on_ask: OnAsk,
    timeout: Option<Duration>,
    deadline: Option<Instant>,
    sigint: Signal,
    sigterm: Signal,
    sighup: Signal,
    /// The host's lines on stdin, with `--input-format stream-json`.
    control: Option<mpsc::Receiver<Control>>,
    /// The first reason this client stopped the run, if any.
    cause: Option<Cause>,
    session_id: Option<String>,
    /// The run may close the session: it made it, or it holds its input. A
    /// session another client holds is only detached from.
    owned: bool,
    /// Another client detached the run from its session: it holds none now,
    /// and nothing of it is left to let go of.
    detached: bool,
    provider: Option<String>,
    model: Option<String>,
    /// The `seq` of the last event of the session's stream the run saw.
    last_seq: Option<u64>,
    /// The `init` of the session, held back until setup is done.
    init: Option<SessionEvent>,
    /// Questions the daemon put during setup, held back with the `init` so
    /// the stream starts with it.
    setup_questions: Vec<ServerEvent>,
    /// The result of the last turn that ended, as the run reports it.
    last_result: Option<SessionEvent>,
    /// The run is done: the stream says nothing more.
    quiet: bool,
    stdout_open: bool,
    /// What the command in flight said to the user.
    said: Vec<String>,
    /// The host asked to interrupt what is running, so a command that
    /// ends with an error ended as cancelled.
    interrupted: bool,
}

impl Run {
    async fn start(
        args: &RunArgs,
        on_ask: OnAsk,
        config: &AppConfig,
        started: Instant,
        schema: Option<schema::OutputSchema>,
    ) -> Result<Self, String> {
        let sigint = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
        let sigterm = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
        // A run inside a sandbox or a terminal session gets SIGHUP when it
        // closes. Left to its default it would die on the spot, so it ends
        // the way a SIGTERM does: cancel the turn, close the session.
        let sighup = signal(SignalKind::hangup()).map_err(|e| e.to_string())?;
        let paths = crate::run::daemon_paths(config);
        let launcher = crate::run::daemon_launcher();
        crate::run::ensure_daemon(&paths, &launcher)
            .await
            .map_err(|err| format!("cannot start the daemon: {err:#}"))?;
        let client = crate::run::connect_checked(&paths.socket_path, ClientKind::Headless)
            .await
            .map_err(|err| format!("cannot reach the daemon: {err:#}"))?;
        Ok(Self {
            client,
            format: args.output_format,
            schema,
            verbose: args.verbose,
            on_ask,
            timeout: args.timeout,
            deadline: args.timeout.map(|limit| started + limit),
            sigint,
            sigterm,
            sighup,
            control: (args.input_format == InputFormat::StreamJson).then(read_control),
            cause: None,
            session_id: None,
            owned: false,
            detached: false,
            provider: None,
            model: None,
            last_seq: None,
            init: None,
            setup_questions: Vec::new(),
            last_result: None,
            quiet: false,
            stdout_open: true,
            said: Vec::new(),
            interrupted: false,
        })
    }

    async fn send(&self, request: ClientRequest) {
        if let Err(err) = self.client.send(request).await {
            tracing::warn!(error = %err, "sending a request failed");
        }
    }

    /// Wait for the next thing the daemon sends, a line from the host when
    /// `host` says to listen for them, a signal, the timeout, or `grace` to
    /// pass. A line the run does not listen for yet waits in its channel.
    async fn next(&mut self, grace: Option<Instant>, host: bool) -> Wake {
        let deadline = self.deadline;
        let control = &mut self.control;
        tokio::select! {
            biased;
            _ = self.sigint.recv() => Wake::Cause(Cause::Interrupt),
            _ = self.sigterm.recv() => Wake::Cause(Cause::Terminate),
            _ = self.sighup.recv() => Wake::Cause(Cause::Terminate),
            () = sleep_until(deadline) => {
                self.deadline = None;
                Wake::Cause(Cause::Timeout)
            }
            () = sleep_until(grace) => Wake::Grace,
            line = next_control(control, host) => {
                if line.is_none() {
                    // The host closed stdin: nothing more will come.
                    *control = None;
                }
                Wake::Control(line)
            }
            incoming = self.client.next_message() => match incoming {
                Some(incoming) => Wake::Incoming(Box::new(incoming)),
                None => Wake::Closed,
            },
        }
    }

    /// Send `request`, then wait for the event `pick` accepts. An `Error`
    /// from the daemon fails the step. Events of the session's stream that
    /// arrive meanwhile, the `init` first, are printed.
    async fn call<T>(
        &mut self,
        request: ClientRequest,
        mut pick: impl FnMut(&ServerEvent) -> Pick<T>,
    ) -> Result<T, Stop> {
        self.send(request).await;
        loop {
            match self.next(None, false).await {
                Wake::Incoming(incoming) => match *incoming {
                    Incoming::Session(event) => self.during_setup(event),
                    Incoming::Server(event) => {
                        if let Pick::Done(value) = pick(&event) {
                            return Ok(value);
                        }
                        if matches!(
                            event,
                            ServerEvent::Question { .. } | ServerEvent::QuestionClosed { .. }
                        ) {
                            self.setup_questions.push(event);
                            continue;
                        }
                        match event {
                            ServerEvent::Error { message, code } => {
                                return Err(Stop::Failed {
                                    message,
                                    kind: FailureKind::Internal,
                                    code,
                                });
                            }
                            ServerEvent::HistoryRefused { message, .. } => {
                                return Err(Stop::failed(message));
                            }
                            ServerEvent::Detached { session_id, by } => {
                                return Err(Stop::failed(detached_message(&session_id, &by)));
                            }
                            _ => {}
                        }
                    }
                },
                Wake::Cause(cause) => return Err(Stop::Cause(cause)),
                Wake::Closed => return Err(Stop::Closed),
                // Setup sets no grace and does not listen to the host.
                Wake::Grace | Wake::Control(_) => {}
            }
        }
    }

    /// Resolve provider, model and session, open the session and apply the
    /// run's options.
    async fn open(
        &mut self,
        args: &RunArgs,
        cwd: &str,
        add_dirs: Vec<String>,
        plugin_dirs: Vec<String>,
        config: &AppConfig,
    ) -> Result<(), Stop> {
        if let Some(id) = &args.session_id
            && !looks_like_uuid(id)
        {
            return Err(Stop::usage(format!("--session-id {id:?} is not a UUID")));
        }
        let handshake = self.client.handshake().cloned();
        let providers = self
            .call(ClientRequest::ListProviders, |event| match event {
                ServerEvent::ProviderList { providers, .. } => Pick::Done(providers.clone()),
                _ => Pick::Skip,
            })
            .await?;

        let resume = self.resolve_resume(args, cwd).await?;
        // A session keeps its provider and model. Without a session, the
        // configured defaults apply. The flags win over both.
        let (mut provider, mut model) = match &resume {
            Some(summary) => (summary.provider_name.clone(), summary.model_name.clone()),
            None => crate::run::defaults(handshake.as_ref(), config),
        };
        if provider.is_empty() {
            provider = requested_provider(handshake.as_ref());
        }
        let switched = args.provider.as_ref().is_some_and(|p| *p != provider);
        if let Some(requested) = &args.provider {
            provider = requested.clone();
        }
        if resume.is_some() || args.resume.is_none() || args.provider.is_some() {
            check_provider(&providers, &provider)?;
        }
        if let Some(requested) = &args.model {
            model = requested.clone();
        } else if switched {
            // The old model belongs to the old provider.
            model = self.default_model_of(&provider).await?;
        }
        // A run cannot open a browser flow, so it stops where a terminal UI
        // would sign in.
        if !(resume.is_none() && args.resume.is_some())
            && provider == "openai-chatgpt"
            && crate::run::login_required(handshake.as_ref())
        {
            return Err(Stop::auth(
                "openai-chatgpt is not signed in. Run `rustbucket` once to sign in.",
            ));
        }
        // `--resume ID` for a session `ListSessions` did not show: let the
        // daemon say it does not exist.
        let mut resume_id = resume.map(|s| s.id).or_else(|| args.resume.clone());
        if args.fork {
            // The copy is a session of the run's own. The original is only
            // read, so it may be open in another client.
            let source = resume_id
                .take()
                .ok_or_else(|| Stop::usage("--fork needs --resume or --continue"))?;
            resume_id = Some(self.fork(source).await?);
        } else if let Some(id) = &resume_id {
            self.refuse_in_use(id).await?;
        }
        let (session_id, opened_provider, opened_model) = self
            .call(
                ClientRequest::OpenSession {
                    resume: resume_id.clone(),
                    provider: provider.clone(),
                    model: model.clone(),
                    cwd: cwd.to_string(),
                    add_dirs,
                    plugin_dirs,
                    trust_workspace: args.trust,
                    grants: args.grants.clone(),
                    session_id: args.session_id.clone(),
                    selection_override: (args.provider.is_some() || args.model.is_some()).then(
                        || {
                            Box::new(SelectionOverride {
                                provider: args.provider.clone(),
                                model: args.model.clone(),
                            })
                        },
                    ),
                    self_dev: false,
                    dangerous: args.dangerous,
                    unlock: false,
                },
                |event| match event {
                    ServerEvent::SessionOpened {
                        session_id,
                        provider,
                        model,
                        ..
                    } => Pick::Done((session_id.clone(), provider.clone(), model.clone())),
                    _ => Pick::Skip,
                },
            )
            .await?;
        self.session_id = Some(session_id.clone());
        self.provider = Some(opened_provider.unwrap_or(provider));
        self.model = Some(opened_model.unwrap_or(model));
        if self.provider.as_deref() == Some("openai-chatgpt")
            && crate::run::login_required(handshake.as_ref())
        {
            return Err(Stop::auth(
                "openai-chatgpt is not signed in. Run `rustbucket` once to sign in.",
            ));
        }
        // A new session is the run's own. A resumed one is, once the daemon
        // lets this connection change its options.
        self.owned = resume_id.is_none() || args.fork;

        // Options first: the daemon refuses them to a client that does not
        // own the session, so a refusal leaves the session as it was.
        let on_ask = match self.on_ask {
            OnAsk::Deny => Some(AskAction::Deny),
            OnAsk::Allow => Some(AskAction::Allow),
            // The run answers these itself, or its host does.
            OnAsk::Fail | OnAsk::Ask => None,
        };
        self.call(
            ClientRequest::SetRunOptions {
                session_id: session_id.clone(),
                append_system_prompt: args.append_system_prompt.clone(),
                max_turns: args.max_turns,
                on_ask,
                agent: args.agent.clone(),
                permission_mode: args.permission_mode.clone(),
                child: args.child,
            },
            |event| match event {
                ServerEvent::RunOptionsSet { .. } => Pick::Done(()),
                _ => Pick::Skip,
            },
        )
        .await
        .map_err(|stop| match stop {
            Stop::Failed {
                code: Some(ErrorCode::NotOwner),
                ..
            } => Stop::failed(held_message(&session_id)),
            // A name the daemon does not know is a mistake of the command
            // line.
            Stop::Failed {
                message,
                code: Some(ErrorCode::UnknownAgent | ErrorCode::UnknownPermissionMode),
                ..
            } => Stop::usage(message),
            other => other,
        })?;
        self.owned = true;
        // A run that is killed cannot close its session, and no other client
        // holds it. The daemon closes it with the connection. The request is
        // not waited for: the daemon answers a live session with nothing.
        self.send(ClientRequest::CloseSessionOnDisconnect {
            session_id: session_id.clone(),
        })
        .await;

        // The stream starts here. Setup may have changed what `init` says
        // (the agent, the mode), and the daemon said it again.
        if let Some(init) = self.init.take() {
            // Project code the user has not trusted did not load. The init
            // event lists it for a program. A person reading the terminal
            // gets one line, and the way to load it.
            if let Event::Init(state) = &init.event
                && !state.skipped_project_code.is_empty()
            {
                stderr_line!(
                    "rustbucket run: skipped project code the workspace is not trusted for: {}. \
                     Pass --trust to load it for this run, or run `rustbucket trust` once.",
                    state.skipped_project_code.join(", ")
                );
            }
            self.note_event(init);
        }
        for event in std::mem::take(&mut self.setup_questions) {
            if let Some(request) = self.on_question_event(&event) {
                self.send(request).await;
            }
        }

        Ok(())
    }

    /// Copy the saved session `session_id` into a new one and return the
    /// new id. The daemon names the reason when it will not, for instance
    /// because a turn is running in the original.
    async fn fork(&mut self, session_id: String) -> Result<String, Stop> {
        self.call(
            ClientRequest::ForkSession {
                session_id,
                message_id: None,
                expected_revision: None,
            },
            |event| match event {
                ServerEvent::SessionForked { session_id, .. } => Pick::Done(session_id.clone()),
                _ => Pick::Skip,
            },
        )
        .await
    }

    /// Fail when opening the saved session would take it from another
    /// client, or tear down work the daemon still runs for it. Opening it
    /// again rebuilds its runtime, and the run's close at the end drops its
    /// monitors, async agents and teams. A session that is live and that no
    /// client holds, which a daemon handoff can leave until its owner comes
    /// back, is fine when idle.
    async fn refuse_in_use(&mut self, session_id: &str) -> Result<(), Stop> {
        let (held, busy) = self
            .call(
                ClientRequest::GetSessionStatus {
                    session_id: session_id.to_string(),
                },
                |event| match event {
                    ServerEvent::SessionStatus {
                        held,
                        busy,
                        clients,
                        ..
                    } => Pick::Done((*held || *clients > 0, *busy)),
                    _ => Pick::Skip,
                },
            )
            .await?;
        if held {
            return Err(Stop::failed(held_message(session_id)));
        }
        if busy {
            return Err(Stop::failed(busy_message(session_id)));
        }
        Ok(())
    }

    /// The model a session on `provider` starts with when none is named.
    async fn default_model_of(&mut self, provider: &str) -> Result<String, Stop> {
        let (models, current) = self
            .call(
                ClientRequest::ListModels {
                    provider: Some(provider.to_string()),
                },
                |event| match event {
                    ServerEvent::ModelList {
                        models, current, ..
                    } => Pick::Done((models.clone(), current.clone())),
                    _ => Pick::Skip,
                },
            )
            .await?;
        // Discovery order is not a model preference. A different model
        // might cost more or have different capabilities.
        if !models.contains(&current) {
            return Err(Stop::usage(format!(
                "provider {provider} does not list its default model '{current}'. Pass --model explicitly"
            )));
        }
        Ok(current)
    }

    /// The saved session `--resume` or `--continue` names, as the daemon
    /// lists it.
    async fn resolve_resume(
        &mut self,
        args: &RunArgs,
        cwd: &str,
    ) -> Result<Option<SessionSummary>, Stop> {
        if !args.continue_session && args.resume.is_none() {
            return Ok(None);
        }
        let directory = args.continue_session.then(|| cwd.to_string());
        let sessions = self
            .call(
                ClientRequest::ListSessions {
                    directory,
                    text: None,
                    updated_from: None,
                    updated_to: None,
                },
                |event| match event {
                    ServerEvent::SessionList { sessions } => Pick::Done(sessions.clone()),
                    _ => Pick::Skip,
                },
            )
            .await?;
        match (&args.resume, args.continue_session) {
            (Some(id), _) => {
                rb_client::resolve_resume(sessions, id).map_err(|e| Stop::usage(e.to_string()))
            }
            // A session with no message is what an aborted run leaves
            // behind. The one before it is the one to go on with.
            (None, true) => sessions
                .into_iter()
                .find(|s| s.message_count > 0)
                .map(Some)
                .ok_or_else(|| Stop::failed(format!("no saved session to continue in {cwd}"))),
            (None, false) => Ok(None),
        }
    }

    /// Run the turns: the first message, then the host's, until the input
    /// ends or something stops the run. The result of the last turn is in
    /// `last_result` when it returns. `Err` is a run that had nothing to say
    /// to the model.
    ///
    /// The session is shared: a wake turn (a background job ended, a monitor
    /// fired) can hold it when a message goes out. The daemon refuses the
    /// message then, and the run sends it again once the session is idle. A
    /// turn's events are the run's own only from the echo of its message on,
    /// so what a wake turn ends with is forwarded and answers nothing.
    async fn converse(
        &mut self,
        first: Option<String>,
        mut images: Vec<ImageInput>,
    ) -> Result<(), Stop> {
        let Some(session_id) = self.session_id.clone() else {
            return Ok(());
        };
        let mut queue: VecDeque<String> = first.into_iter().collect();
        // Without input on stdin the first message is the only one.
        let mut input_open = self.control.is_some();
        let mut tracker = TurnTracker::new(&session_id, self.on_ask);
        let mut pending: Option<Pending> = None;
        let mut ran_a_turn = false;
        let mut grace: Option<Instant> = None;
        let mut refused: Option<String> = None;

        loop {
            if !tracker.active() {
                if self.cause.is_some() {
                    break;
                }
                if let Some(text) = queue.pop_front() {
                    // The `--image` files go with the first message only.
                    let mut send =
                        Outgoing::of(text, std::mem::take(&mut images)).map_err(Stop::usage)?;
                    if let Some(schema) = &self.schema
                        && let Outgoing::Message { text, .. } = &mut send
                    {
                        schema.instruct(text);
                    }
                    tracker.begin();
                    self.said.clear();
                    self.interrupted = false;
                    self.send_outgoing(&session_id, &send).await;
                    pending = Some(Pending::new(send));
                    ran_a_turn = true;
                    grace = None;
                    refused = None;
                    continue;
                }
                if !input_open {
                    if ran_a_turn {
                        break;
                    }
                    return Err(Stop::usage(
                        "no prompt: pass it as an argument, with --file, or send a user_message \
                         line on stdin",
                    ));
                }
            }
            let timer = [grace, pending.as_ref().and_then(|p| p.retry_at)]
                .into_iter()
                .flatten()
                .min();
            match self.next(timer, true).await {
                Wake::Incoming(incoming) => match *incoming {
                    Incoming::Session(event) => {
                        let was_active = tracker.active();
                        let idle = matches!(
                            event.event,
                            Event::State {
                                state: SessionState::Idle
                            }
                        );
                        let requests = self.on_session_event(event, &mut tracker);
                        for request in requests {
                            self.send(request).await;
                        }
                        if pending.is_some() && !tracker.sent() {
                            // Its turn has started.
                            pending = None;
                        }
                        if let Some(waiting) = pending.as_mut()
                            && waiting.blocked
                            && idle
                        {
                            // The message has no turn yet, so this idle is
                            // the one of the turn that held the session.
                            waiting.retry_at = Some(Instant::now());
                        }
                        if !self.stdout_open && self.cause.is_none() && tracker.active() {
                            self.stop_turn(Cause::StdoutClosed, &mut tracker, &mut grace)
                                .await;
                        }
                        if was_active && !tracker.active() && tracker.ready {
                            grace = None;
                            if tracker.result.is_none() {
                                self.synthesize_result(Missing::NoResult);
                            } else if self.ends_the_run(&tracker) {
                                // The run was told to end at the first call
                                // that asks. What was queued behind the turn
                                // does not run.
                                input_open = false;
                                queue.clear();
                            }
                        }
                    }
                    // Another client detached this run from its session: the
                    // run is over, and says so.
                    Incoming::Server(ServerEvent::Detached { session_id, by }) => {
                        self.detached = true;
                        self.synthesize_result(Missing::Detached(detached_message(
                            &session_id,
                            &by,
                        )));
                        break;
                    }
                    Incoming::Server(ServerEvent::CommandReply { text, .. }) => {
                        self.said.push(text);
                    }
                    Incoming::Server(ServerEvent::CommandDone { turn, .. })
                        if pending.as_ref().is_some_and(Pending::awaits_command_end) =>
                    {
                        if turn {
                            // The command's turn runs in the slot the
                            // command held: its events come next, and they
                            // end the run's turn as any message's do.
                            if let Some(waiting) = pending.as_mut() {
                                waiting.turn_follows = true;
                            }
                            self.say_aside();
                        } else {
                            pending = None;
                            tracker.abandon();
                            grace = None;
                            refused = None;
                            let said = std::mem::take(&mut self.said).join("\n");
                            self.synthesize_result(Missing::NoTurn(said));
                        }
                    }
                    Incoming::Server(
                        ServerEvent::Error { message, .. }
                        | ServerEvent::HistoryRefused { message, .. },
                    ) if tracker.active() => {
                        if tracker.sent() && message == TURN_IN_PROGRESS {
                            if self.cause.is_some() {
                                // Stopping, and the message never started a
                                // turn: nothing is left to cancel.
                                if let Some(cause) = self.cause {
                                    self.synthesize_result(Missing::Stopped(cause));
                                }
                                break;
                            }
                            // Another turn holds the session. The message
                            // waits for it to end.
                            if let Some(waiting) = pending.as_mut() {
                                waiting.blocked = true;
                                waiting.retry_at = Some(Instant::now() + RETRY_AFTER);
                            }
                        } else if tracker.sent()
                            && pending.as_ref().is_some_and(Pending::awaits_command_end)
                        {
                            // The command failed, was refused or stopped:
                            // no turn will end, so the run need not wait
                            // out the grace a refused message gets.
                            pending = None;
                            tracker.abandon();
                            grace = None;
                            refused = None;
                            self.said.clear();
                            let missing = match self.cause {
                                Some(cause) => Missing::Stopped(cause),
                                None if self.interrupted => Missing::Stopped(Cause::Interrupt),
                                None if is_usage_mistake(&message) => Missing::Usage(message),
                                None => Missing::Refused(message),
                            };
                            self.synthesize_result(missing);
                        } else if tracker.sent() || tracker.resuming() {
                            // The daemon refused the request that would have
                            // started or continued the turn: no turn will end.
                            refused = Some(message);
                            grace.get_or_insert(Instant::now() + REFUSAL_GRACE);
                        } else {
                            tracing::warn!("the daemon refused a request");
                        }
                    }
                    Incoming::Server(event) => {
                        if let Some(request) = self.on_question_event(&event) {
                            self.send(request).await;
                        }
                    }
                },
                Wake::Control(Some(line)) => {
                    self.on_control(
                        line,
                        &mut queue,
                        &mut input_open,
                        &mut pending,
                        &mut tracker,
                    )
                    .await;
                }
                Wake::Control(None) => input_open = false,
                Wake::Cause(cause) => {
                    let blocked = pending.as_ref().is_some_and(|p| p.blocked);
                    if let Some(first) = self.cause {
                        // A second signal means stop waiting. A timeout
                        // that fires while a stop is already under way
                        // changes nothing.
                        if cause != Cause::Timeout {
                            if tracker.active() && tracker.result.is_none() {
                                self.synthesize_result(Missing::Stopped(first));
                            }
                            break;
                        }
                    } else if tracker.active() && !blocked && tracker.result.is_none() {
                        self.stop_turn(cause, &mut tracker, &mut grace).await;
                    } else {
                        // Between turns, with the turn's result in, or with
                        // the message still waiting for the session, there
                        // is no turn of the run's to cancel, and cancelling
                        // would stop one that is not. The run says why it
                        // ends.
                        self.cause = Some(cause);
                        self.synthesize_result(Missing::Stopped(cause));
                        break;
                    }
                }
                Wake::Closed => {
                    self.synthesize_result(Missing::Closed);
                    break;
                }
                Wake::Grace => {
                    let now = Instant::now();
                    if let Some(waiting) = pending.as_mut()
                        && waiting.retry_at.is_some_and(|at| at <= now)
                    {
                        waiting.retry_at = None;
                        let send = waiting.send.clone();
                        self.send_outgoing(&session_id, &send).await;
                        continue;
                    }
                    if grace.is_none_or(|at| at > now) {
                        continue;
                    }
                    // A turn that was told to stop did not, or the daemon
                    // answered a refused request with nothing more.
                    let missing = match (refused.take(), self.cause) {
                        (Some(message), _) => Missing::Refused(message),
                        (None, Some(cause)) => Missing::Stopped(cause),
                        (None, None) => Missing::NoResult,
                    };
                    self.synthesize_result(missing);
                    break;
                }
            }
        }
        // The run is over. What the daemon still sends while the session
        // closes is not part of the stream.
        self.quiet = true;
        Ok(())
    }

    async fn send_outgoing(&self, session_id: &str, send: &Outgoing) {
        self.send(send.request(session_id)).await;
    }

    /// What a command said before its turn started goes to stderr: stdout
    /// carries the turn's answer alone.
    fn say_aside(&mut self) {
        for line in std::mem::take(&mut self.said) {
            stderr_line!("{line}");
        }
    }

    /// The turn that just ended stops the run: `--on-ask fail` ends the run
    /// at the first call that asks, however many messages wait behind it.
    fn ends_the_run(&self, tracker: &TurnTracker) -> bool {
        self.on_ask == OnAsk::Fail
            && tracker
                .result
                .as_ref()
                .is_some_and(|result| result.failure_kind == Some(FailureKind::NeedsInput))
    }

    /// One line from the host.
    async fn on_control(
        &mut self,
        line: Control,
        queue: &mut VecDeque<String>,
        input_open: &mut bool,
        pending: &mut Option<Pending>,
        tracker: &mut TurnTracker,
    ) {
        let Some(session_id) = self.session_id.clone() else {
            return;
        };
        match line {
            Control::UserMessage { text, .. } => queue.push_back(text),
            Control::Answer {
                approval_id,
                decision,
            } => match tracker.answer(approval_id.as_deref(), decision) {
                Ok(Some(request)) => self.send(request).await,
                Ok(None) => {}
                Err(message) => stderr_line!("rustbucket run: ignoring answer: {message}"),
            },
            Control::AnswerQuestion { id, choice, values } => {
                self.send(ClientRequest::Answer { id, choice, values })
                    .await
            }
            Control::Interrupt if !tracker.active() => {}
            Control::Interrupt if pending.as_ref().is_some_and(|p| p.blocked) => {
                // The daemon has not taken the message: another turn holds
                // the session, and a cancel would stop that one. The message
                // is dropped and its turn ends as cancelled.
                *pending = None;
                tracker.abandon();
                self.synthesize_result(Missing::Stopped(Cause::Interrupt));
            }
            Control::Interrupt => match tracker.deny_open("interrupted") {
                // A turn that waits for approval has no running work to
                // cancel: the denial ends it.
                Some(request) => self.send(request).await,
                None => {
                    self.interrupted = true;
                    self.send(ClientRequest::CancelTurn { session_id }).await;
                }
            },
            Control::Shutdown => *input_open = false,
        }
    }

    /// A question the daemon put to the run's user, or one that closed. A
    /// run answers from its policy: with `deny` and `allow` the daemon
    /// gives each question its default, with `fail` the run does, and with
    /// `ask` the host is shown it in the stream and answers it on stdin.
    /// Returns the answer to send.
    fn on_question_event(&mut self, event: &ServerEvent) -> Option<ClientRequest> {
        match event {
            ServerEvent::Question { question } => match self.on_ask {
                OnAsk::Deny | OnAsk::Allow => None,
                OnAsk::Fail => Some(ClientRequest::Answer {
                    id: question.id.clone(),
                    choice: question.default.clone(),
                    values: None,
                }),
                OnAsk::Ask => {
                    self.write_tagged("question", question);
                    None
                }
            },
            ServerEvent::QuestionClosed { id, choice, .. } if self.on_ask == OnAsk::Ask => {
                let closed = serde_json::json!({ "id": id, "choice": choice });
                self.write_tagged("question_closed", &closed);
                None
            }
            _ => None,
        }
    }

    /// Print `value` as one line of the stream, with `type` set to `kind`.
    fn write_tagged(&mut self, kind: &str, value: &impl serde::Serialize) {
        if self.format != OutputFormat::StreamJson || !self.stdout_open || self.quiet {
            return;
        }
        let mut line = match serde_json::to_value(value) {
            Ok(serde_json::Value::Object(map)) => map,
            _ => return,
        };
        line.insert(
            "type".to_string(),
            serde_json::Value::String(kind.to_string()),
        );
        if let Some(session_id) = &self.session_id {
            line.insert(
                "session_id".to_string(),
                serde_json::Value::String(session_id.clone()),
            );
        }
        let json = serde_json::Value::Object(line).to_string();
        self.write_line(&json);
    }

    /// Take note of one event of the session's stream and say which
    /// requests it calls for. Only the run's own turn ends up in
    /// `last_result`: another turn's result is the host's to read.
    fn on_session_event(
        &mut self,
        mut event: SessionEvent,
        tracker: &mut TurnTracker,
    ) -> Vec<ClientRequest> {
        let reaction = tracker.on_event(&event);
        if reaction.ours
            && let Event::Result(result) = &mut event.event
        {
            self.patch(result, &tracker.needs_input);
            if let Some(schema) = &self.schema {
                schema.validate(result);
            }
            tracker.result = Some(result.clone());
            self.last_result = Some(event.clone());
        }
        self.note_event(event);
        reaction.requests
    }

    /// An event of the session's stream while the run sets up. The `init`
    /// waits: the daemon sends it again when an option changes what it says,
    /// and the stream should have one, the last.
    fn during_setup(&mut self, event: SessionEvent) {
        if matches!(event.event, Event::Init(_)) {
            self.last_seq = Some(event.seq);
            self.init = Some(event);
        } else {
            self.note_event(event);
        }
    }

    /// An event of the session's stream the run only passes on.
    fn note_event(&mut self, event: SessionEvent) {
        self.last_seq = Some(event.seq);
        self.forward(&event);
    }

    /// The daemon's account of how the turn ended, with what only this
    /// client knows: why it asked the turn to stop.
    fn patch(&self, result: &mut TurnResult, needs_input: &[Denial]) {
        // A turn that ended some other way before the stop reached it is
        // reported as it ended.
        if result.subtype != ResultSubtype::Cancelled {
            return;
        }
        if let Some(first) = needs_input.first() {
            let message = format!(
                "needs input: {} asked for approval and the run was started with --on-ask fail",
                first.tool
            );
            *result = result.clone().failed_with(FailureKind::NeedsInput, message);
            result
                .permission_denials
                .extend(needs_input.iter().cloned());
            return;
        }
        match self.cause {
            Some(Cause::Timeout) => {
                *result = result
                    .clone()
                    .failed_with(FailureKind::Timeout, self.timeout_message());
            }
            Some(cause) => *result = result.clone().cancelled(cause_message(cause)),
            None => {}
        }
    }

    fn timeout_message(&self) -> String {
        let secs = self.timeout.map_or(0, |limit| limit.as_secs());
        format!("timed out after {secs}s")
    }

    /// Cancel the turn on this client's behalf and give it time to end.
    async fn stop_turn(
        &mut self,
        cause: Cause,
        tracker: &mut TurnTracker,
        grace: &mut Option<Instant>,
    ) {
        self.cause = Some(cause);
        let session_id = self.session_id.clone().unwrap_or_default();
        match tracker.deny_open("the run was stopped") {
            Some(request) => self.send(request).await,
            None => self.send(ClientRequest::CancelTurn { session_id }).await,
        }
        *grace = Some(Instant::now() + CANCEL_GRACE);
    }

    /// Print the event in the format asked for.
    fn forward(&mut self, event: &SessionEvent) {
        // The status snapshot is for a status line. The stream a script reads
        // keeps the events it had before the status existed.
        if matches!(event.event, Event::Status { .. }) {
            return;
        }
        if self.verbose {
            for event in event.to_server_events() {
                note_for_stderr(&event);
            }
        }
        if self.format != OutputFormat::StreamJson || !self.stdout_open || self.quiet {
            return;
        }
        // The result says the turn is over, and ends a run's output.
        if matches!(
            event.event,
            Event::State {
                state: SessionState::Idle | SessionState::Closed
            }
        ) {
            return;
        }
        match event_line(event) {
            Ok(json) => self.write_line(&json),
            Err(err) => tracing::warn!(error = %err, "event did not serialize"),
        }
    }

    fn write_line(&mut self, json: &str) {
        let mut out = std::io::stdout().lock();
        // Flushed per line: a consumer reads events as they happen.
        if writeln!(out, "{json}").and_then(|()| out.flush()).is_err() {
            self.stdout_open = false;
        }
    }

    /// The daemon sent no result for a turn, or the run ended between turns:
    /// the run makes the result, as the same event, so every turn and every
    /// run ends with one.
    fn synthesize_result(&mut self, missing: Missing) {
        let mut result = match missing {
            Missing::Refused(message) => TurnResult::failed(FailureKind::Internal, message),
            Missing::NoTurn(said) => TurnResult::succeeded(said),
            Missing::Usage(message) => TurnResult::failed(FailureKind::ConfigError, message),
            Missing::Detached(message) => TurnResult::failed(FailureKind::Internal, message),
            Missing::Closed => TurnResult::failed(
                FailureKind::Internal,
                "the daemon closed the connection".to_string(),
            ),
            Missing::NoResult => TurnResult::failed(
                FailureKind::Internal,
                "the turn ended without a result".to_string(),
            ),
            Missing::Stopped(Cause::Timeout) => {
                TurnResult::failed(FailureKind::Timeout, self.timeout_message())
            }
            Missing::Stopped(cause) => {
                TurnResult::failed(FailureKind::Internal, cause_message(cause))
                    .cancelled(cause_message(cause))
            }
        };
        result.provider = self.provider.clone();
        result.model = self.model.clone();
        result.resume = self.session_id.clone();
        if let Some(schema) = &self.schema {
            schema.validate(&mut result);
        }
        let event = synthesized(
            self.session_id.as_deref(),
            self.last_seq.map_or(0, |seq| seq + 1),
            result,
        );
        self.note_event(event.clone());
        self.last_result = Some(event);
    }

    /// Let go of the session. A session the run owns is closed, so the
    /// daemon keeps nothing for it. One another client holds is detached
    /// from and left as it is.
    async fn release(&mut self) {
        // Detached: the session is another client's to keep or close. A
        // session the run made for itself closes when its connection ends.
        if self.detached {
            return;
        }
        let Some(session_id) = self.session_id.clone() else {
            return;
        };
        let request = if self.owned {
            ClientRequest::CloseSession { session_id }
        } else {
            ClientRequest::DetachSession { session_id }
        };
        self.send(request).await;
        let wait = Instant::now() + CLOSE_WAIT;
        while let Wake::Incoming(incoming) = self.next(Some(wait), false).await {
            let done = match *incoming {
                Incoming::Session(event) => {
                    let closed = matches!(
                        event.event,
                        Event::State {
                            state: SessionState::Closed
                        }
                    );
                    self.note_event(event);
                    closed
                }
                Incoming::Server(ServerEvent::DetachAcknowledged { .. }) => true,
                Incoming::Server(_) => false,
            };
            if done {
                break;
            }
        }
    }

    /// Setup ended without a turn. Say why and return the exit code.
    async fn finish_early(mut self, stop: Stop) -> i32 {
        if !matches!(stop, Stop::Closed) {
            self.release().await;
        }
        let (result, usage_error) = match stop {
            Stop::Cause(cause) => {
                self.cause = Some(cause);
                self.synthesize_result(Missing::Stopped(cause));
                (None, false)
            }
            Stop::Closed => {
                self.synthesize_result(Missing::Closed);
                (None, false)
            }
            Stop::Failed { message, kind, .. } => {
                let mut result = TurnResult::failed(kind, message);
                result.provider = self.provider.clone();
                result.model = self.model.clone();
                result.resume = self.session_id.clone();
                (Some(result), kind == FailureKind::ConfigError)
            }
        };
        if let Some(result) = result {
            let event = synthesized(
                self.session_id.as_deref(),
                self.last_seq.map_or(0, |seq| seq + 1),
                result,
            );
            self.note_event(event.clone());
            self.last_result = Some(event);
        }
        self.finish_with(usage_error).await
    }

    /// The turns ended. Close the session, print the result, return the code.
    async fn finish(mut self) -> i32 {
        self.release().await;
        self.finish_with(false).await
    }

    async fn finish_with(&mut self, usage_error: bool) -> i32 {
        let result = match &self.last_result {
            Some(SessionEvent {
                event: Event::Result(result),
                ..
            }) => result.clone(),
            _ => TurnResult::failed(FailureKind::Internal, "the run ended without a result"),
        };
        match self.format {
            OutputFormat::Text => {
                // Stdout carries the answer alone. Errors go to stderr.
                if !result.result.is_empty() && (self.schema.is_none() || !result.is_error) {
                    let mut out = std::io::stdout().lock();
                    let _ = out.write_all(result.result.as_bytes());
                    if !result.result.ends_with('\n') {
                        let _ = out.write_all(b"\n");
                    }
                    let _ = out.flush();
                }
            }
            OutputFormat::Json => {
                if let Some(event) = &self.last_result
                    && let Ok(json) = event_line(event)
                {
                    let mut out = std::io::stdout().lock();
                    let _ = writeln!(out, "{json}").and_then(|()| out.flush());
                }
            }
            // The stream carried it.
            OutputFormat::StreamJson => {}
        }
        // Stdout carries the result for a program. The person watching the
        // terminal, or a CI log, gets the reason on stderr as well.
        if let Some(message) = &result.error {
            if usage_error {
                stderr_line!("rustbucket run: {message}");
            } else {
                stderr_line!("error: {message}");
            }
        }
        // A SIGHUP ends as a SIGTERM does, so it carries SIGTERM's code.
        let signal = match self.cause {
            Some(Cause::Terminate) => Some(libc::SIGTERM),
            Some(Cause::Interrupt) => Some(libc::SIGINT),
            _ => None,
        };
        let code = exit_code(&result, signal);
        if code == output::EXIT_TERMINATED || code == output::EXIT_CANCELLED {
            tracing::info!(code, "run cancelled");
        }
        code
    }
}

/// What a run that another client detached says: it is over, and who ended
/// it.
fn detached_message(session_id: &str, by: &rb_ipc::ClientRef) -> String {
    format!(
        "detached from session {session_id} by {}: the run is over",
        by.describe()
    )
}

/// What the daemon did not send.
enum Missing {
    /// The daemon refused the request that would have started the turn.
    Refused(String),
    /// The connection broke.
    Closed,
    /// Another client detached the run from its session.
    Detached(String),
    /// The turn is over and no result came.
    NoResult,
    /// A command ended and started no turn. What it said is the result.
    NoTurn(String),
    /// The daemon refused a command for a mistake of the command line: a
    /// name it does not know.
    Usage(String),
    /// The run was stopped, and the turn did not end in time or there was
    /// none.
    Stopped(Cause),
}

/// The host's lines on stdin, parsed. The channel closes when stdin does.
fn read_control() -> mpsc::Receiver<Control> {
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(async move {
        let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            match control::parse_line(&line) {
                Ok(Some(control)) => {
                    if tx.send(control).await.is_err() {
                        return;
                    }
                }
                Ok(None) => {}
                Err(message) => stderr_line!("rustbucket run: ignoring input: {message}"),
            }
        }
    });
    rx
}

/// The next line from the host, or `None` once stdin closed. Without input
/// on stdin, or when the run does not listen yet, it never comes.
async fn next_control(
    control: &mut Option<mpsc::Receiver<Control>>,
    listen: bool,
) -> Option<Control> {
    match control {
        Some(rx) if listen => rx.recv().await,
        _ => std::future::pending().await,
    }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

/// Whether `text` is a UUID in its usual form, 8-4-4-4-12 hexadecimal digits.
fn looks_like_uuid(text: &str) -> bool {
    text.len() == 36
        && text.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// The daemon's refusal of a command whose name nothing answers to, or that
/// two plugins share.
fn is_usage_mistake(message: &str) -> bool {
    message.starts_with("unknown command: ") || message.contains(" is ambiguous: use ")
}

fn held_message(session_id: &str) -> String {
    format!(
        "session {session_id} is open in another client. Close it there, watch it with \
         `rustbucket attach {session_id}`, name another session with --resume, or run \
         without --resume to start a new one"
    )
}

fn busy_message(session_id: &str) -> String {
    format!(
        "session {session_id} is busy in the daemon: a turn, monitor, agent or team is still \
         running for it. Let it finish, name another session with --resume, or run without \
         --resume to start a new one"
    )
}

fn cause_message(cause: Cause) -> &'static str {
    match cause {
        Cause::Timeout => "timed out",
        Cause::Interrupt => "interrupted",
        Cause::Terminate => "terminated",
        Cause::StdoutClosed => "stdout was closed",
    }
}

/// The provider the daemon asked for at boot. It reports no default when
/// that one is not registered, and the error names it.
fn requested_provider(handshake: Option<&Handshake>) -> String {
    handshake
        .and_then(|h| h.requested_provider.clone())
        .unwrap_or_default()
}

fn check_provider(providers: &[ProviderInfo], name: &str) -> Result<(), Stop> {
    let listed = |registered: bool| {
        let names = providers
            .iter()
            .filter(|p| (p.source != "catalog") == registered)
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>();
        if names.is_empty() {
            "none".to_string()
        } else {
            names.join(", ")
        }
    };
    if name.is_empty() {
        return Err(Stop::usage(format!(
            "the daemon names no default provider. Name one with --provider, or add \
             rb.providers.register(\"<name>\") to init.lua. Registered: {}. Available: {}",
            listed(true),
            listed(false)
        )));
    }
    match providers.iter().find(|p| p.name == name) {
        None => Err(Stop::usage(format!(
            "unknown provider {name}. Registered: {}. Available: {}. Register one with \
             rb.providers.register(\"<name>\") in init.lua",
            listed(true),
            listed(false)
        ))),
        Some(p) if p.source == "catalog" => Err(Stop::usage(format!(
            "provider {name} is not registered. Add rb.providers.register(\"{name}\") to \
             init.lua, or pick a registered one with --provider. Registered: {}",
            listed(true)
        ))),
        Some(_) => Ok(()),
    }
}

/// One stderr line for events a person following a long run wants to see.
fn note_for_stderr(event: &ServerEvent) {
    match event {
        ServerEvent::AssistantMessageFinished { message } if message.role == Role::Assistant => {
            for block in &message.content {
                if let ContentBlock::ToolUse { name, input, .. } = block {
                    stderr_line!("tool: {name} {}", compact(&input.to_string(), 120));
                }
            }
        }
        ServerEvent::ToolDenied { tool, reason, .. } => {
            stderr_line!("denied: {tool}: {}", compact(reason, 120));
        }
        _ => {}
    }
}

fn compact(text: &str, max: usize) -> String {
    let one_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= max {
        return one_line;
    }
    let mut cut: String = one_line.chars().take(max).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Command};
    use clap::Parser;

    fn args(more: &[&str]) -> RunArgs {
        let mut argv = vec!["rustbucket", "run"];
        argv.extend_from_slice(more);
        match Cli::try_parse_from(argv).expect("parses").command {
            Some(Command::Run(run)) => *run,
            other => panic!("expected the run command, got {other:?}"),
        }
    }

    fn provider(name: &str, source: &str) -> ProviderInfo {
        ProviderInfo {
            name: name.to_string(),
            description: String::new(),
            kind: String::new(),
            source: source.to_string(),
            register_env_var: None,
            auth: Default::default(),
        }
    }

    fn message(result: Result<(), Stop>) -> String {
        match result {
            Err(Stop::Failed { message, kind, .. }) => {
                assert_eq!(
                    kind,
                    FailureKind::ConfigError,
                    "a provider mistake is a usage error"
                );
                message
            }
            _ => panic!("expected a usage error"),
        }
    }

    #[test]
    fn a_call_that_asks_is_denied_unless_the_host_can_answer() {
        assert_eq!(resolve_on_ask(&args(&["x"])), Ok(OnAsk::Deny));
        assert_eq!(
            resolve_on_ask(&args(&["--on-ask", "fail", "x"])),
            Ok(OnAsk::Fail)
        );
        let streaming = [
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ];
        assert_eq!(resolve_on_ask(&args(&streaming)), Ok(OnAsk::Ask));
        let mut deny = streaming.to_vec();
        deny.extend(["--on-ask", "deny"]);
        assert_eq!(resolve_on_ask(&args(&deny)), Ok(OnAsk::Deny));
    }

    #[test]
    fn input_on_stdin_needs_stream_output_and_ask_needs_input_on_stdin() {
        let err = resolve_on_ask(&args(&["--input-format", "stream-json", "x"])).unwrap_err();
        assert!(err.contains("--output-format stream-json"), "{err}");
        let err = resolve_on_ask(&args(&["--on-ask", "ask", "x"])).unwrap_err();
        assert!(err.contains("--input-format stream-json"), "{err}");
    }

    #[test]
    fn a_session_id_is_a_uuid_or_it_is_refused() {
        assert!(looks_like_uuid("0b5f3a52-7c1e-4a43-9a58-5d6a4f3b9e11"));
        for bad in [
            "",
            "not-a-uuid",
            "0b5f3a527c1e4a439a585d6a4f3b9e11",
            "0b5f3a52-7c1e-4a43-9a58-5d6a4f3b9e1z",
            "../../etc/passwd",
        ] {
            assert!(!looks_like_uuid(bad), "{bad}");
        }
    }

    #[test]
    fn no_default_and_no_request_says_how_to_name_or_register_one() {
        let providers = [provider("zai-coding", "catalog"), provider("zai", "lua")];
        let text = message(check_provider(&providers, ""));
        assert!(text.contains("names no default provider"), "{text}");
        assert!(text.contains("--provider"), "{text}");
        assert!(text.contains("rb.providers.register("), "{text}");
        assert!(text.contains("Registered: zai."), "{text}");
        assert!(!text.contains("unknown provider ."), "{text}");
    }

    #[test]
    fn an_unregistered_request_is_named_next_to_what_is_registered() {
        // A config that asks for openai-chatgpt while init.lua registers
        // only zai-coding: the daemon reports an empty default and the
        // provider it asked for.
        let providers = [
            provider("openai-chatgpt", "catalog"),
            provider("zai-coding", "lua"),
        ];
        let handshake = Handshake {
            requested_provider: Some("openai-chatgpt".to_string()),
            ..Handshake::default()
        };
        let asked = requested_provider(Some(&handshake));
        assert_eq!(asked, "openai-chatgpt");
        let text = message(check_provider(&providers, &asked));
        assert!(
            text.contains("provider openai-chatgpt is not registered"),
            "{text}"
        );
        assert!(
            text.contains("rb.providers.register(\"openai-chatgpt\")"),
            "{text}"
        );
        assert!(text.contains("Registered: zai-coding"), "{text}");
        assert!(!text.contains("no provider is registered"), "{text}");
    }

    #[test]
    fn a_request_for_a_provider_nobody_lists_is_named_too() {
        let providers = [provider("zai-coding", "lua")];
        let text = message(check_provider(&providers, "zai-codng"));
        assert!(text.contains("unknown provider zai-codng."), "{text}");
        assert!(text.contains("Registered: zai-coding"), "{text}");
    }

    #[test]
    fn a_daemon_that_reports_no_request_leaves_the_name_empty() {
        assert_eq!(requested_provider(None), "");
        assert_eq!(requested_provider(Some(&Handshake::default())), "");
    }

    #[test]
    fn an_unknown_provider_is_named_with_the_way_to_register_one() {
        let providers = [provider("zai", "lua")];
        let text = message(check_provider(&providers, "nope"));
        assert!(text.contains("unknown provider nope."), "{text}");
        assert!(text.contains("Registered: zai."), "{text}");
        assert!(text.contains("rb.providers.register("), "{text}");
    }

    #[test]
    fn an_unregistered_catalog_provider_names_its_registration() {
        let providers = [provider("zai", "catalog")];
        let text = message(check_provider(&providers, "zai"));
        assert!(text.contains("rb.providers.register(\"zai\")"), "{text}");
        assert!(check_provider(&[provider("zai", "lua")], "zai").is_ok());
    }
}
