//! `rb-harness start [--headless] ...` and `rb-harness [--name N] <verb> ...`.

use crate::host::{Host, Options};
use crate::ns::{self, TmpCaps};
use crate::socket::{self, Probe, Request};
use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

/// The verbs, for `--help`: clap lists no external subcommand.
const VERB_HELP: &str = "\
Verbs that script the model (each queues, and starts a turn if none runs;
--prompt <text> sets the message that starts it):
  prompt <text>                      a real user message
  say <text> [--stream] [--partial]  a reply; --partial keeps the request open
  think <text> [--stream]
  tool <name> <json|@file> [--then <text>]
  ask <json|@file>                   the ask tool's input, or its questions
  approve <tool> <json|@file>        call a tool in a mode that asks
  retry <status|reset> [--times <n>] [--retry-after <s>]
  job <command>                      a real background shell job
  review <allow|deny|defer> <reason> the auto reviewer's next verdict
  review fail <status|reset> [--times <n>] [--retry-after <s>]

Verbs for the UI:
  type <text>                        no Enter
  key <name>...                      enter, C-c, S-Tab, down
  paste <text|@file>
  cmd <line>                         type, then Enter
  mouse <click|down|drag|up|wheel-up|wheel-down> <column> <row>
  resize <72x26>
  theme <name>
  screen [--styles] [--region <id>]  print the screen
  state                              print the UI's state as JSON
  snapshot <file.svg|file.png>

Others:
  file <path> <text|@file>           write into the workspace
  wait [ms] [--toasts] [--max <ms>]  bare: until the engine rests; --toasts:
                                     then until no toast is up
  stop

An action returns once the engine rests, or after 10 s (30 s for a model
verb). Snapshots are written, and @file is read, where you run the verb.";

/// A test harness for the TUI: the daemon's engine, the TUI and a scripted
/// model in one process, on a private, capped /tmp. Verbs come from any
/// shell over the harness's socket.
#[derive(Debug, Parser)]
#[command(name = "rb-harness", after_help = VERB_HELP)]
pub struct Cli {
    /// The harness a verb or `start` is for. By default, the one of the
    /// checkout this runs in: its directory name and a hash of its path.
    #[arg(long)]
    pub name: Option<String>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Start a harness: the TUI in this terminal, or in the background with
    /// `--headless`. It prints its socket once it answers.
    Start {
        #[arg(long)]
        headless: bool,
        /// The screen of a headless harness, as WIDTHxHEIGHT.
        #[arg(long, default_value = "100x30", value_parser = parse_size)]
        size: (u16, u16),
        /// A theme to start in, such as `github-light`.
        #[arg(long)]
        theme: Option<String>,
        /// The permission mode the session starts in, such as `auto`.
        #[arg(long)]
        mode: Option<String>,
        /// The private /tmp's size, as tmpfs takes it.
        #[arg(long, default_value = "256m")]
        tmp_size: String,
        /// The private /tmp's inodes.
        #[arg(long, default_value_t = 100_000)]
        tmp_inodes: u64,
        /// A headless harness ends after this many minutes with no verb.
        #[arg(long, default_value_t = 30)]
        idle_minutes: u64,
        /// Run the headless harness in this process. `start --headless`
        /// starts itself so.
        #[arg(long, hide = true)]
        foreground: bool,
    },
    /// Run a command in a harness's namespaces, with no harness: what its
    /// tools see.
    #[command(hide = true)]
    NsExec {
        #[arg(long, default_value = "256m")]
        tmp_size: String,
        #[arg(long, default_value_t = 100_000)]
        tmp_inodes: u64,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        argv: Vec<String>,
    },
    /// A verb: see `VERB_HELP`.
    #[command(external_subcommand)]
    Verb(Vec<String>),
}

fn parse_size(text: &str) -> Result<(u16, u16), String> {
    let bad = || format!("{text:?} is not WIDTHxHEIGHT");
    let (width, height) = text.split_once('x').ok_or_else(bad)?;
    let number = |n: &str| {
        n.parse::<u16>()
            .ok()
            .filter(|n| (1..=500).contains(n))
            .ok_or_else(bad)
    };
    Ok((number(width)?, number(height)?))
}

/// The private /tmp's root of a harness.
const ROOT: &str = "/tmp/rb-harness";

/// Run the command line. The process is single-threaded until a runtime is
/// built here, which `start` needs for its namespaces.
pub fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("rb-harness: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?)
}

