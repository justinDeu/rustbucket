//! `Engine`: the daemon's state and its constructor, with the accessors
//! the daemon reads it through.

use crate::config::{Paths, Settings};
use crate::providers::Providers;
use crate::sessions::Sessions;
use crate::settings::EngineSettings;
use crate::{TeamRuntime, build_tool_registry};
use anyhow::Result;
use rb_agent::hooks::Hooks;
use rb_agent::host::PendingApprovals;
use rb_agent::session::SessionLog;
use rb_agent::session::store::SessionStore;
use rb_agent::turn::HeldCall;
use rb_providers::ProviderKinds;
use rb_tools::ToolSet;
use rb_tools::exec::Exec;
use rb_tools::jobs::JobManager;
use rb_tools::web_fetch::HtmlHelper;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

/// How long the daemon without clients keeps its background jobs. Long enough
/// for a client to reconnect after a dropped socket.
const JOB_DETACH_GRACE: std::time::Duration = std::time::Duration::from_secs(15);

/// Daemon state. Every method takes `&self`; mutation is scoped through
/// the per-field locks below so two requests on different sessions
/// never serialize on a global mutex.
pub struct Engine {
    bootstrap_pending: std::sync::atomic::AtomicBool,
    pub(crate) lifecycle: Arc<crate::handoff::Lifecycle>,
    /// The host that runs swaps and the latest outcome each session saw.
    /// See [`crate::handoff`].
    pub(crate) swaps: crate::handoff::Swaps,
    /// Where the engine reads and writes.
    pub(crate) paths: Paths,
    /// How it behaves: the settings in effect. See [`EngineSettings`].
    pub(crate) settings: EngineSettings,
    /// The daemon VM: it evaluated `init.lua` for the provider base, and a
    /// provider's key function (`rb.auth.fn`) runs in it when a key is
    /// needed, so it lives until the engine ends or a reload replaces it. See
    /// [`DaemonVm`].
    pub(crate) daemon_vm: std::sync::RwLock<Arc<crate::script::daemon_vm::DaemonVm>>,
    /// The build the daemon runs, as `daemon.start` tells it. Set by
    /// [`Engine::announce_daemon_start`].
    pub(crate) daemon_version: std::sync::Mutex<Option<String>>,
    /// Held for the whole of a daemon script reload, so two reloads, or a
    /// reload and a dead VM's replacement, never interleave their swaps.
    pub(crate) daemon_reload: tokio::sync::Mutex<()>,
    /// Sessions whose files changed after another session's `/reload`, and
    /// that reload when no turn runs: see [`Engine::follow_reload`].
    /// Each maps to the fingerprint the session's VM was built from.
    pub(crate) reload_pending:
        std::sync::Mutex<std::collections::HashMap<String, crate::config_reload::PendingReload>>,
    /// A test's gate in a rebuild, between building the fresh runtime and
    /// publishing it: the rebuild says it got there and waits to be let go.
    #[cfg(test)]
    pub(crate) rebuild_gate:
        std::sync::Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    /// Held across a config reload, so two reloads never interleave.
    pub(crate) config_reload: tokio::sync::Mutex<()>,
    pub(crate) store: Arc<SessionStore>,
    /// Where the engine saves sessions. The store itself unless a host
    /// wrapped it with [`EngineBuilder::session_log`]. Every save of the
    /// engine and of its turns goes through it. Reads, renames and deletes
    /// go to `store`.
    pub(crate) log: Arc<dyn SessionLog>,
    /// The provider subsystem: registry, registrations, catalog, each
    /// session's provider and what the providers told the daemon. See
    /// [`Providers`].
    pub(crate) providers: Providers,
    /// The live sessions: records, runtimes, buses, origins and mode
    /// order. See [`Sessions`].
    pub(crate) sessions: Arc<Sessions>,
    /// Every session's monitors. See [`crate::jobs::Monitors`].
    pub(crate) monitors: crate::jobs::Monitors,
    pub(crate) loops: crate::loops::Loops,
    pub(crate) peers: crate::peers::Peers,
    pub(crate) pending_approvals: PendingApprovals,
    /// Runtime team subsystem: teams, mailboxes and held tools. See
    /// [`TeamRuntime`].
    pub(crate) team_runtime: Arc<TeamRuntime>,
    tools: ToolSet,
    pub(crate) host_tools: Vec<Arc<dyn rb_tools::Tool>>,
    /// Child agents: their runs and cancel tree. See
    /// [`SpawnService`].
    pub(crate) spawns: Arc<crate::spawn::SpawnService>,
    pub(crate) child_mailboxes: Mutex<HashMap<String, Arc<crate::child_steering::Mailbox>>>,
    /// Each session's turn slot: a monitor wake, a queued message and a
    /// client's turn never run two agent loops over one transcript. See
    /// [`crate::turns::slot`].
    pub(crate) turn_slots: Arc<crate::turns::TurnSlots>,
    /// Every session's queue of notes for the model, and its wakes. See
    /// [`crate::inject`].
    pub(crate) injects: crate::inject::Injects,
    /// Every session's news epoch, which its `wait` watches and every store
    /// moves when it takes news. See [`crate::turns::Inbox`].
    pub(crate) inbox: Arc<crate::turns::Inbox>,
    /// Every session's queue of user input.
    pub(crate) inputs: crate::turns::Queues,
    /// Background shell jobs of every session. A job ends with its session
    /// and with the daemon; see [`rb_tools::jobs`].
    pub(crate) jobs: Arc<JobManager>,
    pub(crate) development: Arc<crate::development::Development>,
    /// Connected clients, whichever sessions they watch. See
    /// [`Engine::register_client`].
    pub(crate) clients: std::sync::atomic::AtomicUsize,
    /// Milliseconds the daemon may have no client before its jobs stop. See
    /// [`Engine::stop_jobs_if_abandoned`].
    pub(crate) job_detach_grace_ms: std::sync::atomic::AtomicU64,
    /// Hooks the host built the engine with. They run first, ahead of the
    /// command hooks and the Lua handlers, in every session's hooks.
    pub(crate) rust_hooks: Vec<Arc<dyn Hooks>>,
    /// Every session's MCP servers. See [`crate::mcp`].
    pub(crate) mcp: crate::mcp::McpHub,
    /// Approvals that calls from MCP clients wait on. See [`crate::mcp::host`].
    pub(crate) served_approvals: crate::mcp::host::ServedApprovals,
    /// Tells MCP clients that a session's served tools changed.
    pub(crate) served_changes: crate::mcp::host::ServedChanges,
    /// How tools start the process that converts web pages, when the host
    /// named one. Put in every call's tool state. See [`Engine::with_host_values`].
    pub(crate) html_helper: Option<HtmlHelper>,
    /// Milliseconds a cancelled tool call gets to wind down, when a test set
    /// it; zero is the executor's own grace.
    pub(crate) cancel_grace_ms: std::sync::atomic::AtomicU64,
    /// What turns the images a session takes in into what its provider takes.
    /// None when the host named no helper: every image is refused.
    pub(crate) image_converter: Option<Arc<dyn rb_agent::images::ImageConverter>>,
    /// Where every process the engine starts for a session begins: tool
    /// calls, background jobs, monitor checks, command hooks and stdio MCP
    /// servers. See [`rb_tools::exec`].
    pub(crate) exec: Exec,
    /// File snapshots for rewind, one shadow git repository per workspace
    /// under the data directory. See [`rb_tools::snapshots`] and
    /// [`crate::snapshots`].
    pub(crate) snapshots: std::sync::Arc<rb_tools::snapshots::Snapshots>,
    /// One lock per root session, held across an isolated workspace's
    /// count and note. See [`crate::spawn::worktrees`].
    pub(crate) worktree_locks: crate::spawn::worktrees::WorktreeLocks,
    /// The plugins the host built in, the lowest root of every plugin set.
    pub(crate) bundled_plugins: Vec<crate::plugins::Candidate>,
    /// Plugin directories the daemon VM loads besides the client set. See
    /// [`EngineBuilder::daemon_plugin_dirs`].
    pub(crate) daemon_plugin_dirs: Vec<std::path::PathBuf>,
    /// Who runs a session's turns, by the kind of its provider entry. See
    /// [`EngineBuilder::turn_backend`].
    pub(crate) turn_backends: crate::turns::TurnBackends,
    /// Replaces a session VM the watchdog declared dead. See
    /// [`crate::vm_watch`].
    pub(crate) vm_watch: Arc<crate::vm_watch::VmWatch>,
    /// The questions waiting for the user. See [`crate::questions`].
    pub(crate) questions: Arc<crate::questions::Questions>,
    /// The latest payload each plugin's daemon half sent its UI half. See
    /// [`crate::plugin_channel`].
    pub(crate) plugin_payloads: crate::plugins::payloads::Payloads,
    /// Payloads kept whose send waits for the session's bus.
    pub(crate) plugin_unsent: Arc<crate::plugin_channel::Unsent>,
    /// Told of every payload kept, for the test harness.
    pub(crate) plugin_tap: std::sync::RwLock<Option<crate::plugin_channel::PluginTap>>,
    /// Each top-level session's read of its working directory's git
    /// repository, for the status line. See [`crate::git_watch`].
    pub(crate) git_watches: crate::git_watch::GitWatches,
}

