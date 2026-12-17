use clap::{Args, Parser, Subcommand, ValueEnum};
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Parser)]
#[command(name = "rustbucket")]
#[command(about = "Daemon-first agentic coding harness scaffold")]
// The build identity the daemon handshake compares, so `--version` tells
// whether a running daemon is this build.
#[command(version = crate::version::BUILD_VERSION)]
pub struct Cli {
    /// Resume by ID or exact session name. Omit the value to choose in this directory.
    #[arg(long, value_name = "ID_OR_NAME", num_args = 0..=1, default_missing_value = "", hide_default_value = true)]
    pub resume: Option<String>,

    /// Add a directory to the session's workspace, with read and write
    /// access for the file tools. Repeatable.
    #[arg(long = "add-dir", value_name = "PATH")]
    pub add_dir: Vec<std::path::PathBuf>,

    /// Load the plugin in this directory for the session, as a plugin of the
    /// session origin: enabled by the flag, with no trust record needed. The
    /// directory holds `plugin.json` and the plugin's files. Repeatable.
    #[arg(long = "plugin-dir", value_name = "PATH")]
    pub plugin_dir: Vec<std::path::PathBuf>,

    /// Give the session self-dev rights: its agent may build Rustbucket in
    /// this workspace and move the daemon onto the binary with
    /// `selfdev_reload`. With `--resume`, the resumed session gets them.
    /// Refused inside the daemon's own tools.
    #[arg(long = "self-dev")]
    pub self_dev: bool,

    /// Start the session in the dangerous permission mode: nothing asks
    /// first, except what your own deny and ask rules and hooks stop. With
    /// `--resume` the resumed session starts in it too. Only this flag, or a
    /// `default_mode` in your own config, makes the mode exist.
    #[arg(long)]
    pub dangerous: bool,

    /// The view a client of another build saved before it started this one
    /// in its place, after an update. Not for people.
    #[arg(long = "resume-view", value_name = "FILE", hide = true)]
    pub resume_view: Option<std::path::PathBuf>,