fn run(cli: Cli) -> Result<ExitCode> {
    let cwd = std::env::current_dir()?;
    // A harness named by the caller, or the one of this checkout.
    let checkout = match &cli.name {
        Some(_) => None,
        None => Some(socket::checkout_of(&cwd)),
    };
    let name = match (&cli.name, &checkout) {
        (Some(name), _) => name.clone(),
        (None, Some(checkout)) => socket::name_of(checkout),
        (None, None) => unreachable!("a checkout when no name"),
    };
    let path = socket::socket_path(&socket::socket_dir()?, &name)?;
    match cli.command {
        Command::Verb(words) => {
            let mut request = Request::read(words, &cwd)?;
            request.checkout = checkout.as_ref().map(|c| c.display().to_string());
            runtime()?.block_on(async {
                if socket::probe(&path).await != Probe::Live {
                    return Err(match &checkout {
                        Some(checkout) => anyhow!(
                            "no harness for {} (named {name}): start one there with \
                             `rb-harness start --headless`, or name one with --name",
                            checkout.display()
                        ),
                        None => anyhow!(
                            "no harness {name:?}: start one with `rb-harness --name {name} start \
                             [--headless]`"
                        ),
                    });
                }
                let reply = socket::call(&path, &request).await?;
                print!("{}", reply.output);
                for write in &reply.writes {
                    use base64::Engine as _;
                    let bytes = base64::engine::general_purpose::STANDARD.decode(&write.base64)?;
                    let target = cwd.join(&write.path);
                    std::fs::write(&target, bytes).with_context(|| target.display().to_string())?;
                }
                if let Some(error) = reply.error {
                    return Err(anyhow!(error));
                }
                // `stop` returns once the harness is gone, its socket with it.
                if reply.stopped {
                    let until = std::time::Instant::now() + Duration::from_secs(15);
                    while socket::probe(&path).await != Probe::Missing {
                        anyhow::ensure!(
                            std::time::Instant::now() < until,
                            "the harness did not exit in 15 s"
                        );
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
                Ok(ExitCode::SUCCESS)
            })
        }
        Command::NsExec {
            tmp_size,
            tmp_inodes,
            argv,
        } => {
            ns::enter(&TmpCaps {
                size: tmp_size,
                inodes: tmp_inodes,
            })?;
            let status = std::process::Command::new(&argv[0])
                .args(&argv[1..])
                .status()
                .with_context(|| argv[0].clone())?;
            Ok(ExitCode::from(
                status.code().unwrap_or(1).clamp(0, 255) as u8
            ))
        }
        Command::Start {
            headless,
            size,
            theme,
            mode,
            tmp_size,
            tmp_inodes,
            idle_minutes,
            foreground,
        } => {
            // If the previous supervisor was killed, its namespace can
            // close the listener just after our ping connected. Check once
            // more for a refused connection before declaring it busy.
            let mut probe = socket::probe_blocking(&path);
            if probe == Probe::Unanswered {
                probe = socket::probe_blocking(&path);
            }
            match probe {
                Probe::Live => {
                    println!("harness {name:?} is already running: {}", path.display());
                    return Ok(ExitCode::SUCCESS);
                }
                Probe::Unanswered => {
                    return Err(anyhow!(
                        "no answer on {}, leaving it in place",
                        path.display()
                    ));
                }
                Probe::Stale => remove_stale(&path)?,
                Probe::Missing => {}
            }
            if headless && !foreground {
                return start_in_background(&name, &path);
            }
            // Bound on the host's side of the namespaces: its path may be
            // one the private /tmp covers.
            let bound = socket::Bound::new(&path)?;
            ns::enter(&TmpCaps {
                size: tmp_size,
                inodes: tmp_inodes,
            })?;
            let root = PathBuf::from(ROOT);
            prepare_environment(&root)?;
            let options = Options {
                root,
                size,
                theme,
                mode,
                checkout: checkout.map(|c| c.display().to_string()),
            };
            let idle = Duration::from_secs(idle_minutes.max(1) * 60);
            let runtime = runtime()?;
            let local = tokio::task::LocalSet::new();
            local.block_on(&runtime, async {
                let (listener, remove) = bound.into_parts()?;
                if headless {
                    serve_headless(&options, &path, listener, remove, idle).await
                } else {
                    crate::terminal::run(&options, listener, remove).await
                }
            })?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Remove a socket no harness answers on. One that is gone already, as a
/// harness that just stopped takes its own, is fine.
fn remove_stale(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| path.display().to_string())
        }
        _ => Ok(()),
    }
}

/// Point what the harness and its tools read at the private root: its
/// home, its config, state and cache, its temp dir, its runtime dir. The
/// user's own `~/.config/rustbucket` and `~/.local/state/rustbucket` stay
/// out of reach, and so does every socket the host's environment names:
/// the runtime dir (a daemon's, another harness's), the ssh and gpg agents,
/// the session bus, the display.
fn prepare_environment(root: &Path) -> Result<()> {
    let home = root.join("home");
    let workspace = root.join("project");
    let runtime = root.join("run");
    for dir in [&home, &workspace, &runtime] {
        std::fs::create_dir_all(dir)?;
    }
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))?;
    let vars = [
        ("HOME", home.clone()),
        ("TMPDIR", PathBuf::from("/tmp")),
        ("XDG_CONFIG_HOME", home.join(".config")),
        ("XDG_CACHE_HOME", home.join(".cache")),
        ("XDG_DATA_HOME", home.join(".local/share")),
        ("XDG_STATE_HOME", home.join(".local/state")),
        ("XDG_RUNTIME_DIR", runtime.clone()),
        ("RUSTBUCKET_CONFIG_DIR", root.join("config")),
        ("RUSTBUCKET_DATA_DIR", root.join("state")),
        ("RUSTBUCKET_CACHE_DIR", root.join("state/cache")),
    ];
    for (name, value) in vars {
        #[expect(
            clippy::disallowed_methods,
            reason = "set once, before any thread exists, for the harness and every process it starts"
        )]
        // SAFETY: the process has one thread: no other reads the
        // environment meanwhile.
        unsafe {
            std::env::set_var(name, value)
        };
    }
    for name in [
        "RUSTBUCKET_PROVIDER",
        "RUSTBUCKET_MODEL",
        "SSH_AUTH_SOCK",
        "GPG_AGENT_INFO",
        "DBUS_SESSION_BUS_ADDRESS",
        "DISPLAY",
        "WAYLAND_DISPLAY",
    ] {
        #[expect(
            clippy::disallowed_methods,
            reason = "cleared once, before any thread exists: the harness names its own model and reaches no host socket"
        )]
        // SAFETY: as above.
        unsafe {
            std::env::remove_var(name)
        };
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "the session opens in the workspace, and the tools run there"
    )]
    std::env::set_current_dir(&workspace)?;
    Ok(())
}