// Futures all over this crate hold `&Engine` or `Arc<Engine>` across awaits,
// and rustc proves `Engine: Send + Sync` for each of them by walking every
// field type again. Declared impls stop that walk here. Measured: adding a
// field to `status::StatusTracker` rebuilt rb-engine in 21 s with the derived
// impls and 11.2 s with these. A field in `handoff::Lifecycle`: 27 s and 19 s.
//
// SAFETY: `engine_fields_are_send_sync` names every field (a new one fails
// to compile until it is listed, and a listed one left unchecked is an
// unused variable, a warning the gate denies) and requires each to be Send
// and Sync, which is exactly what the derived impls would require.
unsafe impl Send for Engine {}
unsafe impl Sync for Engine {}

const _: fn(&Engine) = engine_fields_are_send_sync;

fn engine_fields_are_send_sync(engine: &Engine) {
    fn send_sync<T: Send + Sync + ?Sized>(_: &T) {}
    let Engine {
        bootstrap_pending,
        lifecycle,
        swaps,
        paths,
        settings,
        daemon_vm,
        daemon_version,
        daemon_reload,
        reload_pending,
        #[cfg(test)]
        rebuild_gate,
        config_reload,
        providers,
        store,
        log,
        sessions,
        monitors,
        loops,
        peers,
        pending_approvals,
        team_runtime,
        tools,
        host_tools,
        spawns,
        child_mailboxes,
        turn_slots,
        injects,
        inbox,
        inputs,
        jobs,
        development,
        clients,
        job_detach_grace_ms,
        rust_hooks,
        mcp,
        served_approvals,
        served_changes,
        html_helper,
        cancel_grace_ms,
        image_converter,
        exec,
        snapshots,
        worktree_locks,
        bundled_plugins,
        daemon_plugin_dirs,
        turn_backends,
        vm_watch,
        questions,
        plugin_payloads,
        plugin_unsent,
        plugin_tap,
        git_watches,
    } = engine;
    send_sync(bootstrap_pending);
    send_sync(lifecycle);
    send_sync(swaps);
    send_sync(paths);
    send_sync(settings);
    send_sync(daemon_vm);
    send_sync(daemon_version);
    send_sync(daemon_reload);
    send_sync(reload_pending);
    send_sync(config_reload);
    #[cfg(test)]
    send_sync(rebuild_gate);
    send_sync(providers);
    send_sync(store);
    send_sync(log);
    send_sync(sessions);
    send_sync(monitors);
    send_sync(loops);
    send_sync(peers);
    send_sync(pending_approvals);
    send_sync(team_runtime);
    send_sync(tools);
    send_sync(host_tools);
    send_sync(spawns);
    send_sync(child_mailboxes);
    send_sync(turn_slots);
    send_sync(injects);
    send_sync(inbox);
    send_sync(inputs);
    send_sync(jobs);
    send_sync(development);
    send_sync(clients);
    send_sync(job_detach_grace_ms);
    send_sync(rust_hooks);
    send_sync(mcp);
    send_sync(served_approvals);
    send_sync(served_changes);
    send_sync(html_helper);
    send_sync(cancel_grace_ms);
    send_sync(image_converter);
    send_sync(exec);
    send_sync(snapshots);
    send_sync(worktree_locks);
    send_sync(bundled_plugins);
    send_sync(daemon_plugin_dirs);
    send_sync(turn_backends);
    send_sync(vm_watch);
    send_sync(questions);
    send_sync(plugin_payloads);
    send_sync(plugin_unsent);
    send_sync(plugin_tap);
    send_sync(git_watches);
}