    /// Verify support for reattaching a live TUI before replacing a client.
    #[cfg(feature = "tui")]
    #[arg(long, hide = true)]
    pub restart_probe: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Preview UI Lua changes live in an isolated, read-only terminal.
    UiPreview {
        /// Use the built-in demo conversation (the default).
        #[arg(long, conflicts_with = "session")]
        demo: bool,
        /// Preview a saved conversation snapshot, by ID or unique prefix.
        /// Never attaches to or modifies the running session.
        #[arg(long, value_name = "SESSION_ID")]
        session: Option<String>,
        /// Trusted UI config directory; defaults to RUSTBUCKET_CONFIG_DIR.
        #[arg(long, value_name = "PATH")]
        config_dir: Option<PathBuf>,
    },
    /// Inspect an isolated TUI fixture over bounded JSON lines on stdio.
    /// Never connects to the user's daemon. Config is trusted local code.
    #[command(hide = true)]
    UiInspect {
        /// Snapshot a trusted config directory (never inferred from the environment).
        #[arg(long, value_name = "PATH")]
        config_dir: Option<PathBuf>,
        #[arg(long, default_value_t = 100)]
        width: u16,
        #[arg(long, default_value_t = 30)]
        height: u16,
    },
    /// Start or manage the local daemon.
    Server {
        #[command(subcommand)]
        action: Option<ServerAction>,
    },
    /// Update rustbucket from its release channel and move the running
    /// daemon onto the new binary, sessions kept.
    Update(UpdateArgs),
    /// Attach a TUI to a session that is currently in memory on the
    /// daemon. Differs from `--resume`, which loads a saved session
    /// from disk into a new in-memory run.
    Attach {
        /// Session ID to attach to. The session must already be open
        /// (i.e. someone else has it loaded). Use `rustbucket --resume` if you
        /// want to load a saved session from disk instead.
        session_id: String,
        /// Replay retained events after this daemon-provided protocol cursor.
        /// Starts with an empty view, not full history; falls back to a snapshot
        /// if the cursor is unavailable. Without this flag, request a snapshot.
        #[arg(long)]
        from_seq: Option<u64>,
    },
    /// List and delete saved sessions.
    Sessions {
        #[command(subcommand)]
        action: SessionsAction,
    },
    /// List the sessions that are live in the daemon: each with the agents
    /// it started and the clients attached to it. Starts no daemon.
    Ps(PsArgs),
    /// Detach a client from a live session, by the id `rustbucket ps`
    /// shows. The client is told who detached it. A session nothing else
    /// holds ends with its last client.
    Detach(DetachArgs),
    /// Run one prompt to completion without a terminal UI, then exit.
    /// A tool call that would ask for approval is denied unless --on-ask says
    /// otherwise.
    Run(Box<RunArgs>),
    /// Put a note in front of an open session's model: it goes with the
    /// session's next request, marked as coming from this client. With
    /// --wake an idle session starts a turn for it, which needs the client's
    /// name in `rb.opt.inject.wake_clients`.
    Send(SendArgs),
    /// Trust a workspace's project code, list what you trusted, or take the
    /// trust back. Project code is the `.rustbucket/init.lua`, the plugins under
    /// `.rustbucket/plugins/`, MCP servers and the prompt files of a repository. It runs with your rights, so it waits
    /// for you. A changed file asks again.
    Trust(TrustArgs),
    /// Print the docs that ship in the binary. With no topic, list the
    /// topics, where your config directory is and where the daemon writes
    /// the Lua API stubs. A topic is a runtime component (`ui`,
    /// `permissions`) or a bundled plugin (`git`). A path under `runtime/` or
    /// `plugins/` prints that shipped file, or lists a directory's files.
    Doc(DocArgs),
    /// Work with plugins.
    Plugin {
        #[command(subcommand)]
        action: PluginAction,
    },
    /// Write the LuaCATS type stubs now, to --out. The daemon keeps the ones in
    /// the cache dir current by itself: this is for `just types` and CI.
    #[command(hide = true)]
    Types(TypesArgs),
    /// Show the system prompt: each section with its owner, band and size.
    #[command(hide = true)]
    Prompt {
        #[command(subcommand)]
        action: PromptAction,
    },
    /// Check the config, the plugins, the providers and the type stubs, as
    /// Neovim's :checkhealth does. Opens a session in the working directory,
    /// runs the checks of the runtime and of every plugin that ships one, and
    /// closes it. Prints the report and exits 1 when a check reports an error.
    Health(HealthArgs),
    /// Speak Agent Client Protocol over stdio. By default serve the local
    /// daemon to an editor. Use `acp client` to prompt another agent.
    Acp {
        /// Permit a matching stdio server from this trusted plugin.
        /// Repeat for each plugin. Use an absolute path outside projects.
        #[arg(long, value_name = "DIR")]
        mcp_plugin: Vec<PathBuf>,
        #[command(subcommand)]
        action: Option<AcpAction>,
    },
    /// MCP: serve a session's tools to an MCP client.
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
    #[command(name = "exec-supervisor", hide = true)]
    ExecSupervisor {
        lease_fd: i32,
        setup_fd: i32,
        status_fd: i32,
        program: OsString,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Convert the web page on stdin to Markdown or text on stdout. The
    /// daemon starts this to run the page converter under hard memory and CPU
    /// limits. Not for people.
    #[command(name = "convert-html", hide = true)]
    ConvertHtml {
        #[arg(value_parser = parse_convert_to)]
        to: rb_tools::web_fetch::ConvertTo,
    },
    /// Convert the image on stdin to what a provider takes, under hard
    /// memory and CPU limits: the longest side in pixels and the byte target
    /// are the arguments, and stdout is one line that says what was made and
    /// then the bytes. The daemon starts this for every image it takes in.
    /// Not for people.
    #[command(name = "convert-image", hide = true)]
    ConvertImage { max_edge: u32, max_bytes: u64 },
    /// A small stdio MCP server for the end-to-end tests, which start it as
    /// a server of their own. Not for people.
    #[command(name = "mcp-test-server", hide = true)]
    McpTestServer,
}

#[derive(Debug, Clone, Subcommand)]
pub enum AcpAction {
    /// Read a prompt from stdin and stream a trusted local agent's answer.
    /// A terminal reads one line. A pipe reads up to EOF. The agent runs
    /// with your OS privileges. Put its command after --.
    Client {
        /// Offer one-time permissions interactively. By default deny all.
        #[arg(long)]
        ask: bool,
        #[arg(last = true, required = true, num_args = 1.., value_name = "COMMAND")]
        command: Vec<OsString>,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum McpAction {
    /// Serve a session's tools to an MCP client over stdio, for the client
    /// to launch: `{"command": "rustbucket", "args": ["mcp", "serve", "--session",
    /// "<id>"]}`. Every call runs through the session's permission policy and
    /// hooks. A call that asks is shown to the clients attached to the
    /// session, as an approval, and the call waits for the answer. With no
    /// client attached it is denied, and the reason is the call's result.
    Serve(McpServeArgs),
}

#[derive(Clone, Debug, Args)]
pub struct McpServeArgs {
    /// The open session whose tools, permission mode and hooks apply: its id,
    /// or the start of it. Without one, a headless session is opened for the
    /// working directory, denies every call that would ask, and is closed
    /// when the client goes away.
    #[arg(long, value_name = "SESSION_ID")]
    pub session: Option<String>,

    /// Working directory of the headless session. Defaults to the current
    /// one.
    #[arg(long, value_name = "PATH", conflicts_with = "session")]
    pub cwd: Option<PathBuf>,

    /// Permission mode of the headless session, such as plan or regular.
    #[arg(long, value_name = "MODE", conflicts_with = "session")]
    pub permission_mode: Option<String>,
}

#[derive(Clone, Debug, Subcommand)]
pub enum PromptAction {
    /// Print the report of the system prompt: the sections in the order the
    /// prompt has them, with owner, band and bytes, then the total. Without
    /// --session it is the prompt a new session in the working directory
    /// gets, from a session opened for it and deleted again.
    Show(PromptShowArgs),
}

#[derive(Clone, Debug, Args)]
pub struct HealthArgs {
    /// Run only `core`, or the checks of this component or plugin.
    pub name: Option<String>,

    /// Working directory of the session opened for the checks. Defaults to
    /// the current one.
    #[arg(long, value_name = "PATH")]
    pub cwd: Option<PathBuf>,

    /// Print the report as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Args)]
pub struct PromptShowArgs {
    /// The prompt a child of this agent gets.
    #[arg(long, value_name = "NAME")]
    pub agent: Option<String>,

    /// An open session's prompt, by its id or the start of it.
    #[arg(long, value_name = "SESSION_ID")]
    pub session: Option<String>,

    /// Working directory of the session opened for the report. Defaults to
    /// the current one.
    #[arg(long, value_name = "PATH", conflicts_with = "session")]
    pub cwd: Option<PathBuf>,

    /// Print the report as JSON, with the text of each section.
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Subcommand)]
pub enum PluginAction {
    /// Run a plugin's specs: `tests/*_spec.lua` against a scripted session
    /// and `tests/*_ui_spec.lua` against a UI with no terminal. Nothing
    /// reaches the network, a provider or your config. Exits 0 when every
    /// spec passes, 1 when one fails.
    Test(PluginTestArgs),
    /// List the grants you approved or refused for plugins, or forget a
    /// plugin's so the next session asks again.
    Grants(GrantsArgs),
}

#[derive(Clone, Debug, Args)]
pub struct PluginTestArgs {
    /// The plugin's directory: it holds `plugin.json` and `tests/`.
    pub dir: PathBuf,

    /// Run only the tests whose file name or name contains this text.
    #[arg(long, value_name = "TEXT")]
    pub filter: Option<String>,

    /// Print the result as one JSON document.
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Args)]
pub struct DocArgs {
    /// A topic, or a path such as `runtime/ui/lua/rb/ui/keymaps.lua`.
    pub topic: Option<String>,
}

#[derive(Clone, Debug, Args)]
pub struct TypesArgs {
    /// The directory to write the library to. Defaults to `types` in the cache
    /// dir. Files of the library that are already there are replaced.
    #[arg(long, value_name = "DIR")]
    pub out: Option<PathBuf>,

