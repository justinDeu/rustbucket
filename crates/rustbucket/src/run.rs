use anyhow::{Result, anyhow};
use rb_client::client::{Connected, DaemonClient, Handshake};
use rb_client::daemon::{DaemonLauncher, DaemonPaths};
use rb_engine::config::AppConfig;
use rb_ipc::ClientKind;
#[cfg(feature = "tui")]
use rb_ipc::{ClientRequest, ServerEvent};
use rb_tools::exec::Exec;
#[cfg(not(target_os = "linux"))]
use rb_tools::exec::LocalBackend;
#[cfg(target_os = "linux")]
use rb_tools::exec_supervisor::SupervisedLocalBackend;
use rb_tools::web_fetch::HtmlHelper;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::{cli, cmd, logging, server_cmd, version};

/// The entry point of the binary. Builds the async runtime itself, after the
/// one command that must run without one.
pub fn main() -> Result<()> {
    let cli = cli::Cli::parse_args();
    #[cfg(feature = "tui")]
    if cli.restart_probe {
        println!("rustbucket-tui {}", version::BUILD_VERSION);
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if let Some(cli::Command::ExecSupervisor {
        lease_fd,
        setup_fd,
        status_fd,
        program,
        args,
    }) = &cli.command
    {
        return rb_tools::exec_supervisor::run_supervisor(
            *lease_fd, *setup_fd, *status_fd, program, args,
        );
    }
    // The process that converts web pages limits its own address space. It
    // runs before the runtime starts, whose threads and arenas count against
    // that limit, and before the config and the log file, which it has no use
    // for and which must not write to its stdout.
    if let Some(cli::Command::ConvertHtml { to }) = &cli.command {
        return rb_tools::web_fetch::run_converter(*to);
    }
    // The same for the process that decodes images.
    if let Some(cli::Command::ConvertImage {
        max_edge,
        max_bytes,
    }) = &cli.command
    {
        return rb_agent::images::run_converter(*max_edge, *max_bytes);
    }
    // The server the end-to-end tests start as an MCP server.
    if let Some(cli::Command::McpTestServer) = &cli.command {
        rb_mcp::test_server::run();
        return Ok(());
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run(cli))
}

/// The plugins built into the binary. The daemon's engine and `rustbucket trust` both
/// take their list from here: a bundled plugin that declares `project_code`
/// puts those files into the workspace hash, and a record made from another
/// list would never match the hash the daemon computes.
pub(crate) fn bundled_plugins() -> Vec<rb_engine::plugins::Candidate> {
    rb_engine::plugins::bundled(crate::bundle::FILES)
}

async fn run(cli: cli::Cli) -> Result<()> {
    // Specs build engines of their own on temp directories: no user config,
    // no daemon.
    if let Some(cli::Command::Plugin {
        action: cli::PluginAction::Test(args),
    }) = &cli.command
    {
        std::process::exit(cmd::plugin_test::run(args).await);
    }
    if let Some(cli::Command::UiInspect {
        width,
        height,
        config_dir,
    }) = &cli.command
    {
        anyhow::ensure!(
            cli.resume.is_none() && cli.plugin_dir.is_empty() && cli.add_dir.is_empty(),
            "ui-inspect accepts only isolated fixture options"
        );
        #[cfg(feature = "tui")]
        return cmd::ui_inspect::run(*width, *height, config_dir.as_deref()).await;
        #[cfg(not(feature = "tui"))]
        {
            let _ = (width, height, config_dir);
            anyhow::bail!("ui-inspect requires a build with the tui feature");
        }
    }
    let config_started = std::time::Instant::now();
    let config = AppConfig::load()?;
    let config_loaded = config_started.elapsed();

    if let Some(cli::Command::UiPreview {
        session,
        config_dir,
        ..
    }) = &cli.command
    {
        anyhow::ensure!(
            cli.resume.is_none() && cli.plugin_dir.is_empty() && cli.add_dir.is_empty(),
            "ui-preview accepts only preview options; use --session for a saved conversation"
        );
        #[cfg(feature = "tui")]
        {
            let transcript = if let Some(id) = session {
                let store = config.paths.session_store();
                let entry = store.resolve(id).await?;
                Some(store.peek(&entry.id).await?.messages)
            } else {
                None
            };
            return rb_tui::run_preview(
                config_dir.clone().unwrap_or(config.paths.config_dir),
                crate::bundle::FILES,
                transcript,
            )
            .await;
        }
        #[cfg(not(feature = "tui"))]
        {
            let _ = (session, config_dir);
            anyhow::bail!("ui-preview requires a build with the tui feature");
        }
    }

    // File operations on saved sessions. No daemon, no core, no log file.
    if let Some(cli::Command::Sessions { action }) = &cli.command {
        return cmd::sessions::run(&config, action).await;
    }
    // Trust records are a file in the data dir. No daemon, no core.
    if let Some(cli::Command::Trust(args)) = &cli.command {
        return cmd::trust::run(&config, args, &cli.plugin_dir);
    }
    // Grant records are a file in the data dir. No daemon, no core.
    if let Some(cli::Command::Plugin {
        action: cli::PluginAction::Grants(args),
    }) = &cli.command
    {
        return cmd::grants::run(&config, args);
    }
    // The docs are in the binary: no daemon.
    if let Some(cli::Command::Doc(args)) = &cli.command {
        return cmd::doc::run(&config, args);
    }
    // The stubs come from descriptors and manifests: no daemon either.
    if let Some(cli::Command::Types(args)) = &cli.command {
        return cmd::types::run(&config, args, &cli.plugin_dir);
    }
    // A client of a running daemon that starts none.
    if let Some(cli::Command::Send(args)) = &cli.command {
        return cmd::send::run(&config, args).await;
    }
    if let Some(cli::Command::Ps(args)) = &cli.command {
        return cmd::live::ps(&config, args).await;
    }
    if let Some(cli::Command::Detach(args)) = &cli.command {
        return cmd::live::detach(&config, args).await;
    }

    let _ = logging::init(&config.paths.logs_dir);

    tracing::info!(
        command = match &cli.command {
            None => "tui",
            Some(cli::Command::Run(_)) => "run",
            Some(cli::Command::Server { .. }) => "server",
            Some(_) => "other",
        },
        resuming = cli.resume.is_some(),
        ?config_loaded,
        "rustbucket starting"
    );

    let paths = daemon_paths(&config);
    // The flag of the terminal UI's own session. A subcommand ignoring it
    // would run in the default mode while the person believes otherwise.
    if cli.dangerous && cli.command.is_some() {
        anyhow::bail!(
            "--dangerous before a subcommand does nothing. `rustbucket run --dangerous` starts a \
             headless run in the mode, and `attach` has no flag"
        );
    }
    // Self-dev rights are the owner's to give: never from a process the
    // daemon started.
    if cli.self_dev {
        crate::selfdev_mode::refuse_inside_tool(&paths.data_dir, "--self-dev")?;
    }
    // The dangerous mode is the owner's to start, from outside the tools.
    let run_dangerous = matches!(&cli.command, Some(cli::Command::Run(args)) if args.dangerous);
    if cli.dangerous || run_dangerous {
        crate::selfdev_mode::refuse_inside_tool(&paths.data_dir, "--dangerous")?;
    }
    match cli.command {
        Some(cli::Command::Server { action, .. }) => match action {
            // Only the daemon builds an engine. Clients learn its default
            // provider and model, and whether a sign-in is needed, from the
            // handshake.
            None => {
                rb_daemon::control::preflight(&config.paths.data_dir)?;
                let mut builder =
                    rb_engine::Engine::builder(config.paths.clone(), config.settings.clone())
                        .bundled_plugins(bundled_plugins())
                        .exec(production_exec(&config.paths.data_dir)?);
                if std::env::var_os("RUSTBUCKET_HANDOFF_GENERATION").is_some() {
                    builder = builder.initially_dormant();
                }
                match page_converter() {
                    Ok(helper) => builder = builder.html_helper(helper),
                    Err(error) => tracing::warn!(
                        %error,
                        "no page converter: web_fetch reads pages as plain text"
                    ),
                }
                match image_converter() {
                    Ok(helper) => builder = builder.image_helper(helper),
                    Err(error) => tracing::warn!(
                        %error,
                        "no image converter: images are refused"
                    ),
                }
                let app = Arc::new(builder.build()?);
                cmd::types::spawn_writer(&config);
                crate::update::background::spawn(
                    app.clone(),
                    config.paths.data_dir.clone(),
                    config.paths.cache_dir.clone(),
                );
                server_cmd::run_server(
                    config,
                    app,
                    version::BUILD_VERSION,
                    Arc::new(crate::development::NativeSwaps),
                )
                .await
            }
            Some(cli::ServerAction::Restart { force }) => {
                crate::selfdev_mode::refuse_inside_tool(&paths.data_dir, "server restart")?;
                crate::development::restart_server(paths, force).await
            }
            Some(cli::ServerAction::RestartWorker { force }) => {
                crate::selfdev_mode::refuse_inside_tool(&paths.data_dir, "server restart-worker")?;
                crate::development::restart(paths, force).await
            }
            Some(cli::ServerAction::List) => {
                server_cmd::print_daemon_list(&paths).await?;
                print_auth_login(&config).await
            }
            Some(cli::ServerAction::Status) => {
                let running =
                    server_cmd::print_daemon_status(&paths, version::BUILD_VERSION).await?;
                print_auth_login(&config).await?;
                // Not running is not an error, but a script asks for the
                // exit code: 3, as `systemctl status` gives.
                if !running {
                    std::process::exit(server_cmd::NOT_RUNNING);
                }
                Ok(())
            }
            Some(cli::ServerAction::Handoff { action }) => {
                crate::handoff_cmd::run(paths, action).await
            }
            Some(cli::ServerAction::Reload) => server_cmd::reload_daemon(&paths).await,
            Some(cli::ServerAction::Kill { force }) => {
                let auth_killed =
                    rb_providers::auth::kill_auth_login(&config.paths.auth_paths()).await?;
                server_cmd::kill_daemon(&paths, force, auth_killed).await
            }
        },
        Some(cli::Command::Update(args)) => crate::update::run(paths, args).await,
        Some(cli::Command::Acp { action, mcp_plugin }) => {
            anyhow::ensure!(
                cli.resume.is_none()
                    && cli.plugin_dir.is_empty()
                    && cli.add_dir.is_empty()
                    && !cli.self_dev,
                "acp uses the working directory of each new session and accepts no session overrides"
            );
            cmd::acp::run(&config, &paths, action, mcp_plugin).await
        }
        Some(cli::Command::Mcp { action }) => {
            cmd::mcp::run(
                &config,
                &paths,
                &action,
                absolute_dirs(&cli.add_dir),
                absolute_dirs(&cli.plugin_dir),
            )
            .await
        }
        Some(cli::Command::Health(args)) => {
            let code = cmd::health::run(
                &config,
                &paths,
                &args,
                absolute_dirs(&cli.add_dir),
                absolute_dirs(&cli.plugin_dir),
            )
            .await;
            std::process::exit(code);
        }
        Some(cli::Command::Prompt { action }) => {
            cmd::prompt::run(
                &config,
                &paths,
                &action,
                absolute_dirs(&cli.add_dir),
                absolute_dirs(&cli.plugin_dir),
            )
            .await
        }
        Some(cli::Command::UiPreview { .. })
        | Some(cli::Command::UiInspect { .. })
        | Some(cli::Command::Sessions { .. })
        | Some(cli::Command::Send(_))
        | Some(cli::Command::Ps(_))
        | Some(cli::Command::Detach(_))
        | Some(cli::Command::Plugin { .. })
        | Some(cli::Command::Trust(_))
        | Some(cli::Command::Doc(_))
        | Some(cli::Command::Types(_)) => {
            unreachable!("handled before the core starts")
        }
        Some(cli::Command::ConvertHtml { .. })
        | Some(cli::Command::ConvertImage { .. })
        | Some(cli::Command::McpTestServer)
        | Some(cli::Command::ExecSupervisor { .. }) => {
            unreachable!("handled before the runtime starts")
        }
        Some(cli::Command::Run(args)) => {
            let code = cmd::run::execute(
                *args,
                &config,
                absolute_dirs(&cli.add_dir),
                absolute_dirs(&cli.plugin_dir),
            )
            .await;
            std::process::exit(code);
        }
        #[cfg(feature = "tui")]
        Some(cli::Command::Attach {
            session_id,
            from_seq,
        }) => {
            // Daemon must already be running for attach to make sense —
            // there is no in-memory session for us to join otherwise.
            let launcher = daemon_launcher();
            ensure_daemon(&paths, &launcher).await?;
            let connected = DaemonClient::connect_supervised(
                &paths,
                &launcher,
                Some(version::BUILD_VERSION),
                ClientKind::Tui,
            )
            .await?;
            warn_on_build_mismatch(&connected);
            session_defaults(&connected.client, &config).await?;
            rb_tui::run_attach(
                connected.client,
                session_id,
                from_seq,
                config.paths.config_dir.clone(),
                version::BUILD_VERSION.to_string(),
                crate::bundle::FILES,
            )
            .await
        }
        #[cfg(feature = "tui")]
        None => {
            // Returning reserves input for our old Hello instance. An exec
            // keeps the PID but resets process statics, so restore it first.
            let resume_view = cli
                .resume_view
                .as_deref()
                .map(rb_tui::runtime::resume_view::ResumeView::take)
                .transpose()?;
            if let Some(view) = &resume_view {
                anyhow::ensure!(
                    cli.resume.as_deref() == Some(&view.session_id),
                    "mismatched resume view"
                );
                if let Some(instance) = &view.instance {
                    rb_client::client::restore_instance(instance.parse()?)?;
                }
            }
            let launcher = daemon_launcher();
            ensure_daemon(&paths, &launcher).await?;
            let connected = DaemonClient::connect_supervised(
                &paths,
                &launcher,
                Some(version::BUILD_VERSION),
                ClientKind::Tui,
            )
            .await?;
            warn_on_build_mismatch(&connected);
            let (default_provider, default_model) =
                session_defaults(&connected.client, &config).await?;
            rb_tui::run(
                connected.client,
                rb_tui::runtime::TuiStartArgs {
                    resume: cli.resume,
                    provider: default_provider,
                    model: default_model,
                    config_dir: config.paths.config_dir.clone(),
                    add_dirs: absolute_dirs(&cli.add_dir),
                    plugin_dirs: absolute_dirs(&cli.plugin_dir),
                    build_id: version::BUILD_VERSION.to_string(),
                    bundle: crate::bundle::FILES,
                    self_dev: cli.self_dev,
                    dangerous: cli.dangerous,
                    resume_view,
                },
            )
            .await
        }
        // The headless build links no terminal UI.
        #[cfg(not(feature = "tui"))]
        Some(cli::Command::Attach { .. }) | None => Err(anyhow!(
            "this build has no terminal UI (feature `tui` is off). \
             Use `server`, `sessions` or `run`."
        )),
    }
}

/// The provider and model a new session gets, after the sign-in that
/// provider needs. Login comes first, then the terminal UI opens the session.
#[cfg(feature = "tui")]
async fn session_defaults(client: &DaemonClient, config: &AppConfig) -> Result<(String, String)> {
    let (provider, model) = defaults(client.handshake(), config);
    if provider == "openai-chatgpt" && login_required(client.handshake()) {
        sign_in(client).await?;
    }
    Ok((provider, model))
}

/// The default provider and model the daemon reported. It resolves them
/// from the config and `init.lua` (issue #65). A daemon that predates the
/// fields reports none, and the raw config values stand in.
pub(crate) fn defaults(handshake: Option<&Handshake>, config: &AppConfig) -> (String, String) {
    let reported = handshake.and_then(|h| h.default_provider.clone().zip(h.default_model.clone()));
    reported.unwrap_or_else(|| {
        (
            config.settings.provider.as_str().to_string(),
            config.settings.model.clone(),
        )
    })
}

/// Whether the daemon said `openai-chatgpt` has no stored sign-in. A daemon
/// that predates the field is not asked to sign in.
pub(crate) fn login_required(handshake: Option<&Handshake>) -> bool {
    handshake.and_then(|h| h.login_required).unwrap_or(false)
}

/// Sign in to `openai-chatgpt` through the daemon, which runs the browser
/// flow. Prints the URL to open and waits for the result.
#[cfg(feature = "tui")]
async fn sign_in(client: &DaemonClient) -> Result<()> {
    client
        .send(ClientRequest::ProviderLogin { session_id: None })
        .await?;
    loop {
        match client.next_event().await {
            Some(ServerEvent::ProviderLoginUrl { url }) => {
                println!("Open this URL to sign in to ChatGPT:");
                println!("{url}");
            }
            Some(ServerEvent::ProviderLoginResult { ok: true, .. }) => {
                println!("ChatGPT sign-in complete.");
                return Ok(());
            }
            Some(ServerEvent::ProviderLoginResult {
                ok: false, message, ..
            }) => {
                return Err(anyhow!(
                    "{}",
                    message.unwrap_or_else(|| "ChatGPT sign-in failed".to_string())
                ));
            }
            Some(ServerEvent::Error { message, .. }) => return Err(anyhow!("{message}")),
            Some(_) => {}
            None => return Err(anyhow!("the daemon closed the connection during sign-in")),
        }
    }
}

/// A stale OAuth listener outlives the client that started it, so `server`
/// reports it beside the daemon.
async fn print_auth_login(config: &AppConfig) -> Result<()> {
    if let Some(pid) = rb_providers::auth::auth_login_pid(&config.paths.auth_paths()).await? {
        println!("auth-login pid={pid} port=1455");
    }
    Ok(())
}

/// The daemon's runtime files, all inside the data dir.
pub(crate) fn daemon_paths(config: &AppConfig) -> DaemonPaths {
    let log_dir = &config.paths.logs_dir;
    DaemonPaths {
        data_dir: config.paths.data_dir.clone(),
        socket_path: config.socket_path.clone(),
        pid_path: config.pid_path.clone(),
        lock_path: config.paths.data_dir.join("rustbucket.lock"),
        log_path: log_dir.join("rustbucket.log"),
        stderr_path: log_dir.join("daemon-stderr.log"),
    }
}

/// This binary's `server`. The daemon inherits this client's environment and
/// so resolves the same data and config dirs. Setting them explicitly would
/// export `RUSTBUCKET_DATA_DIR` to every command the daemon runs, and a nested
/// `HOME=$(mktemp -d) rustbucket` would reach the outer daemon.
///
/// The program is looked up at each launch, so a relaunch after the binary
/// was replaced or deleted still finds one, and a `current_exe` failure
/// matters only when a daemon has to start.
pub(crate) fn daemon_launcher() -> DaemonLauncher {
    DaemonLauncher::resolving(
        || Ok(daemon_exe(std::env::current_exe()?, |path| path.exists())),
        ["server"],
    )
}

/// The production daemon explicitly supplies the executable containing the
/// pre-runtime supervisor. Tests and library users retain the plain local
/// backend unless they opt in themselves. Every process it starts carries
/// the tool marker, so `rustbucket server restart` and friends know they run inside
/// this daemon.
pub(crate) fn production_exec(data_dir: &Path) -> Result<Exec> {
    #[cfg(target_os = "linux")]
    let exec = {
        let own = daemon_exe(std::env::current_exe()?, |path| path.exists());
        Exec::with_backend(Arc::new(SupervisedLocalBackend::new(own)))
    };
    #[cfg(not(target_os = "linux"))]
    let exec = Exec::with_backend(Arc::new(LocalBackend));
    Ok(exec.with_wrapper(Arc::new(crate::selfdev_mode::ToolMarker::new(data_dir))))
}

/// How the daemon starts the process that converts web pages: this binary,
/// as the launcher finds it for a daemon, with the hidden subcommand. The
/// tools crate does not know where its host is, so this is where it is told.
fn page_converter() -> Result<HtmlHelper> {
    Ok(HtmlHelper::new(
        daemon_exe(std::env::current_exe()?, |path| path.exists()),
        ["convert-html"],
    ))
}

/// How the daemon starts the process that decodes images: this binary with
/// the other hidden subcommand. Every image it takes in goes through it, so
/// that no decoder runs in the daemon.
fn image_converter() -> Result<rb_agent::images::ImageHelper> {
    Ok(rb_agent::images::ImageHelper::new(
        daemon_exe(std::env::current_exe()?, |path| path.exists()),
        ["convert-image"],
    ))
}

/// Start the daemon unless it runs, after checking that its socket path can
/// be bound at all.
pub(crate) async fn ensure_daemon(paths: &DaemonPaths, launcher: &DaemonLauncher) -> Result<()> {
    check_socket_path_len(&paths.socket_path)?;
    rb_client::daemon::ensure_daemon_running(paths, launcher).await
}

/// Connect for a command that runs before or without a terminal UI, warning
/// on stderr when the daemon is another build.
pub(crate) async fn connect_checked(socket_path: &Path, kind: ClientKind) -> Result<DaemonClient> {
    let connected = DaemonClient::connect(socket_path, Some(version::BUILD_VERSION), kind).await?;
    warn_on_build_mismatch(&connected);
    Ok(connected.client)
}

fn warn_on_build_mismatch(connected: &Connected) {
    if connected.build_matches == Some(false)
        && let Some(version) = &connected.daemon_version
    {
        let client_version = version::BUILD_VERSION;
        eprintln!(
            "WARNING: daemon version ({version}) != client version ({client_version}).\n\
             Run `rustbucket server restart` to switch builds and keep sessions."
        );
    }
}

/// Suffix the kernel appends to `/proc/self/exe` once the file was unlinked
/// or replaced, as `cargo build` and `cargo install` do on an upgrade.
const DELETED_SUFFIX: &[u8] = b" (deleted)";

/// The program that starts a daemon for this client.
///
/// `current_exe` reads `<path> (deleted)` after the binary was replaced.
/// That path does not exist, so launching it fails until some other process
/// starts a daemon. The new build sits at the path without the suffix, and
/// a daemon of the new build is what a replaced binary wants. When even that
/// is gone, `/proc/self/exe` still runs the image this client runs.
pub(crate) fn daemon_exe(current: PathBuf, exists: impl Fn(&Path) -> bool) -> PathBuf {
    if exists(&current) {
        return current;
    }
    if let Some(live) = current.as_os_str().as_bytes().strip_suffix(DELETED_SUFFIX) {
        let live = PathBuf::from(OsStr::from_bytes(live));
        if exists(&live) {
            return live;
        }
    }
    let own_image = PathBuf::from("/proc/self/exe");
    if exists(&own_image) {
        return own_image;
    }
    current
}

/// This binary as a program to start: [`daemon_exe`] of `current_exe`. A
/// supervisor, a restart worker and a relaunched daemon all start from it,
/// so a rebuild of the running binary's path never makes them fail ENOENT.
pub(crate) fn own_exe() -> Result<PathBuf> {
    Ok(daemon_exe(std::env::current_exe()?, |path| path.exists()))
}

/// The image this process runs, as a program to start. A handoff supervisor
/// must speak the running daemon's control protocol, so after a rebuild
/// replaced the daemon's path it runs `/proc/self/exe`, the old image, and
/// not the new build that [`own_exe`] would pick.
pub(crate) fn running_image() -> Result<PathBuf> {
    Ok(running_image_of(std::env::current_exe()?, |path| {
        path.exists()
    }))
}

fn running_image_of(current: PathBuf, exists: impl Fn(&Path) -> bool) -> PathBuf {
    if exists(&current) {
        current
    } else {
        PathBuf::from("/proc/self/exe")
    }
}

/// Bytes a Unix socket path may hold, counting the terminating NUL
/// (`sizeof(sockaddr_un.sun_path)`).
#[cfg(target_os = "linux")]
const SUN_PATH_MAX: usize = 108;
#[cfg(not(target_os = "linux"))]
const SUN_PATH_MAX: usize = 104;

/// Fail before spawning when the socket path cannot be bound. The kernel
/// rejects it with an error that says nothing about the length.
fn check_socket_path_len(path: &Path) -> Result<()> {
    let len = path.as_os_str().len();
    if len < SUN_PATH_MAX {
        return Ok(());
    }
    Err(anyhow!(
        "the daemon socket path is {len} bytes, over the Unix limit of {} bytes: {}\n\
         Set RUSTBUCKET_DATA_DIR to a shorter directory (for example /tmp/rb), \
         since the socket lives inside it.",
        SUN_PATH_MAX - 1,
        path.display()
    ))
}

/// The `--add-dir` paths as absolute strings. The daemon's working directory
/// is not the client's, so a relative path has to be resolved here.
fn absolute_dirs(dirs: &[std::path::PathBuf]) -> Vec<String> {
    dirs.iter()
        .map(|dir| {
            std::path::absolute(dir)
                .unwrap_or_else(|_| dir.clone())
                .to_string_lossy()
                .to_string()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_converter_is_this_binary_with_its_hidden_subcommand() {
        let own = daemon_exe(std::env::current_exe().unwrap(), |path| path.exists());
        assert_eq!(
            page_converter().unwrap(),
            HtmlHelper::new(own, ["convert-html"])
        );
    }

    #[test]
    fn the_image_converter_is_this_binary_with_its_hidden_subcommand() {
        let own = daemon_exe(std::env::current_exe().unwrap(), |path| path.exists());
        assert_eq!(
            image_converter().unwrap(),
            rb_agent::images::ImageHelper::new(own, ["convert-image"])
        );
    }

    #[test]
    fn add_dir_paths_become_absolute() {
        let cwd = std::env::current_dir().unwrap();
        let dirs = absolute_dirs(&[PathBuf::from("rel/dir"), PathBuf::from("/abs/dir")]);
        assert_eq!(dirs[0], cwd.join("rel/dir").to_string_lossy());
        assert_eq!(dirs[1], "/abs/dir");
    }

    // Regression: after a rebuild replaced the binary, `current_exe` named
    // `<path> (deleted)` and every launch failed with ENOENT.
    #[test]
    fn a_replaced_binary_launches_the_new_build_at_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("rustbucket");
        std::fs::write(&live, b"new build").unwrap();
        let mut stale = live.clone().into_os_string();
        stale.push(" (deleted)");
        assert_eq!(daemon_exe(PathBuf::from(stale), |p| p.exists()), live);
    }

    #[test]
    fn a_binary_that_is_gone_falls_back_to_this_process_image() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir.path().join("rustbucket (deleted)");
        assert_eq!(
            daemon_exe(stale, |p| p == Path::new("/proc/self/exe")),
            PathBuf::from("/proc/self/exe")
        );
    }

    // Regression: the self-dev supervisor spawned `current_exe`, which reads
    // `<path> (deleted)` once cargo rebuilt the daemon's binary, and the
    // first reload failed with ENOENT.
    #[test]
    fn a_supervisor_of_a_replaced_daemon_runs_the_old_image() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("rustbucket");
        std::fs::write(&live, b"new build").unwrap();
        let mut stale = live.into_os_string();
        stale.push(" (deleted)");
        assert_eq!(
            running_image_of(PathBuf::from(stale), |p| p.exists()),
            PathBuf::from("/proc/self/exe")
        );
        let current = std::env::current_exe().unwrap();
        assert_eq!(running_image_of(current.clone(), |p| p.exists()), current);
    }

    #[test]
    fn an_existing_path_is_used_as_is() {
        let dir = tempfile::tempdir().unwrap();
        let odd = dir.path().join("rustbucket (deleted)");
        std::fs::write(&odd, b"a file that really has this name").unwrap();
        assert_eq!(daemon_exe(odd.clone(), |p| p.exists()), odd);
    }

    #[test]
    fn a_long_socket_path_is_refused_with_the_limit_the_path_and_the_fix() {
        let long = PathBuf::from(format!("/tmp/{}/rustbucket.sock", "d".repeat(120)));
        let message = check_socket_path_len(&long).unwrap_err().to_string();
        assert!(
            message.contains(&format!("{} bytes", SUN_PATH_MAX - 1)),
            "{message}"
        );
        assert!(message.contains(long.to_str().unwrap()), "{message}");
        assert!(message.contains("RUSTBUCKET_DATA_DIR"), "{message}");
    }

    #[test]
    fn the_limit_is_exact() {
        let at = |len: usize| PathBuf::from("x".repeat(len));
        assert!(check_socket_path_len(&at(SUN_PATH_MAX - 1)).is_ok());
        assert!(check_socket_path_len(&at(SUN_PATH_MAX)).is_err());
    }

    // Regression: the launcher set RUSTBUCKET_DATA_DIR and RUSTBUCKET_CONFIG_DIR
    // on the daemon, which passed them to every shell command it ran.
    #[test]
    fn the_daemon_gets_no_environment_of_its_own() {
        assert!(daemon_launcher().env.is_empty());
    }

    // Regression: the launcher read `current_exe` once at startup, so a
    // reconnect after the binary was deleted spawned a path that was gone.
    #[test]
    fn the_launcher_looks_up_this_binary_at_each_launch() {
        assert!(matches!(
            daemon_launcher().program,
            rb_client::daemon::DaemonProgram::Resolve(_)
        ));
    }

    /// A daemon that welcomes the client with what `handshake` reports and
    /// answers a sign-in with `login`, and hands every `ProviderLogin` it
    /// gets to the test.
    #[cfg(feature = "tui")]
    async fn fake_daemon(
        handshake: ServerEvent,
        login: Vec<ServerEvent>,
    ) -> (
        rb_testing::TestDir,
        DaemonClient,
        tokio::sync::mpsc::UnboundedReceiver<ClientRequest>,
    ) {
        use rb_ipc::{ClientMessage, ServerMessage, Welcome};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let dir = rb_testing::TestDir::new();
        let socket = dir.socket("d.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (logins, received) = tokio::sync::mpsc::unbounded_channel();
        let ServerEvent::VersionInfo {
            version,
            protocol,
            default_provider,
            default_model,
            login_required,
            ..
        } = handshake
        else {
            panic!("the handshake is a VersionInfo");
        };
        let welcome = ServerMessage::Welcome(Welcome {
            protocol: protocol.unwrap_or(rb_ipc::PROTOCOL_VERSION),
            version,
            default_provider,
            default_model,
            requested_provider: None,
            login_required,
            plugins: None,
        });
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let reply = match rb_ipc::decode_line(&line).unwrap() {
                    ClientMessage::Hello(_) => welcome.clone(),
                    ClientMessage::Request { id, request } => {
                        let events = match &request {
                            ClientRequest::ProviderLogin { .. } => {
                                let _ = logins.send(request);
                                login.clone()
                            }
                            _ => Vec::new(),
                        };
                        ServerMessage::Reply { id, events }
                    }
                };
                let line = rb_ipc::encode_line(&reply).unwrap();
                write.write_all(line.as_bytes()).await.unwrap();
            }
        });
        let client = DaemonClient::connect_quiet(&socket).await.unwrap();
        (dir, client, received)
    }

    #[cfg(feature = "tui")]
    fn handshake(login_required: Option<bool>) -> ServerEvent {
        ServerEvent::VersionInfo {
            version: "0.1.0+test".to_string(),
            active_turns: Some(0),
            attached_clients: Some(1),
            protocol: Some(rb_ipc::PROTOCOL_VERSION),
            default_provider: Some("openai-chatgpt".to_string()),
            default_model: Some("gpt-5".to_string()),
            login_required,
        }
    }

    #[cfg(feature = "tui")]
    fn login_result(ok: bool, message: Option<&str>) -> ServerEvent {
        ServerEvent::ProviderLoginResult {
            provider: "openai-chatgpt".to_string(),
            ok,
            message: message.map(str::to_string),
        }
    }

    #[cfg(feature = "tui")]
    #[tokio::test]
    async fn a_default_provider_without_its_sign_in_signs_in_through_the_daemon_first() {
        let login = vec![
            ServerEvent::ProviderLoginUrl {
                url: "https://auth.example/authorize".to_string(),
            },
            login_result(true, None),
        ];
        let (_dir, client, mut logins) = fake_daemon(handshake(Some(true)), login).await;
        let config = rb_engine_testing::fake_config();

        let defaults = session_defaults(&client, &config).await.expect("signed in");

        assert_eq!(
            defaults,
            ("openai-chatgpt".to_string(), "gpt-5".to_string())
        );
        assert!(matches!(
            logins.try_recv(),
            Ok(ClientRequest::ProviderLogin { session_id: None })
        ));
    }

    #[cfg(feature = "tui")]
    #[tokio::test]
    async fn a_failed_sign_in_stops_the_client_with_the_daemons_reason() {
        let login = vec![login_result(false, Some("the browser flow timed out"))];
        let (_dir, client, _logins) = fake_daemon(handshake(Some(true)), login).await;
        let config = rb_engine_testing::fake_config();

        let error = session_defaults(&client, &config).await.unwrap_err();

        assert!(error.to_string().contains("timed out"), "{error}");
    }

    #[cfg(feature = "tui")]
    #[tokio::test]
    async fn no_sign_in_when_the_daemon_reports_one_stored() {
        let (_dir, client, mut logins) = fake_daemon(handshake(Some(false)), Vec::new()).await;
        let config = rb_engine_testing::fake_config();

        let defaults = session_defaults(&client, &config).await.expect("defaults");

        assert_eq!(defaults.0, "openai-chatgpt");
        assert!(logins.try_recv().is_err(), "no ProviderLogin was sent");
    }

    #[test]
    fn a_daemon_without_the_defaults_leaves_the_config_values() {
        let config = rb_engine_testing::fake_config();
        assert_eq!(
            defaults(None, &config),
            (
                config.settings.provider.as_str().to_string(),
                config.settings.model.clone()
            )
        );
        assert!(!login_required(None));
    }

    #[tokio::test]
    async fn ensure_daemon_refuses_a_long_data_dir_before_spawning() {
        let dir = tempfile::tempdir().unwrap();
        let paths = DaemonPaths {
            data_dir: dir.path().to_path_buf(),
            socket_path: dir.path().join("s".repeat(150)).join("rustbucket.sock"),
            pid_path: dir.path().join("rustbucket.pid"),
            lock_path: dir.path().join("rustbucket.lock"),
            log_path: dir.path().join("logs/rustbucket.log"),
            stderr_path: dir.path().join("logs/daemon-stderr.log"),
        };
        let launcher = DaemonLauncher::new("/nonexistent/rustbucket", ["server"]);
        let message = ensure_daemon(&paths, &launcher)
            .await
            .unwrap_err()
            .to_string();
        assert!(message.contains("Unix limit"), "{message}");
        assert!(!dir.path().join("logs").exists(), "nothing was spawned");
    }
}