/// Builds an [`Engine`] from where it reads and writes and how it behaves.
/// A host builds both values itself, or takes them from `AppConfig::load`.
pub struct EngineBuilder {
    initially_dormant: bool,
    paths: Paths,
    settings: Settings,
    provider_kinds: Option<ProviderKinds>,
    hooks: Vec<Arc<dyn Hooks>>,
    spawn_backend: Option<Arc<dyn crate::spawn::SpawnBackend>>,
    html_helper: Option<HtmlHelper>,
    image_converter: Option<ImageConversion>,
    exec: Exec,
    session_log: Option<SessionLogWrap>,
    store_probe: Option<Arc<dyn rb_agent::session::store::ReadProbe>>,
    pub(crate) bundled_plugins: Vec<crate::plugins::Candidate>,
    daemon_plugin_dirs: Vec<std::path::PathBuf>,
    turn_backends: crate::turns::TurnBackends,
    host_tools: Vec<Arc<dyn rb_tools::Tool>>,
}

/// How the builder was told to convert images. A helper is started through
/// the engine's [`Exec`] as it stands when the engine is built, so the order
/// of [`EngineBuilder::exec`] and [`EngineBuilder::image_helper`] does not
/// decide whether a sandbox wrapper sees the converter.
enum ImageConversion {
    Helper(rb_agent::images::ImageHelper),
    Converter(Arc<dyn rb_agent::images::ImageConverter>),
}

/// Builds the engine's [`SessionLog`] around its store.
type SessionLogWrap = Box<dyn FnOnce(Arc<SessionStore>) -> Arc<dyn SessionLog>>;

impl EngineBuilder {
    /// Add a composition-root tool to top-level sessions only.
    pub fn host_tool(mut self, tool: Arc<dyn rb_tools::Tool>) -> Self {
        self.host_tools.push(tool);
        self
    }

    /// Fence script effects before evaluating configuration. Registration is
    /// still allowed; external effects must live in daemon.start handlers.
    /// The returned engine remains closed until reopen_handoff(1).
    pub fn initially_dormant(mut self) -> Self {
        self.initially_dormant = true;
        self
    }

    /// Where processes start: the backend and the wrappers that rewrite every
    /// process the engine runs for a session. A sandbox launcher is a wrapper
    /// and a remote runner a backend. Without this call processes start on
    /// this machine as they are.
    pub fn exec(mut self, exec: Exec) -> Self {
        self.exec = exec;
        self
    }

    /// Save sessions through a log of the host's own. `wrap` gets the
    /// engine's store and returns the log every save goes through: the
    /// store itself, or a log that saves to the store and somewhere else
    /// too. Without this call saves go straight to the store.
    pub fn session_log(
        mut self,
        wrap: impl FnOnce(Arc<SessionStore>) -> Arc<dyn SessionLog> + 'static,
    ) -> Self {
        self.session_log = Some(Box::new(wrap));
        self
    }