    /// A plugin directory whose `plugin.json` options join the stubs.
    /// Repeatable.
    #[arg(long = "plugin-dir", value_name = "DIR")]
    pub plugin_dir: Vec<PathBuf>,
}

#[derive(Clone, Debug, Args)]
pub struct TrustArgs {
    /// The workspace: a directory in the project. Defaults to the current
    /// one.
    pub dir: Option<PathBuf>,

    /// List the workspaces you trusted, and whether each still matches.
    #[arg(long, conflicts_with_all = ["dir", "revoke"])]
    pub list: bool,

    /// Take back the trust of the workspace.
    #[arg(long)]
    pub revoke: bool,
}

#[derive(Clone, Debug, Args)]
pub struct GrantsArgs {
    /// Forget every decision on this plugin (its name, or the directory the
    /// listing shows): the next session that loads it asks again.
    #[arg(long, value_name = "PLUGIN")]
    pub forget: Option<String>,
}

#[derive(Clone, Debug, Args)]
pub struct SendArgs {
    /// The session: its id, or the start of it.
    pub session: String,

    /// The note's text. `-`, or nothing, reads it from stdin.
    pub text: Option<String>,

    /// Start a turn for the note when the session is idle.
    #[arg(long)]
    pub wake: bool,

    /// What the note is about, for the model and the UI: lowercase letters,
    /// digits, `_`, `.` and `-`.
    #[arg(long, value_name = "KIND", default_value = "message")]
    pub kind: String,

    /// The note's name among this client's notes. Defaults to the kind.
    #[arg(long, value_name = "KEY")]
    pub key: Option<String>,

    /// The name this client gives the daemon. The note comes from
    /// `client:<NAME>`.
    #[arg(long = "as", value_name = "NAME", default_value = "send")]
    pub client: String,
}

#[derive(Clone, Debug, Args)]
pub struct PsArgs {
    /// Print JSON instead of a table.
    #[arg(long)]
    pub json: bool,
    /// Only sessions that run in this directory.
    #[arg(long, value_name = "DIR")]
    pub dir: Option<PathBuf>,
}

#[derive(Clone, Debug, Args)]
pub struct DetachArgs {
    /// The session: its id, or the start of it.
    pub session: String,
    /// The client's id, as `rustbucket ps` lists it. A hold kept for a
    /// client that went away is let go the same way.
    #[arg(long, value_name = "ID")]
    pub client: u64,
}

fn parse_convert_to(text: &str) -> Result<rb_tools::web_fetch::ConvertTo, String> {
    rb_tools::web_fetch::ConvertTo::from_arg(text)
        .ok_or_else(|| format!("expected markdown or text, got {text:?}"))
}

#[derive(Debug, Clone, Subcommand)]
pub enum SessionsAction {
    /// List saved sessions, newest first.
    #[command(visible_alias = "list")]
    Ls {
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
        /// Include sessions a parent agent spawned and sessions with no
        /// messages.
        #[arg(long)]
        all: bool,
        /// Only sessions that ran in this directory.
        #[arg(long, value_name = "DIR")]
        dir: Option<std::path::PathBuf>,
        /// Only sessions whose title or first prompt holds every word of
        /// TEXT, ignoring case.
        #[arg(long, value_name = "TEXT")]
        query: Option<String>,
    },
    /// Delete sessions by id. A prefix of the id is enough when only one
    /// session starts with it.
    #[command(visible_alias = "remove")]
    Rm {
        #[arg(required = true, value_name = "ID")]
        ids: Vec<String>,
    },
    /// Write a session as Markdown or JSON lines. A prefix of the id is
    /// enough when only one session starts with it.
    Export {
        #[arg(value_name = "ID")]
        id: String,
        /// What to write.
        #[arg(long, value_enum, default_value_t = ExportFormatArg::Markdown)]
        format: ExportFormatArg,
        /// The file to write, or a directory to put the default name in, or
        /// `-` for standard output. A relative path starts at the current
        /// directory. Without it the file goes in the exports folder under
        /// the data directory.
        #[arg(short, long, value_name = "PATH")]
        output: Option<String>,
    },
}

/// The formats `sessions export` writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ExportFormatArg {
    Markdown,
    Jsonl,
}

impl From<ExportFormatArg> for rb_schema::session::ExportFormat {
    fn from(arg: ExportFormatArg) -> Self {
        match arg {
            ExportFormatArg::Markdown => Self::Markdown,
            ExportFormatArg::Jsonl => Self::Jsonl,
        }
    }
}

/// How `rustbucket run` reports what happened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    /// The final assistant text.
    #[default]
    Text,
    /// One result object.
    Json,
    /// One JSON line per event of the session as it happens, ending with the
    /// turn's `result` line.
    #[value(name = "stream-json")]
    StreamJson,
}

/// What `rustbucket run` reads from stdin besides the prompt.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum InputFormat {
    /// The prompt only, as the arguments and `-` say.
    #[default]
    Text,
    /// A line of JSON per message: follow-up user messages, answers to
    /// approvals and interrupts, while the run goes on.
    #[value(name = "stream-json")]
    StreamJson,
}