/// Start the headless harness again in the background and wait until it
/// answers.
fn start_in_background(name: &str, path: &Path) -> Result<ExitCode> {
    // The harness's stderr goes to a file unlinked at once: what it says is
    // here for this process to show if it fails, and the host keeps no file
    // of it, however the harness ends.
    let log_path = path.with_extension("log");
    let mut log = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&log_path)
        .with_context(|| log_path.display().to_string())?;
    std::fs::remove_file(&log_path)?;
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    args.push("--foreground".into());
    use std::os::unix::process::CommandExt;
    let mut child = std::process::Command::new(std::env::current_exe()?)
        .args(&args)
        // Its own process group: the terminal's Ctrl-C is not its.
        .process_group(0)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(log.try_clone()?)
        .spawn()
        .context("starting the harness")?;
    let started = std::time::Instant::now();
    loop {
        if socket::probe_blocking(path) == Probe::Live {
            println!("{}", path.display());
            return Ok(ExitCode::SUCCESS);
        }
        if let Some(status) = child.try_wait()? {
            use std::io::{Read as _, Seek as _};
            let mut said = String::new();
            log.rewind()?;
            let _ = log.read_to_string(&mut said);
            return Err(anyhow!(
                "harness {name:?} exited ({status}): {}",
                said.trim()
            ));
        }
        if started.elapsed() > Duration::from_secs(60) {
            let _ = child.kill();
            return Err(anyhow!("harness {name:?} did not answer in 60 s"));
        }
        std::thread::park_timeout(Duration::from_millis(50));
    }
}

/// The headless harness: verbs on the socket until `stop`, the UI quits,
/// a signal, or `idle` with no verb.
pub async fn serve_headless(
    options: &Options,
    path: &Path,
    listener: tokio::net::UnixListener,
    remove: socket::RemoveAt,
    idle: Duration,
) -> Result<()> {
    let _remove = remove;
    let mut host = Host::start(options).await?;
    // Ready: the socket answers. A caller that runs this in the foreground
    // reads the line instead of probing.
    {
        use std::io::Write as _;
        let mut out = std::io::stdout();
        let _ = writeln!(out, "{}", path.display());
        let _ = out.flush();
    }
    let result = serve(&mut host, &listener, idle).await;
    host.shutdown().await;
    result
}

pub(crate) async fn serve(
    host: &mut Host,
    listener: &tokio::net::UnixListener,
    idle: Duration,
) -> Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let mut hup = signal(SignalKind::hangup())?;
    let heartbeat = Duration::from_millis(100);
    let mut last_verb = tokio::time::Instant::now();
    loop {
        let tick = host.ui.next_tick(heartbeat);
        tokio::select! {
            _ = term.recv() => return Ok(()),
            _ = int.recv() => return Ok(()),
            _ = hup.recv() => return Ok(()),
            () = tokio::time::sleep_until(last_verb + idle) => return Ok(()),
            accepted = listener.accept() => {
                last_verb = tokio::time::Instant::now();
                let (stream, _) = accepted?;
                if answer(host, stream).await? {
                    return Ok(());
                }
            }
            event = host.ui.next_event() => match event {
                Some(event) => host.ui.deliver(event).await?,
                None => return Err(anyhow!("the daemon's link closed")),
            },
            () = tokio::time::sleep_until(tick.into()) => host.ui.tick().await?,
        }
    }
}

/// Take one verb from `stream`. `true` when it ended the harness.
pub async fn answer(host: &mut Host, stream: tokio::net::UnixStream) -> Result<bool> {
    let Some((request, write)) = (match socket::read_request(stream).await {
        Ok(read) => read,
        Err(error) => {
            tracing_error(&error);
            return Ok(false);
        }
    }) else {
        return Ok(false);
    };
    let reply = host.handle(&request).await;
    socket::write_reply(write, &reply).await?;
    Ok(reply.stopped)
}

fn tracing_error(error: &anyhow::Error) {
    eprintln!("rb-harness: a request failed to read: {error:#}");
}