    /// Tell `probe` of every session log the engine's store opens to read.
    /// A test counts the reads an operation makes with it.
    pub fn store_probe(mut self, probe: Arc<dyn rb_agent::session::store::ReadProbe>) -> Self {
        self.store_probe = Some(probe);
        self
    }

    /// Run the turns of sessions whose provider entry has kind `kind` on
    /// `backend`, in place of the loop of `rb-agent`. This is for a program
    /// that owns its whole loop. The daemon still keeps the session, judges
    /// every tool call and serves the tools. A kind with no backend runs the
    /// loop of `rb-agent`.
    pub fn turn_backend(
        mut self,
        kind: &str,
        backend: Arc<dyn rb_agent::backend::TurnBackend>,
    ) -> Self {
        self.turn_backends.register(kind, backend);
        self
    }

    /// The command that converts a web page in a process of its own. Tools
    /// never learn where the host's binary is, so the host says how to start
    /// it. Without one `web_fetch` reads pages as plain text.
    pub fn html_helper(mut self, helper: HtmlHelper) -> Self {
        self.html_helper = Some(helper);
        self
    }

    /// The command that converts an image in a process of its own, as the
    /// daemon starts it through the engine's [`Exec`]. Without one, or
    /// [`EngineBuilder::image_converter`], every image is refused: decoding
    /// one is not done in the daemon.
    pub fn image_helper(mut self, helper: rb_agent::images::ImageHelper) -> Self {
        self.image_converter = Some(ImageConversion::Helper(helper));
        self
    }

    /// Convert images with `converter`. [`rb_agent::images::InlineConverter`]
    /// runs the decoder in the daemon's own process, which only a test or a
    /// host with no hostile input should do.
    pub fn image_converter(mut self, converter: Arc<dyn rb_agent::images::ImageConverter>) -> Self {
        self.image_converter = Some(ImageConversion::Converter(converter));
        self
    }

    /// The kinds of provider entry the engine can build. A host registers
    /// a kind of its own on top of [`ProviderKinds::builtin_in`]. Without
    /// this call the engine has the three built-in kinds.
    pub fn provider_kinds(mut self, kinds: ProviderKinds) -> Self {
        self.provider_kinds = Some(kinds);
        self
    }

    /// Resolve the provider registry and the default model, and build the
    /// engine. Fails when the bundled provider catalog does not load.
    pub fn build(mut self) -> Result<Engine> {
        crate::tools::declare_host_tools();
        let kinds = self
            .provider_kinds
            .take()
            .unwrap_or_else(|| ProviderKinds::builtin_in(&self.paths.cache_dir));
        Engine::new(self, kinds)
    }

    /// Load each directory as a plugin of the session origin into the daemon
    /// VM too, so its `service/` half runs there. A host that builds an engine
    /// to try one plugin (`rustbucket plugin test`) names the plugin's directory. The
    /// daemon of a person's own use has no call for this: it loads the
    /// bundled, installed and user plugins.
    pub fn daemon_plugin_dirs(mut self, dirs: Vec<std::path::PathBuf>) -> Self {
        self.daemon_plugin_dirs = dirs;
        self
    }

    /// Run child agents on `backend` instead of as sessions of the engine:
    /// in a container, over SSH, in another worktree. The engine still
    /// decides every spawn and keeps its run.
    pub fn spawn_backend(mut self, backend: Arc<dyn crate::spawn::SpawnBackend>) -> Self {
        self.spawn_backend = Some(backend);
        self
    }

    /// Add Rust hooks, which run before the command hooks and the Lua
    /// handlers of every session, in the order added.
    pub fn hooks(mut self, hooks: Arc<dyn Hooks>) -> Self {
        self.hooks.push(hooks);
        self
    }
}

impl Engine {
    pub fn builder(paths: Paths, settings: Settings) -> EngineBuilder {
        EngineBuilder {
            initially_dormant: false,
            paths,
            settings,
            provider_kinds: None,
            hooks: Vec::new(),
            spawn_backend: None,
            html_helper: None,
            image_converter: None,
            exec: Exec::local(),
            session_log: None,
            store_probe: None,
            bundled_plugins: Vec::new(),
            daemon_plugin_dirs: Vec::new(),
            turn_backends: crate::turns::TurnBackends::default(),
            host_tools: Vec::new(),
        }
    }