/// What `rustbucket run` does with a tool call that would ask for approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum OnAsk {
    /// Deny the call and tell the model why, and go on.
    Deny,
    /// End the run: exit 3, `failure_kind` `needs_input`.
    Fail,
    /// Run the call as if the permission mode allowed it.
    Allow,
    /// Put the question in the stream and wait for the host's `answer`.
    /// Needs `--input-format stream-json`.
    Ask,
}

#[derive(Clone, Debug, Args)]
#[command(group(clap::ArgGroup::new("session_source").args(["resume", "continue_session"])))]
pub struct RunArgs {
    /// The prompt. `-` reads it from stdin. With a prompt argument stdin is
    /// not read at all: pass piped context with `--file /dev/stdin`.
    pub prompt: Option<String>,

    /// Read the prompt from a file, put in front of the prompt argument.
    /// Repeat for several files.
    #[arg(short = 'f', long = "file", value_name = "PATH")]
    pub files: Vec<PathBuf>,

    /// Attach an image (PNG, JPEG, GIF or WebP) to the prompt. Repeat for
    /// several. The daemon downsizes it to what the provider takes.
    #[arg(short = 'i', long = "image", value_name = "PATH")]
    pub images: Vec<PathBuf>,

    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    pub output_format: OutputFormat,

    /// Require a JSON answer matching this schema file (object or array).
    /// Text prints the value. JSON result events include `structured_output`.
    #[arg(long, value_name = "FILE")]
    pub output_schema: Option<PathBuf>,

    /// Read messages from stdin while the run goes on. Needs
    /// `--output-format stream-json`.
    #[arg(long, value_enum, default_value_t = InputFormat::Text)]
    pub input_format: InputFormat,

    /// Continue a saved session by ID or exact session name.
    #[arg(long, value_name = "ID_OR_NAME", conflicts_with = "continue_session")]
    pub resume: Option<String>,

    /// Continue the most recent session of the working directory.
    #[arg(short = 'c', long = "continue")]
    pub continue_session: bool,

    /// The id of the new session, a UUID, so you know it before the run
    /// starts. Fails when a session has it.
    #[arg(
        long,
        value_name = "UUID",
        conflicts_with_all = ["resume", "continue_session", "fork"]
    )]
    pub session_id: Option<String>,

    /// Fork the session --resume or --continue names into a new one and run
    /// in that. The original stays as it is, and the new session names it as
    /// its parent.
    #[arg(long, requires = "session_source")]
    pub fork: bool,

    /// Provider to use. Defaults to the session's, or the configured one.
    #[arg(long)]
    pub provider: Option<String>,

    /// Model to use. Defaults to the session's, or the provider's.
    #[arg(long)]
    pub model: Option<String>,

    /// Run as this agent definition: its prompt, its tools and its
    /// permission mode.
    #[arg(long, value_name = "NAME")]
    pub agent: Option<String>,

    /// Run as a child agent: the agent's own prompt and the subagent
    /// contract, the prompt a spawned agent gets, in place of the top-level
    /// prompt. For a runner that starts child agents as processes.
    #[arg(long, requires = "agent")]
    pub child: bool,

    /// Permission mode of the session, such as plan, regular or auto.
    #[arg(long, value_name = "MODE")]
    pub permission_mode: Option<String>,

    /// Start the session in the dangerous permission mode: nothing asks
    /// first, except what your own deny and ask rules and hooks stop. The
    /// only flag that starts it, so `--permission-mode` refuses it.
    #[arg(long, conflicts_with = "permission_mode")]
    pub dangerous: bool,

    /// What a tool call that would ask for approval does. Default: deny, or
    /// ask with `--input-format stream-json`.
    #[arg(long, value_enum, value_name = "ACTION")]
    pub on_ask: Option<OnAsk>,

    /// Stop after the model has answered this many times.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    pub max_turns: Option<u32>,

    /// Stop the run after this long: 90, 90s, 5m, 2h.
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    pub timeout: Option<Duration>,

    /// Working directory of the session. Defaults to the current one.
    #[arg(long, value_name = "PATH")]
    pub cwd: Option<PathBuf>,

    /// Load the workspace's project code (`.rustbucket/init.lua`, plugins, MCP
    /// servers, command hooks and prompt files) for this run, though you did
    /// not trust it with `rustbucket trust`. A run never asks, and records nothing.
    /// Without the flag the run skips that code, and the init event lists
    /// what it skipped.
    #[arg(long)]
    pub trust: bool,

    /// Give a plugin a grant for this run, though you did not approve it:
    /// `<plugin>:<grant>` for a switch such as `permission_allow`,
    /// `<plugin>:<grant>:<id>` for one id of a grant that names ids, such as
    /// `tool_replace`. Repeat for several. A run never asks, records
    /// nothing, and leaves every other pending grant refused.
    #[arg(long = "grant", value_name = "PLUGIN:GRANT[:ID]", value_parser = parse_grant)]
    pub grants: Vec<String>,

    /// Text added after the system prompt for this run.
    #[arg(long, value_name = "TEXT")]
    pub append_system_prompt: Option<String>,

    /// Print each tool call to stderr as the run goes.
    #[arg(short = 'v', long)]
    pub verbose: bool,
}

/// A `--grant` value, checked here so a typo fails before the daemon is
/// reached.
fn parse_grant(value: &str) -> Result<String, String> {
    rb_engine::plugins::GrantApproval::for_run(value)?;
    Ok(value.to_string())
}

/// A positive duration: a number with an optional `ms`, `s`, `m` or `h`
/// suffix. A bare number is seconds.
pub fn parse_duration(text: &str) -> Result<Duration, String> {
    let text = text.trim();
    let (number, unit_secs) = if let Some(n) = text.strip_suffix("ms") {
        (n, 0.001)
    } else if let Some(n) = text.strip_suffix('s') {
        (n, 1.0)
    } else if let Some(n) = text.strip_suffix('m') {
        (n, 60.0)
    } else if let Some(n) = text.strip_suffix('h') {
        (n, 3600.0)
    } else {
        (text, 1.0)
    };
    let value: f64 = number
        .trim()
        .parse()
        .map_err(|_| format!("`{text}` is not a duration; use 90, 90s, 5m or 2h"))?;
    if !value.is_finite() || value <= 0.0 {
        return Err(format!("`{text}` is not a positive duration"));
    }
    let seconds = value * unit_secs;
    // `from_secs_f64` panics past `u64::MAX` seconds; a year is plenty.
    if seconds > 365.0 * 24.0 * 3600.0 {
        return Err(format!("`{text}` is longer than a year"));
    }
    Ok(Duration::from_secs_f64(seconds))
}

/// `rustbucket update`.
#[derive(Debug, Clone, Args)]
pub struct UpdateArgs {
    /// Show the version the channel has and its changes. Install nothing.
    #[arg(long, conflicts_with_all = ["to", "rollback", "adopt"])]
    pub check: bool,
    /// Install this build instead of the newest: a sequence, or a commit the
    /// channel still keeps.
    #[arg(long, value_name = "SEQUENCE|COMMIT", conflicts_with_all = ["rollback", "adopt"])]
    pub to: Option<String>,
    /// Put the previous binary back (`<binary>.prev`) and move the daemon
    /// onto it.
    #[arg(long, conflicts_with = "adopt")]
    pub rollback: bool,
    /// The channel for this run.
    #[arg(long, value_name = "NAME")]
    pub channel: Option<String>,
    /// Machine-readable output: one JSON object per line.
    #[arg(long)]
    pub json: bool,
    /// The installer's step: check this binary against its signed manifest
    /// and record where its updates come from. Needs `--source`.
    #[arg(long, requires = "source")]
    pub adopt: bool,
    /// The update source, for `--adopt` or this run.
    #[arg(long, value_name = "SOURCE")]
    pub source: Option<String>,
    /// Update a local (`dev` channel) build too.
    #[arg(long)]
    pub force: bool,
    /// The installer's check of a release with the binary it replaces: the
    /// manifest at this path (its signature beside it, `.sig`) must be signed
    /// by a key this binary trusts. Prints the sha256 of this machine's
    /// artifact.
    #[arg(long, value_name = "MANIFEST", hide = true, conflicts_with_all = ["check", "to", "rollback", "adopt"])]
    pub verify_release: Option<std::path::PathBuf>,
    /// With `--verify-release` or `--adopt`: accept a release older than
    /// this build, or one marked bad here (the installer's
    /// `RUSTBUCKET_ALLOW_OLDER=1`).
    #[arg(long, hide = true)]
    pub allow_older: bool,
}

#[derive(Debug, Clone, Subcommand)]
pub enum ServerAction {
    /// Restart on this build. Wait for work to finish and reconnect idle sessions.
    Restart {
        /// Stop immediately, interrupting work and disconnecting clients. No rollback.
        #[arg(long)]
        force: bool,
    },
    #[command(hide = true)]
    RestartWorker {
        #[arg(long)]
        force: bool,
    },
    /// The supervisor of a daemon swap, and its recovery.
    Handoff {
        #[command(subcommand)]
        action: HandoffAction,
    },
    List,
    /// Show daemon pid, socket, and version. Warns if the running daemon
    /// version does not match the client version.
    Status,
    /// Build the daemon's Lua VM again from the files on disk: the plugins'
    /// `service/` halves, your `init.lua`, and the providers they declare.
    /// Open sessions keep running. A reload that fails leaves the daemon on
    /// the scripts it has and says what went wrong.
    Reload,
    /// Stop the daemon. Refuses when clients are attached or a turn is
    /// in flight so a restart can't cut off live work.
    Kill {
        /// Kill even when clients are attached or turns are in flight.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum HandoffAction {
    /// Print this executable's protocol and reversible checkpoint identity.
    #[command(hide = true)]
    Describe,
    /// Carry out the swap the daemon planned. The daemon starts this.
    #[command(hide = true)]
    Run { plan: PathBuf },
    /// Finish a swap a supervisor left unfinished: commit a new daemon that
    /// is up and attested, or restore the old one.
    Recover,
}

impl Cli {
    pub fn parse_args() -> Self {
        Self::parse()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use rb_tools::web_fetch::ConvertTo;

    #[test]
    fn attach_cursor_is_optional_and_exact() {
        for (args, expected) in [
            (vec!["rustbucket", "attach", "session"], None),
            (
                vec![
                    "rustbucket",
                    "attach",
                    "session",
                    "--from-seq",
                    "18446744073709551615",
                ],
                Some(u64::MAX),
            ),
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(
                matches!(cli.command, Some(Command::Attach { session_id, from_seq })
                if session_id == "session" && from_seq == expected)
            );
        }
        assert!(
            Cli::try_parse_from(["rustbucket", "attach", "session", "--from-seq", "-1"]).is_err()
        );
    }

    #[test]
    fn version_flags_print_the_build_identity_of_the_handshake() {
        for flag in ["--version", "-V"] {
            let err = Cli::try_parse_from(["rustbucket", flag]).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
            let text = err.to_string();
            assert!(
                text.contains(crate::version::BUILD_VERSION),
                "{flag} printed {text:?}"
            );
        }
    }

    #[test]
    fn the_exec_supervisor_subcommand_takes_fds_and_argv_and_stays_out_of_help() {
        let cli = Cli::try_parse_from([
            "rustbucket",
            "exec-supervisor",
            "3",
            "4",
            "5",
            "sh",
            "-c",
            "exit 0",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::ExecSupervisor {
                lease_fd: 3,
                setup_fd: 4,
                status_fd: 5,
                ..
            })
        ));
        assert!(Cli::try_parse_from(["rustbucket", "exec-supervisor", "3", "4", "5"]).is_err());
        let help = Cli::command().render_help().to_string();
        assert!(!help.contains("exec-supervisor"), "{help}");
    }