    fn new(builder: EngineBuilder, provider_kinds: ProviderKinds) -> Result<Self> {
        let EngineBuilder {
            initially_dormant,
            paths,
            settings,
            hooks: rust_hooks,
            spawn_backend,
            html_helper,
            image_converter,
            exec,
            session_log,
            store_probe,
            bundled_plugins,
            daemon_plugin_dirs,
            turn_backends,
            host_tools,
            provider_kinds: _,
        } = builder;
        // Earlier builds spread the data dir over one file per feature. Copy
        // them into secrets.json and state.json before anything reads. A
        // dormant handoff candidate writes nothing before the commit: it
        // copies in `finish_dormant_start`, and the old daemon, which may
        // still serve and may be rolled back to, sees no new file until then.
        if !initially_dormant {
            crate::config::migrate::move_old_files(&paths);
        }
        let image_converter = image_converter.map(|conversion| match conversion {
            ImageConversion::Helper(helper) => Arc::new(rb_agent::images::ProcessConverter::new(
                exec.clone(),
                helper,
            ))
                as Arc<dyn rb_agent::images::ImageConverter>,
            ImageConversion::Converter(converter) => converter,
        });
        // Sessions of the layout before the session directories keep their
        // tool output and plans in these. The store moves them once.
        let store = paths.session_store();
        let store = Arc::new(match store_probe {
            Some(probe) => store.with_probe(probe),
            None => store,
        });
        let log = match session_log {
            Some(wrap) => wrap(store.clone()),
            None => store.clone(),
        };
        // Read the models.dev registry while the VM builds. If the VM's
        // `rb.opt.models` names another registry, the catalog reads that one.
        let registry_read = crate::providers::RegistryRead::start(settings.models_source(&paths));
        // Resolve the provider registry exactly once at startup (built-ins +
        // init.lua), by building the daemon VM, the one VM boot makes. A
        // failure to build it is a startup failure: fail fast so a broken
        // provider config surfaces immediately rather than per lookup. The
        // default provider is built from what the VM declared, so init.lua
        // is not evaluated a second time.
        let daemon_vm = Arc::new(crate::script::daemon_vm::DaemonVm::build_bootstrap(
            &paths,
            &bundled_plugins,
            &daemon_plugin_dirs,
            &exec,
            initially_dormant,
        )?);
        // The VM reads the engine's sessions through the handle the
        // watchdog keeps, which finds the engine once something holds it in
        // an `Arc`.
        let lifecycle = Arc::new(crate::handoff::Lifecycle::default());
        if !initially_dormant {
            daemon_vm.host().bind_lifecycle(&lifecycle);
        }
        let vm_watch: Arc<crate::vm_watch::VmWatch> = Arc::default();
        crate::daemon_events::bind_daemon_sessions(daemon_vm.host(), vm_watch.clone());
        let loaded = daemon_vm.provider_load();
        let pre_lua_settings = settings.clone();
        let mut settings = settings;
        loaded.options.apply(&mut settings);
        // The catalog is built on a thread of its own from here: nothing on
        // the way to accepting connections reads it.
        let providers = Providers::boot(
            &paths,
            &settings,
            loaded,
            provider_kinds,
            initially_dormant,
            registry_read,
        );

        let inbox = Arc::new(crate::turns::Inbox::default());
        let spawns = Arc::new(crate::spawn::SpawnService::new(
            settings.max_spawn_depth,
            spawn_backend,
            inbox.clone(),
        ));
        let tools = build_tool_registry(paths.skill_roots());

        let snapshots = std::sync::Arc::new(rb_tools::snapshots::Snapshots::new(
            exec.clone(),
            paths.data_dir.join("snapshots"),
            std::env::var_os("HOME").map(std::path::PathBuf::from),
        ));
        let mcp = crate::mcp::McpHub::new(&paths);
        let development = crate::development::Development::open_bootstrap(
            paths.data_dir.join("development"),
            initially_dormant,
        )?;
        let git_watches = crate::git_watch::GitWatches::new(exec.clone());
        let engine = Self {
            bootstrap_pending: std::sync::atomic::AtomicBool::new(initially_dormant),
            lifecycle,
            swaps: crate::handoff::Swaps::default(),
            paths,
            settings: EngineSettings::new(pre_lua_settings, settings),
            daemon_vm: std::sync::RwLock::new(daemon_vm),
            daemon_version: std::sync::Mutex::new(None),
            daemon_reload: tokio::sync::Mutex::new(()),
            reload_pending: Default::default(),
            config_reload: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            rebuild_gate: Default::default(),
            store,
            log,
            providers,
            sessions: Arc::new(Sessions::new()),
            monitors: Default::default(),
            loops: Default::default(),
            peers: Default::default(),
            pending_approvals: Arc::new(Mutex::new(HashMap::new())),
            team_runtime: Arc::new(TeamRuntime::new()),
            tools,
            host_tools,
            spawns,
            child_mailboxes: Mutex::new(HashMap::new()),
            turn_slots: Arc::default(),
            injects: crate::inject::Injects::default(),
            inbox,
            inputs: crate::turns::Queues::default(),
            jobs: JobManager::new(),
            development,
            clients: std::sync::atomic::AtomicUsize::new(0),
            job_detach_grace_ms: std::sync::atomic::AtomicU64::new(
                JOB_DETACH_GRACE.as_millis() as u64
            ),
            rust_hooks,
            mcp,
            served_approvals: Default::default(),
            served_changes: Default::default(),
            html_helper,
            cancel_grace_ms: Default::default(),
            image_converter,
            exec,
            snapshots,
            worktree_locks: Default::default(),
            bundled_plugins,
            daemon_plugin_dirs,
            turn_backends,
            vm_watch,
            questions: Arc::default(),
            plugin_payloads: Default::default(),
            plugin_unsent: Default::default(),
            plugin_tap: Default::default(),
            git_watches,
        };
        if initially_dormant {
            // Transfer the closed bootstrap gate to the engine's lifecycle
            // without ever opening admission between the two.
            engine.begin_handoff()?;
            engine
                .daemon_vm
                .read()
                .unwrap()
                .host()
                .bind_lifecycle(&engine.lifecycle);
        }
        Ok(engine)
    }