    #[test]
    fn the_mcp_test_server_subcommand_stays_out_of_help() {
        let cli = Cli::try_parse_from(["rustbucket", "mcp-test-server"]).unwrap();
        assert!(matches!(cli.command, Some(Command::McpTestServer)));
        let help = Cli::command().render_help().to_string();
        assert!(!help.contains("mcp-test-server"), "{help}");
    }

    #[test]
    fn the_page_converter_subcommand_takes_a_format_and_stays_out_of_help() {
        for (arg, to) in [("markdown", ConvertTo::Markdown), ("text", ConvertTo::Text)] {
            let cli = Cli::try_parse_from(["rustbucket", "convert-html", arg]).unwrap();
            assert!(matches!(cli.command, Some(Command::ConvertHtml { to: t }) if t == to));
        }
        assert!(Cli::try_parse_from(["rustbucket", "convert-html", "pdf"]).is_err());
        assert!(Cli::try_parse_from(["rustbucket", "convert-html"]).is_err());
        let help = Cli::command().render_help().to_string();
        assert!(!help.contains("convert-html"), "{help}");
    }

    #[test]
    fn the_image_converter_subcommand_takes_two_limits_and_stays_out_of_help() {
        let cli = Cli::try_parse_from(["rustbucket", "convert-image", "1568", "512000"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::ConvertImage {
                max_edge: 1568,
                max_bytes: 512000
            })
        ));
        assert!(Cli::try_parse_from(["rustbucket", "convert-image", "1568"]).is_err());
        assert!(Cli::try_parse_from(["rustbucket", "convert-image", "wide", "1"]).is_err());
        let help = Cli::command().render_help().to_string();
        assert!(!help.contains("convert-image"), "{help}");
    }

    #[test]
    fn mcp_serve_takes_a_session_or_the_headless_options() {
        let parsed =
            Cli::try_parse_from(["rustbucket", "mcp", "serve", "--session", "abc"]).unwrap();
        match parsed.command {
            Some(Command::Mcp {
                action: McpAction::Serve(args),
            }) => assert_eq!(args.session.as_deref(), Some("abc")),
            other => panic!("expected mcp serve, got {other:?}"),
        }
        let parsed = Cli::try_parse_from([
            "rustbucket",
            "mcp",
            "serve",
            "--cwd",
            "/w",
            "--permission-mode",
            "plan",
        ])
        .unwrap();
        match parsed.command {
            Some(Command::Mcp {
                action: McpAction::Serve(args),
            }) => {
                assert_eq!(args.cwd.as_deref(), Some(std::path::Path::new("/w")));
                assert_eq!(args.permission_mode.as_deref(), Some("plan"));
            }
            other => panic!("expected mcp serve, got {other:?}"),
        }
        // The headless options mean nothing for a session that exists.
        assert!(
            Cli::try_parse_from([
                "rustbucket",
                "mcp",
                "serve",
                "--session",
                "a",
                "--cwd",
                "/w"
            ])
            .is_err()
        );
        assert!(Cli::try_parse_from(["rustbucket", "mcp"]).is_err());
    }

    #[test]
    fn add_dir_flag_repeats() {
        let parsed = Cli::try_parse_from(["rustbucket", "--add-dir", "../a", "--add-dir", "/b"])
            .expect("repeated --add-dir parses");
        assert_eq!(
            parsed.add_dir,
            vec![
                std::path::PathBuf::from("../a"),
                std::path::PathBuf::from("/b")
            ]
        );
        let none = Cli::try_parse_from(["rustbucket"]).expect("no flag parses");
        assert!(none.add_dir.is_empty());
    }

    #[test]
    fn health_takes_a_name_a_directory_and_json() {
        match Cli::try_parse_from(["rustbucket", "health", "format", "--cwd", "/w", "--json"])
            .unwrap()
            .command
        {
            Some(Command::Health(args)) => {
                assert_eq!(args.name.as_deref(), Some("format"));
                assert_eq!(args.cwd.as_deref(), Some(std::path::Path::new("/w")));
                assert!(args.json);
            }
            other => panic!("{other:?}"),
        }
        match Cli::try_parse_from(["rustbucket", "health"])
            .unwrap()
            .command
        {
            Some(Command::Health(args)) => assert!(args.name.is_none() && !args.json),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn prompt_show_takes_an_agent_a_session_and_json() {
        match Cli::try_parse_from([
            "rustbucket",
            "prompt",
            "show",
            "--agent",
            "explore",
            "--json",
        ])
        .unwrap()
        .command
        {
            Some(Command::Prompt {
                action: PromptAction::Show(args),
            }) => {
                assert_eq!(args.agent.as_deref(), Some("explore"));
                assert!(args.json);
                assert!(args.session.is_none());
            }
            other => panic!("{other:?}"),
        }
        assert!(
            Cli::try_parse_from([
                "rustbucket",
                "prompt",
                "show",
                "--session",
                "abc",
                "--cwd",
                "/w"
            ])
            .is_err(),
            "a session has its own directory"
        );
    }

    #[test]
    fn ui_preview_accepts_demo_or_saved_session_and_config() {
        let parsed = Cli::try_parse_from(["rustbucket", "ui-preview", "--demo"]).unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::UiPreview {
                demo: true,
                session: None,
                ..
            })
        ));
        let parsed = Cli::try_parse_from([
            "rustbucket",
            "ui-preview",
            "--session",
            "abc",
            "--config-dir",
            "/config",
        ])
        .unwrap();
        assert!(matches!(parsed.command,
            Some(Command::UiPreview { session: Some(id), config_dir: Some(dir), .. })
                if id == "abc" && dir == std::path::Path::new("/config")
        ));
        assert!(
            Cli::try_parse_from(["rustbucket", "ui-preview", "--demo", "--session", "abc"])
                .is_err()
        );
    }

    #[test]
    fn plugin_dir_flag_repeats_and_trust_takes_a_directory() {
        let parsed =
            Cli::try_parse_from(["rustbucket", "--plugin-dir", "./a", "--plugin-dir", "/b"])
                .expect("repeated --plugin-dir parses");
        assert_eq!(
            parsed.plugin_dir,
            vec![PathBuf::from("./a"), PathBuf::from("/b")]
        );
        match Cli::try_parse_from(["rustbucket", "trust", "/w"])
            .unwrap()
            .command
        {
            Some(Command::Trust(args)) => {
                assert_eq!(args.dir.as_deref(), Some(std::path::Path::new("/w")));
                assert!(!args.list && !args.revoke);
            }
            other => panic!("expected trust, got {other:?}"),
        }
        match Cli::try_parse_from(["rustbucket", "trust", "--list"])
            .unwrap()
            .command
        {
            Some(Command::Trust(args)) => assert!(args.list),
            other => panic!("expected trust, got {other:?}"),
        }
        match Cli::try_parse_from(["rustbucket", "plugin", "grants", "--forget", "safe-shell"])
            .unwrap()
            .command
        {
            Some(Command::Plugin {
                action: PluginAction::Grants(args),
            }) => assert_eq!(args.forget.as_deref(), Some("safe-shell")),
            other => panic!("expected plugin grants, got {other:?}"),
        }
        assert!(Cli::try_parse_from(["rustbucket", "grants"]).is_err());
        assert!(Cli::try_parse_from(["rustbucket", "trust", "--list", "/w"]).is_err());
        match Cli::try_parse_from(["rustbucket", "run", "--trust", "hi"])
            .unwrap()
            .command
        {
            Some(Command::Run(args)) => assert!(args.trust),
            other => panic!("expected run, got {other:?}"),
        }
    }

    #[test]
    fn sessions_export_takes_a_format_and_an_output() {
        let parsed = Cli::try_parse_from([
            "rustbucket",
            "sessions",
            "export",
            "ab12",
            "--format",
            "jsonl",
            "-o",
            "-",
        ])
        .unwrap();
        match parsed.command {
            Some(Command::Sessions {
                action: SessionsAction::Export { id, format, output },
            }) => {
                assert_eq!(id, "ab12");
                assert_eq!(format, ExportFormatArg::Jsonl);
                assert_eq!(output.as_deref(), Some("-"));
            }
            other => panic!("expected sessions export, got {other:?}"),
        }
        let plain = Cli::try_parse_from(["rustbucket", "sessions", "export", "ab12"]).unwrap();
        match plain.command {
            Some(Command::Sessions {
                action: SessionsAction::Export { format, output, .. },
            }) => {
                assert_eq!(format, ExportFormatArg::Markdown);
                assert_eq!(output, None);
            }
            other => panic!("expected sessions export, got {other:?}"),
        }
        assert!(Cli::try_parse_from(["rustbucket", "sessions", "export"]).is_err());
        assert!(
            Cli::try_parse_from(["rustbucket", "sessions", "export", "a", "--format", "pdf"])
                .is_err()
        );
    }

    fn run_args(args: &[&str]) -> RunArgs {
        let mut argv = vec!["rustbucket", "run"];
        argv.extend_from_slice(args);
        match Cli::try_parse_from(argv).expect("parses").command {
            Some(Command::Run(run)) => *run,
            other => panic!("expected the run command, got {other:?}"),
        }
    }

    /// Self-dev rights are a session's: the flag is on the client, and the
    /// daemon-wide mode and switch are gone.
    #[test]
    fn self_dev_is_a_client_flag() {
        assert!(
            Cli::try_parse_from(["rustbucket", "--self-dev"])
                .unwrap()
                .self_dev
        );
        let resumed = Cli::try_parse_from(["rustbucket", "--resume", "abc", "--self-dev"]).unwrap();
        assert!(resumed.self_dev);
        assert_eq!(resumed.resume.as_deref(), Some("abc"));
        for argv in [
            &["rustbucket", "server", "--self-dev"][..],
            &["rustbucket", "server", "self-dev", "on"],
            &["rustbucket", "server", "switch", "/x"],
            &["rustbucket", "server", "restart", "--resume", "abc"],
            &["rustbucket", "server", "handoff", "activate", "c.json"],
        ] {
            assert!(Cli::try_parse_from(argv).is_err(), "{argv:?}");
        }
        assert!(matches!(
            Cli::try_parse_from(["rustbucket", "server", "restart"])
                .unwrap()
                .command,
            Some(Command::Server {
                action: Some(ServerAction::Restart { force: false })
            })
        ));
        assert!(Cli::try_parse_from(["rustbucket", "server", "handoff", "recover"]).is_ok());
    }

    #[test]
    fn daemon_rejects_the_old_top_level_spelling() {
        for argv in [
            &["rustbucket", "serve"][..],
            &["rustbucket", "serve", "restart"],
            &["rustbucket", "serve", "handoff", "describe"],
        ] {
            assert!(Cli::try_parse_from(argv).is_err(), "{argv:?}");
        }
    }

    #[test]
    fn dangerous_is_a_launch_flag_of_the_tui_and_of_run() {
        assert!(!Cli::try_parse_from(["rustbucket"]).unwrap().dangerous);
        assert!(
            Cli::try_parse_from(["rustbucket", "--dangerous"])
                .unwrap()
                .dangerous
        );
        let resumed =
            Cli::try_parse_from(["rustbucket", "--resume", "abc", "--dangerous"]).unwrap();
        assert!(resumed.dangerous);
        assert_eq!(resumed.resume.as_deref(), Some("abc"));
        assert!(run_args(&["--dangerous", "x"]).dangerous);
        assert!(!run_args(&["x"]).dangerous);
        assert!(run_args(&["--dangerous", "--resume", "abc", "x"]).dangerous);
        // `--permission-mode` never starts it, and the flags exclude each other.
        let error = Cli::try_parse_from([
            "rustbucket",
            "run",
            "--dangerous",
            "--permission-mode",
            "plan",
            "x",
        ])
        .unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        // `attach` and `server` take no such flag.
        assert!(Cli::try_parse_from(["rustbucket", "attach", "abc", "--dangerous"]).is_err());
        assert!(Cli::try_parse_from(["rustbucket", "server", "--dangerous"]).is_err());
    }

    #[test]
    fn update_takes_its_flags_and_refuses_contradictions() {
        let parse = |args: &[&str]| {
            let mut argv = vec!["rustbucket", "update"];
            argv.extend_from_slice(args);
            Cli::try_parse_from(argv).map(|cli| match cli.command {
                Some(Command::Update(update)) => update,
                other => panic!("expected update, got {other:?}"),
            })
        };
        let plain = parse(&[]).unwrap();
        assert!(!plain.check && !plain.rollback && !plain.json && plain.to.is_none());
        assert_eq!(
            parse(&["--to", "1412"]).unwrap().to.as_deref(),
            Some("1412")
        );
        let adopt = parse(&["--adopt", "--source", "https://x", "--channel", "main"]).unwrap();
        assert!(adopt.adopt);
        assert!(parse(&["--adopt"]).is_err(), "adopt needs a source");
        assert!(parse(&["--check", "--rollback"]).is_err());
        assert!(parse(&["--to", "1", "--rollback"]).is_err());
    }

    #[test]
    fn run_accepts_every_option() {
        let run = run_args(&[
            "--output-format",
            "stream-json",
            "--resume",
            "abc",
            "--provider",
            "zai-coding",
            "--model",
            "glm-4.7",
            "--permission-mode",
            "plan",
            "--max-turns",
            "5",
            "--timeout",
            "2m",
            "--cwd",
            "/tmp",
            "--append-system-prompt",
            "be brief",
            "--agent",
            "explore",
            "--on-ask",
            "fail",
            "--input-format",
            "stream-json",
            "-f",
            "a.md",
            "--file",
            "b.md",
            "-v",
            "-",
        ]);
        assert_eq!(run.output_format, OutputFormat::StreamJson);
        assert_eq!(run.input_format, InputFormat::StreamJson);
        assert_eq!(run.agent.as_deref(), Some("explore"));
        assert_eq!(run.on_ask, Some(OnAsk::Fail));
        assert_eq!(run.resume.as_deref(), Some("abc"));
        assert_eq!(run.max_turns, Some(5));
        assert_eq!(run.timeout, Some(Duration::from_secs(120)));
        assert_eq!(run.files.len(), 2);
        assert_eq!(run.prompt.as_deref(), Some("-"));
        assert!(run.verbose);
    }

    #[test]
    fn run_takes_grants_for_itself() {
        let run = run_args(&[
            "--grant",
            "safe-shell:permission_allow",
            "--grant",
            "fetch:tool_replace:web_fetch",
            "x",
        ]);
        assert_eq!(
            run.grants,
            [
                "safe-shell:permission_allow",
                "fetch:tool_replace:web_fetch"
            ]
        );
        assert!(run_args(&["x"]).grants.is_empty());
    }

    #[test]
    fn run_names_a_session_id_for_a_new_session() {
        let run = run_args(&["--session-id", "0b5f3a52-7c1e-4a43-9a58-5d6a4f3b9e11", "x"]);
        assert_eq!(
            run.session_id.as_deref(),
            Some("0b5f3a52-7c1e-4a43-9a58-5d6a4f3b9e11")
        );
        assert_eq!(run.on_ask, None, "the default depends on the input");
        assert_eq!(run.input_format, InputFormat::Text);
    }

    #[test]
    fn run_rejects_bad_values_as_usage_errors() {
        for bad in [
            &["--max-turns", "0", "x"][..],
            &["--timeout", "soon", "x"][..],
            &["--timeout", "0", "x"][..],
            &["--output-format", "yaml", "x"][..],
            &["--resume", "a", "--continue", "x"][..],
            &["--on-ask", "sometimes", "x"][..],
            &["--input-format", "xml", "x"][..],
            &["--grant", "safe-shell", "x"][..],
            &["--grant", "safe-shell:allow_all", "x"][..],
            &["--grant", "fetch:tool_replace", "x"][..],
            &[
                "--session-id",
                "0b5f3a52-7c1e-4a43-9a58-5d6a4f3b9e11",
                "--resume",
                "a",
                "x",
            ][..],
            &[
                "--session-id",
                "0b5f3a52-7c1e-4a43-9a58-5d6a4f3b9e11",
                "--continue",
                "x",
            ][..],
        ] {
            let mut argv = vec!["rustbucket", "run"];
            argv.extend_from_slice(bad);
            let err = Cli::try_parse_from(argv).expect_err("rejected");
            assert_eq!(err.exit_code(), 2, "{bad:?}");
        }
    }

    #[test]
    fn durations_take_a_unit_suffix() {
        assert_eq!(parse_duration("90"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_duration("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_duration("5m"), Ok(Duration::from_secs(300)));
        assert_eq!(parse_duration("2h"), Ok(Duration::from_secs(7200)));
        assert_eq!(parse_duration("1.5m"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_duration("250ms"), Ok(Duration::from_millis(250)));
        assert!(parse_duration("-1").is_err());
        assert!(parse_duration("").is_err());
        assert!(parse_duration("1e300").is_err());
    }
}