    /// What the daemon's own scripts got wrong at boot, one line each: the
    /// errors an ordinary start loads with and logs. A dormant start also
    /// says how many effects it deferred. A handoff candidate reports these
    /// with its readiness instead of refusing it.
    pub fn startup_diagnostics(&self) -> Vec<String> {
        let vm = self.daemon_vm();
        let mut lines = vm.problems();
        lines.extend(vm.set_errors());
        lines.extend(self.providers.model_diagnostics());
        let deferred = vm.bootstrap_refusals();
        if deferred > 0
            && self
                .bootstrap_pending
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            lines.push(format!(
                "the config ran {deferred} effect(s) at load; a dormant start defers them, and the scripts load again after commit"
            ));
        }
        lines
    }

    /// The daemon's Lua VM cannot be built: the one config problem that may
    /// refuse a handoff. A config error in a file never does; it is a
    /// diagnostic. Checked before the old daemon exits, so a
    /// rollback of the old binary is known to start. Builds a throwaway
    /// dormant VM, which applies no effect.
    pub async fn config_start_error(&self) -> Option<String> {
        let paths = self.paths.clone();
        let bundled = self.bundled_plugins.clone();
        let dirs = self.daemon_plugin_dirs.clone();
        let exec = self.exec.clone();
        let built = tokio::task::spawn_blocking(move || {
            crate::script::daemon_vm::DaemonVm::build_bootstrap(
                &paths, &bundled, &dirs, &exec, true,
            )
            .map(drop)
        })
        .await;
        match built {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(format!("{error:#}")),
            Err(error) => Some(format!("the config check did not finish: {error}")),
        }
    }

    /// The local epoch established by initially_dormant, for the host's
    /// readiness protocol. It is unrelated to the supervisor generation.
    pub fn dormant_handoff_epoch(&self) -> Option<u64> {
        self.bootstrap_pending
            .load(std::sync::atomic::Ordering::SeqCst)
            .then_some(1)
    }

    /// Complete startup only after the host durably commits and reopens.
    /// Call before start hooks or admitting client connections.
    pub async fn finish_dormant_start(self: &Arc<Self>) -> Result<()> {
        let _operation = self.admit_operation()?;
        if self
            .bootstrap_pending
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            // Copy the old data files first: the daemon scripts below read
            // the grants and trust they hold.
            let paths = self.paths.clone();
            let copied =
                tokio::task::spawn_blocking(move || crate::config::migrate::move_old_files(&paths))
                    .await
                    .unwrap_or_default();
            let approvals_copied = copied
                .iter()
                .any(|name| name == "grants.json" || name == "trust.json");
            // The dormant load refused what the scripts did at load, or ran
            // without the grants and trust just copied. Now the generation is
            // committed, load them the way an ordinary start does, so the
            // daemon serves the config it would have booted with.
            if self.daemon_vm().bootstrap_refusals() > 0 || approvals_copied {
                let _reloading = self.daemon_reload.lock().await;
                if let Err(error) = self.swap_daemon_vm().await {
                    tracing::warn!(error = %format!("{error:#}"), "the deferred daemon scripts did not load; keeping the dormant ones");
                }
            }
            self.development.finish_bootstrap().await?;
            self.providers.reread_stores().await;
            self.reload_default_provider().await;
            self.rebuild_provider_slots().await;
            self.bootstrap_pending
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(())
    }

    /// Whether a turn, a command or another holder has `session_id`'s turn
    /// slot.
    pub fn turn_running(&self, session_id: &str) -> bool {
        self.turn_slots.is_held(session_id)
    }

    /// The `seq` of the last event `session_id`'s stream sent, `None` when
    /// the session is not live. A client that read up to it has seen all
    /// the session said so far.
    pub async fn last_seq(&self, session_id: &str) -> Option<u64> {
        Some(self.sessions.bus(session_id).await?.last_seq())
    }

    /// How many sessions' turn slots are held.
    pub fn running_turns(&self) -> usize {
        self.turn_slots.len()
    }

    /// `CancelTurn`: cancel what holds `session_id`'s slot. `TurnCancelled`
    /// goes to the session's bus before the token is raised and while the
    /// slot is locked, so the turn's end never comes before the cancel that
    /// stopped it. Between goal turns, cancel the pending continuation
    /// under the same lock. Returns `None` if there was nothing to cancel.
    pub async fn cancel_turn(&self, session_id: &str) -> Option<bool> {
        let bus = self.get_bus(session_id).await;
        let runtime = self.get_runtime(session_id).await;
        let slots = self.turn_slots.lock();
        let pending = runtime.is_some_and(|runtime| runtime.goal_run.clear());
        let Some(token) = slots.token(session_id) else {
            // The last turn has already sent its result. Do not attribute
            // this cancellation to the next turn's summary.
            return pending.then_some(bus.is_some());
        };
        self.spawns.request_pause(session_id);
        if let Some(bus) = &bus {
            bus.send(rb_ipc::ServerEvent::TurnCancelled {
                session_id: session_id.to_string(),
            });
        }
        token.cancel();
        Some(bus.is_some())
    }

    /// The provider boot asked for, registered or not.
    pub fn requested_provider(&self) -> &str {
        self.providers.requested()
    }

    pub fn tools(&self) -> ToolSet {
        self.tools.clone()
    }

    pub fn store(&self) -> Arc<SessionStore> {
        self.store.clone()
    }

    /// Where the engine saves sessions.
    pub fn session_log(&self) -> Arc<dyn SessionLog> {
        self.log.clone()
    }

    pub fn pending_approvals(&self) -> PendingApprovals {
        self.pending_approvals.clone()
    }

    pub fn held_tools(&self) -> Arc<Mutex<HashMap<String, Vec<HeldCall>>>> {
        self.team_runtime.held_tools.clone()
    }
}

#[cfg(test)]
mod dormant_tests {
    use super::*;

    // The old daemon may still serve, and may be rolled back to. A candidate
    // that wrote the new files before the commit would leave them behind.
    #[tokio::test]
    async fn a_dormant_candidate_copies_the_old_data_files_only_after_the_commit() {
        let dir = rb_testing::TestDir::new();
        let config = crate::testing::fake_config_in(&dir, &[]);
        let paths = config.paths.clone();
        // The fixture's test key: this data dir starts with the old files only.
        std::fs::remove_file(&paths.secrets_path).unwrap();
        std::fs::write(
            paths.data_dir.join("providers.json"),
            r#"{"providers":{"zai":{"auth":{"method":"stored"}}}}"#,
        )
        .unwrap();
        std::fs::write(
            paths.data_dir.join("credentials.json"),
            r#"{"keys":{"zai":"sk-old"}}"#,
        )
        .unwrap();
        let engine = Arc::new(
            Engine::builder(config.paths, config.settings)
                .bundled_plugins(crate::testing::bundled_plugins())
                .initially_dormant()
                .build()
                .unwrap(),
        );
        assert!(
            !paths.secrets_path.exists(),
            "no secrets file before commit"
        );
        assert!(!paths.state_path.exists(), "no state file before commit");
        let epoch = engine.dormant_handoff_epoch().unwrap();
        engine.reopen_handoff(epoch).unwrap();
        engine.finish_dormant_start().await.unwrap();
        assert!(paths.secrets_path.exists() && paths.state_path.exists());
        let zai = engine
            .list_providers(None)
            .await
            .providers
            .into_iter()
            .find(|p| p.name == "zai")
            .unwrap();
        assert_eq!(zai.source, "app", "the copied registration is live");
    }

    // Daemon-scope plugins read the grants the user approved when the daemon
    // VM is built. A candidate built before the copy has none, so it builds
    // the VM again once the copy has put them in `state.json`.
    #[tokio::test]
    async fn a_dormant_candidate_loads_the_daemon_scripts_again_when_grants_were_copied() {
        for (old_file, rebuilt) in [("grants.json", true), ("trust.json", true), ("none", false)] {
            let dir = rb_testing::TestDir::new();
            let config = crate::testing::fake_config_in(&dir, &[]);
            if old_file != "none" {
                let body = if old_file == "grants.json" {
                    r#"{"plugins":{}}"#
                } else {
                    r#"{"workspaces":{}}"#
                };
                std::fs::write(config.paths.data_dir.join(old_file), body).unwrap();
            }
            let engine = Arc::new(
                Engine::builder(config.paths, config.settings)
                    .bundled_plugins(crate::testing::bundled_plugins())
                    .initially_dormant()
                    .build()
                    .unwrap(),
            );
            let before = engine.daemon_vm();
            let epoch = engine.dormant_handoff_epoch().unwrap();
            engine.reopen_handoff(epoch).unwrap();
            engine.finish_dormant_start().await.unwrap();
            assert_eq!(
                !Arc::ptr_eq(&before, &engine.daemon_vm()),
                rebuilt,
                "{old_file}"
            );
        }
    }

    #[tokio::test]
    async fn dormant_bootstrap_defers_effects_until_commit() {
        let dir = rb_testing::TestDir::new();
        let config = crate::testing::fake_config_in(&dir, &["anthropic"]);
        let marker = config.paths.config_dir.join("started");
        std::fs::write(
            config.paths.init_lua_path(),
            format!(
                "rb.providers.register('anthropic')\nrb.on('daemon.start', function() rb.fs.write({:?}, 'committed') end)",
                marker.to_str().unwrap()
            ),
        )
        .unwrap();
        let journal = config.paths.data_dir.join("development/journal.json");
        let engine = Arc::new(
            Engine::builder(config.paths, config.settings)
                .bundled_plugins(crate::testing::bundled_plugins())
                .initially_dormant()
                .build()
                .unwrap(),
        );
        let epoch = engine.dormant_handoff_epoch().unwrap();
        assert!(engine.admit_mutation().is_err());
        assert!(!marker.exists());
        assert!(
            !journal.exists(),
            "dormant build must not rewrite durable jobs"
        );
        assert!(engine.finish_dormant_start().await.is_err());
        engine.reopen_handoff(epoch).unwrap();
        engine.finish_dormant_start().await.unwrap();
        engine.announce_daemon_start("candidate").await;
        engine.settle_daemon_events().await;
        assert_eq!(std::fs::read_to_string(marker).unwrap(), "committed");
        assert!(journal.exists());
        assert!(engine.dormant_handoff_epoch().is_none());
        engine.shutdown_jobs().await;
    }

    // An effect at the top level of a config raises in every load, so a
    // dormant start never applies one: the file stops there, as it would in
    // an ordinary start, and the dormant start comes up with the rest. A
    // timer made at load waits for the commit, as every timer waits for the
    // freeze.
    #[tokio::test]
    async fn dormant_bootstrap_refuses_effects_at_load_and_defers_its_timers() {
        for (source, deferred) in [
            ("rb.fs.write(PATH, 'after commit')", false),
            ("rb.fs.append(PATH, 'after commit')", false),
            ("rb.fs.mkdir(PATH)", false),
            ("rb.store.set('deferred', true)", false),
            ("rb.timer.after(1, function() end)", true),
        ] {
            let dir = rb_testing::TestDir::new();
            let config = crate::testing::fake_config_in(&dir, &["anthropic"]);
            let marker = config.paths.config_dir.join("effect");
            let source = source.replace("PATH", &format!("{:?}", marker.to_str().unwrap()));
            std::fs::write(
                config.paths.init_lua_path(),
                format!("rb.providers.register('anthropic')\n{source}"),
            )
            .unwrap();
            let engine = Arc::new(
                Engine::builder(config.paths.clone(), config.settings)
                    .bundled_plugins(crate::testing::bundled_plugins())
                    .initially_dormant()
                    .build()
                    .unwrap_or_else(|e| panic!("{source}: a dormant start must come up: {e:#}")),
            );
            assert!(!marker.exists(), "startup escaped the fence: {source}");
            assert!(
                !config
                    .paths
                    .data_dir
                    .join("development/journal.json")
                    .exists()
            );
            let diagnostics = engine.startup_diagnostics();
            let reported = if deferred {
                "effect(s) at load"
            } else {
                "runs in a callback"
            };
            assert!(
                diagnostics.iter().any(|line| line.contains(reported)),
                "{source}: {diagnostics:?}"
            );
            let epoch = engine.dormant_handoff_epoch().unwrap();
            engine.reopen_handoff(epoch).unwrap();
            engine.finish_dormant_start().await.unwrap();
            assert!(
                !marker.exists(),
                "{source}: an effect at load never applies"
            );
            engine.shutdown_jobs().await;
        }
    }

    // What an ordinary start loads with (a config that stops halfway) does
    // not refuse a dormant start: it is reported as a diagnostic.
    #[tokio::test]
    async fn a_config_an_ordinary_start_tolerates_does_not_stop_a_dormant_start() {
        let dir = rb_testing::TestDir::new();
        let config = crate::testing::fake_config_in(&dir, &["anthropic"]);
        std::fs::write(
            config.paths.init_lua_path(),
            "rb.providers.register('anthropic')\nundefined_function_in_init()\n",
        )
        .unwrap();
        let ordinary = Engine::builder(config.paths.clone(), config.settings.clone())
            .bundled_plugins(crate::testing::bundled_plugins())
            .build();
        assert!(ordinary.is_ok(), "an ordinary start loads with it");
        drop(ordinary);
        let engine = Engine::builder(config.paths.clone(), config.settings)
            .bundled_plugins(crate::testing::bundled_plugins())
            .initially_dormant()
            .build()
            .expect("a dormant start loads with it too");
        let diagnostics = engine.startup_diagnostics();
        assert!(
            diagnostics
                .iter()
                .any(|line| line.contains("undefined_function_in_init")),
            "{diagnostics:?}"
        );
        assert!(engine.config_start_error().await.is_none());
        assert!(engine.handoff_preflight().await.is_none());
    }

    // A config never refuses a handoff: a claim for a plugin that does not
    // hold it is an error in its file, the claim is dropped, and the start
    // and the handoff go on.
    #[tokio::test]
    async fn an_unheld_claim_does_not_stop_a_start_or_refuse_the_handoff() {
        let dir = rb_testing::TestDir::new();
        let config = crate::testing::fake_config_in(&dir, &["anthropic"]);
        let engine = Engine::builder(config.paths.clone(), config.settings.clone())
            .bundled_plugins(crate::testing::bundled_plugins())
            .build()
            .unwrap();
        assert!(engine.handoff_preflight().await.is_none());
        std::fs::write(
            config.paths.init_lua_path(),
            "rb.opt.claims = { ['tool_replace:web_fetch'] = 'nobody' }\n",
        )
        .unwrap();
        let ordinary = Engine::builder(config.paths.clone(), config.settings.clone())
            .bundled_plugins(crate::testing::bundled_plugins())
            .build()
            .expect("an ordinary start loads with it");
        let diagnostics = ordinary.startup_diagnostics();
        assert!(
            diagnostics.iter().any(|line| line.contains("init.lua:1")
                && line.contains("tool_replace:web_fetch")
                && line.contains("nobody")),
            "{diagnostics:?}"
        );
        drop(ordinary);
        assert!(engine.config_start_error().await.is_none());
        assert!(engine.handoff_preflight().await.is_none());
    }
}
