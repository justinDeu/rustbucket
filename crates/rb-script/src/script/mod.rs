pub mod actor;
#[cfg(test)]
mod actor_tests;
pub mod agents_api;
pub mod api;
mod api_docs;
pub use api::host::{DaemonSessions, ListedSession, ReadFile, SessionHost};
pub use api::rpc::RpcRequest;
pub use api::tools::Overlay;
pub use api::{HostContext, SessionDir};
#[cfg(test)]
mod channel_tests;
mod config_mcp;
mod config_models;
pub mod daemon_vm;
pub mod entries;
pub mod hooks;
mod intents;
pub mod loader;
#[cfg(test)]
mod loader_tests;
pub mod modular;
#[cfg(test)]
mod path_scope_policy_tests;
#[cfg(test)]
mod permission_grant_tests;
#[cfg(test)]
mod permission_layers_tests;
pub mod policy;
#[cfg(test)]
mod policy_tests;
pub mod provider_load;
pub mod providers_api;
mod providers_models;
#[cfg(test)]
mod providers_models_tests;
#[cfg(test)]
mod read_only_tests;
mod session_options;
#[cfg(test)]
mod session_tests;
#[doc(hidden)]
pub mod test_bindings;
pub mod tool_runner;
pub mod tool_spec;
#[cfg(test)]
mod tools_tests;
#[cfg(test)]
mod web_fetch_policy_tests;

use anyhow::{Result, anyhow};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rb_agent::agents::AgentsRegistry;
use rb_agent::hooks::{Hooks, RequestDraft};
use rb_providers::config::ProviderRegistry;
use rb_schema::hook::*;
use rb_tools::permissions::PermissionRegistry;

// mlua::Error is not Send+Sync; convert it explicitly to avoid anyhow conversion issues.
fn lua_exec(result: mlua::Result<()>, name: &str) -> Result<()> {
    result.map_err(|e| anyhow!("{name}: {e}"))
}

/// Default per-callback CPU ceiling for user Lua hooks. This is a
/// runaway-detection limit, not a latency target: ordinary hooks return in
/// microseconds, so a generous ceiling still trips genuinely stuck Lua (an
/// infinite loop) within one budget's worth of wall-clock time. Enforced by the
/// instruction-count deadline of `rb_lua::deadline`. A handler's
/// own `timeout_ms` can only lower it.
const HOOK_BUDGET_MS: u64 = 2_000;

pub struct LuaHost {
    /// Which VM this is: a session's, or the daemon's.
    kind: rb_lua::doc::VmKind,
    /// The thread the VM's callbacks run on. It ends when the host drops.
    /// `None` only while the host drops.
    actor: Option<rb_lua::actor::Actor>,
    /// Everything that holds a part of the VM. `None` only while the host
    /// drops.
    parts: Option<HostParts>,
    /// The host that took this one's place after its VM died. The hooks that
    /// still reach this one go there.
    successor: Mutex<Option<Arc<LuaHost>>>,
}

/// What a [`LuaHost`] holds of its VM. Dropping any of it takes the VM's
/// lock, which a callback stuck in a C function holds until it returns, so
/// a host frees it off the caller's thread (see `Drop for LuaHost`).
pub struct HostParts {
    /// The VM. `lua` is the same VM, kept as a field because the host's own
    /// code and its tests read it often.
    vm: rb_lua::Vm,
    lua: mlua::Lua,
    registry: Arc<Mutex<PermissionRegistry>>,
    agents_registry: Arc<Mutex<AgentsRegistry>>,
    providers_registry: Arc<Mutex<ProviderRegistry>>,
    /// The handlers `rb.on` registered. They run as callbacks on the actor.
    hooks: hooks::HooksApi,
    /// Where `rb.session` and `rb.inject` find the engine's sessions.
    sessions: Arc<api::host::Bridge>,
    /// What the `rb.commands`, `rb.skills`, `rb.agents`, `rb.tools` and
    /// `rb.rpc` bindings share with the engine.
    api: api::ApiState,
    /// Where the daemon VM's `rb.sessions` finds the engine's sessions.
    daemon_sessions: Arc<api::host::DaemonBridge>,
}

thread_local! {
    /// How many VMs this thread built. A test of the engine's boot reads it.
    static VMS_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many Lua VMs the calling thread has built. For tests.
#[doc(hidden)]
pub fn vms_built() -> usize {
    VMS_BUILT.with(std::cell::Cell::get)
}

impl LuaHost {
    pub fn new() -> Result<Self> {
        Self::with_actor(
            rb_lua::doc::VmKind::Session,
            rb_lua::actor::ActorOptions {
                name: "rb-session-vm".to_string(),
                ..Default::default()
            },
        )
    }

    /// The host of the daemon VM (plugins 7.3): the one VM the engine keeps
    /// for providers, daemon events and the `service/` halves. It has the
    /// session namespaces too, bound to registries that are thrown away when
    /// it has loaded ([`LuaHost::freeze_scratch`]).
    pub fn daemon() -> Result<Self> {
        Self::with_actor(
            rb_lua::doc::VmKind::Daemon,
            rb_lua::actor::ActorOptions {
                name: "rb-daemon-vm".to_string(),
                ..Default::default()
            },
        )
    }

    fn with_actor(kind: rb_lua::doc::VmKind, options: rb_lua::actor::ActorOptions) -> Result<Self> {
        VMS_BUILT.with(|built| built.set(built.get() + 1));
        let vm = rb_lua::Vm::new(rb_lua::VmOptions::default())?;
        let lua = vm.lua().clone();
        rb_lua::base::install(&lua)?;
        api_docs::register(&lua)?;
        let actor = rb_lua::actor::Actor::new(&lua, options)?;
        let link = actor::ActorLink::install(&lua, actor.link());
        let registry = Arc::new(Mutex::new(PermissionRegistry::default()));
        let agents_registry = Arc::new(Mutex::new(AgentsRegistry::default()));
        let providers_registry = Arc::new(Mutex::new(ProviderRegistry::new()));
        api::permissions::register_rb_permissions(&lua, registry.clone())?;
        agents_api::register_agents_api(&lua, agents_registry.clone())?;
        providers_api::register_rb_providers(&lua, &providers_registry)?;
        let hooks = hooks::HooksApi::new(kind, Duration::from_millis(HOOK_BUDGET_MS), link.clone());
        hooks::register_rb_hooks(&lua, hooks.clone())?;
        let sessions = Arc::new(api::host::Bridge::default());
        let context = api::ContextCell::default();
        let asynchronous = api::r#async::AsyncApi::new(hooks.budget_ms.clone());
        let exec_api = api::exec::ExecApi::new(&lua);
        let tools = Arc::new(api::tools::ToolsApi::new(
            link.clone(),
            sessions.clone(),
            Arc::new(Mutex::new(rb_lua::CallbackTable::new())),
        ));
        let skills = api::SkillsApi::default();
        let prompt = Arc::new(api::prompt::PromptApi::new(
            link.clone(),
            hooks.budget_ms.clone(),
        ));
        let api_state = api::ApiState {
            agents: api::AgentsApi::new(agents_registry.clone()),
            commands: api::CommandsApi::new(link.clone(), hooks.budget_ms.clone(), skills.clone()),
            rpc: api::rpc::RpcApi::new(link.clone(), hooks.budget_ms.clone()),
            skills,
            tools: tools.clone(),
            context: context.clone(),
            process: api::process::ProcessApi {
                exec: Arc::new(Mutex::new(rb_tools::exec::Exec::local())),
                wrapper: exec_api.wrapper(),
                sessions: sessions.clone(),
                context: context.clone(),
            },
            exec: exec_api,
            spawn: api::spawn::SpawnApi::new(link.clone(), hooks.budget_ms.clone()),
            timers: Arc::new(api::timer::TimerApi::new(context, asynchronous.clone())),
            asynchronous,
            prompt,
        };
        let daemon_sessions = Arc::new(api::host::DaemonBridge::default());
        api::install(
            &lua,
            kind,
            &api_state,
            sessions.clone(),
            daemon_sessions.clone(),
        )?;
        api::install_vm(&lua, kind)?;
        test_bindings::install(&lua)?;
        modular::install(&lua)?;
        install_removed(&lua)?;
        intents::install(&lua)?;
        // One init.lua runs in every VM: the UI's namespaces are here and
        // take calls without doing anything.
        for name in ["ui", "dictation"] {
            rb_lua::inert::install(&lua, name, "ui")?;
        }
        // The session-only namespaces take calls in the daemon VM and do
        // nothing: no plugin registers modes or agents there, so a file that
        // reads one must not stop on it.
        if kind == rb_lua::doc::VmKind::Daemon {
            for name in SCRATCH_NAMESPACES.iter().chain(&SESSION_NAMESPACES) {
                rb_lua::inert::replace(&lua, name, "session")?;
            }
        } else {
            // The daemon VM's own: a session's VM takes the calls and drops
            // them.
            for name in DAEMON_NAMESPACES {
                rb_lua::inert::install(&lua, name, "daemon")?;
            }
        }
        rb_lua::lazy::install(&lua)?;
        Ok(Self {
            kind,
            actor: Some(actor),
            successor: Mutex::new(None),
            parts: Some(HostParts {
                vm,
                lua,
                registry,
                agents_registry,
                providers_registry,
                hooks,
                sessions,
                api: api_state,
                daemon_sessions,
            }),
        })
    }

    /// What the tools scripts and data files defined add to the session's
    /// tool set, and take out of it.
    pub fn tool_overlay(&self) -> Overlay {
        self.api.tools.overlay()
    }

    /// The registry of the VM's tools.
    pub fn tool_registry(&self) -> &api::tools::ToolsApi {
        &self.api.tools
    }

    /// The VM thread's health, as the watchdog sees it. For tests.
    #[doc(hidden)]
    pub fn actor_health(&self) -> rb_lua::actor::ActorHealth {
        self.hooks.actor.raw().health()
    }

    /// How many effects this VM's scripts tried while its bootstrap was
    /// closed (a dormant start). Each was refused and not applied.
    pub fn bootstrap_refusals(&self) -> usize {
        self.hooks.actor.bootstrap_refusals()
    }

    /// Admit this VM's callbacks through `lifecycle`. For the host that owns
    /// the root fence; a script or a client has no fence to bind.
    #[doc(hidden)]
    pub fn bind_lifecycle(&self, lifecycle: &crate::admission::Lifecycle) {
        self.hooks.actor.bind_lifecycle(lifecycle);
    }

    pub fn kind(&self) -> rb_lua::doc::VmKind {
        self.kind
    }

    /// Tell the bindings where the data, the config and the home directory
    /// are, and which session the VM serves. The loader sets it before any
    /// script runs.
    pub fn set_context(&self, context: api::HostContext) {
        self.api.context.set(context);
    }

    /// Tell the bindings the working directory and the directories added to
    /// the workspace of `session`, which `$cwd` of a capability names.
    pub fn set_session_dirs(&self, session: &str, dirs: Vec<api::SessionDir>) {
        self.api.context.set_session_dirs(session, dirs);
    }

    /// A current workspace snapshot that does not take the session record lock.
    pub fn session_dirs(&self, session: &str) -> Vec<api::SessionDir> {
        self.api.context.session_dirs(session)
    }

    /// Take over what `from`, the host this one replaces, knows of the
    /// directories of its sessions.
    pub fn adopt_session_dirs(&self, from: &LuaHost) {
        self.api.context.adopt_sessions(&from.api.context);
    }

    /// A session closed: forget its directories.
    pub fn forget_session_dirs(&self, session: &str) {
        self.api.context.forget_session(session);
    }

    /// The directories and the session the bindings were told of.
    pub fn context(&self) -> api::HostContext {
        self.api.context.get()
    }

    /// Start the timers the files made while they loaded. Called once the
    /// load ends.
    pub fn start_timers(&self) {
        self.api.timers.start(&self.hooks.actor);
    }

    /// The wrapper that puts the scripts' `rb.exec` wrappers in an `Exec`'s
    /// chain. The session's execs carry it, so a wrapper registered after
    /// they were made still applies.
    pub fn exec_wrapper(&self) -> Arc<dyn rb_tools::exec::ExecWrapper> {
        self.api.exec.wrapper()
    }

    /// The spawn backends the scripts registered.
    pub fn spawn_backends(&self) -> &Arc<api::spawn::SpawnApi> {
        &self.api.spawn
    }

    /// The registry of the VM's prompt sections.
    pub fn prompt_registry(&self) -> &api::prompt::PromptApi {
        &self.api.prompt
    }

    /// Who patched which field of which agent, for the prompt report.
    pub fn agent_patches(&self) -> Vec<rb_schema::prompt::AgentPatchInfo> {
        self.api.agents.patches()
    }

    /// Let `rb.session` and `rb.inject` act on the sessions of `host`. The
    /// engine binds every session VM it builds.
    pub fn bind_session_host(&self, host: Arc<dyn SessionHost>) {
        self.sessions.bind(host);
    }

    /// Run the handler a plugin registered with `rb.rpc.register` for
    /// `request` and wait for what it returns. The error is the handler's, or
    /// says why none ran.
    pub fn rpc(
        &self,
        request: RpcRequest,
    ) -> futures_util::future::BoxFuture<'static, Result<serde_json::Value, String>> {
        if let Some(next) = self.successor() {
            return next.rpc(request);
        }
        self.api.rpc.call(request)
    }

    /// The methods plugin `plugin` registered with `rb.rpc.register`, sorted.
    pub fn rpc_methods(&self, plugin: &str) -> Vec<String> {
        self.api.rpc.methods(plugin)
    }

    /// Let the daemon VM's `rb.sessions` read the sessions of `host`.
    pub fn bind_daemon_sessions(&self, host: Arc<dyn DaemonSessions>) {
        self.daemon_sessions.bind(host);
    }

    /// Say which top-level session the VM serves: `rb.vm.session_id`.
    pub fn set_vm_session(&self, session_id: &str) {
        api::set_vm_field(&self.lua, "session_id", session_id);
    }

    /// Run the daemon VM's handlers of `event` with `ctx`, off the caller's
    /// path and in the order the events fired. A VM that is not the daemon's
    /// has none. Must be called inside a tokio runtime.
    pub fn fire_daemon(&self, event: DaemonEvent, ctx: &impl serde::Serialize) {
        if self.kind != rb_lua::doc::VmKind::Daemon || !hooks::daemon_wants(&self.hooks, event) {
            return;
        }
        match serde_json::to_value(ctx) {
            Ok(ctx) => hooks::fire_daemon(&self.hooks, event, &ctx),
            Err(error) => tracing::warn!(event = event.name(), %error, "daemon event context"),
        }
    }

    /// Wait until the handlers that were queued so far have run.
    pub async fn settle_daemon(&self) {
        self.hooks.queue.settle().await;
    }

    /// End scratch mode (plugins 7.3 step 8): drop what the session-only
    /// namespaces collected while the daemon VM loaded. Their registries are
    /// emptied, and the namespaces raise from now on, naming why, so a
    /// daemon handler that calls `rb.permissions` finds out at once and not
    /// from an empty answer.
    pub fn freeze_scratch(&self) -> Result<()> {
        *self.registry.lock().unwrap_or_else(|e| e.into_inner()) = PermissionRegistry::default();
        *self
            .agents_registry
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = AgentsRegistry::default();
        let rb = rb_lua::rb_table(&self.lua).map_err(|e| anyhow!("{e}"))?;
        for name in SCRATCH_NAMESPACES {
            let proxy = scratch_proxy(&self.lua, name).map_err(|e| anyhow!("{e}"))?;
            rb.set(name, proxy).map_err(|e| anyhow!("{e}"))?;
        }
        Ok(())
    }

    /// Say whether the daemon VM loads a `plugin/` half now (`rb.vm.scratch`).
    /// What such a half registers for the daemon, such as a handler, is
    /// dropped on the spot (plugins 7.3).
    pub fn set_scratch(&self, scratch: bool) {
        self.hooks
            .scratch
            .store(scratch, std::sync::atomic::Ordering::SeqCst);
        api::set_vm_scratch(&self.lua, scratch);
    }

    /// A host whose watchdog gives a resume `grace` past its budget.
    #[doc(hidden)]
    pub fn with_watchdog_grace(grace: Duration) -> Result<Self> {
        Self::with_actor(
            rb_lua::doc::VmKind::Session,
            rb_lua::actor::ActorOptions {
                name: "rb-session-vm".to_string(),
                grace,
            },
        )
    }

    /// Call `handler` when the watchdog declares the VM dead: a callback did
    /// not come back from a C function. It runs on the watchdog's thread and
    /// must not block.
    pub fn on_dead(&self, handler: impl Fn(&rb_lua::actor::Death) + Send + Sync + 'static) {
        if let Some(actor) = &self.actor {
            actor.on_dead(handler);
        }
    }

    /// Whether the VM is dead: the watchdog gave up on it, or a host function
    /// panicked in it. Its callbacks fail at once and the session needs a
    /// fresh VM.
    pub fn is_dead(&self) -> bool {
        self.hooks.actor.is_dead()
    }

    /// `next` takes the place of this host, whose VM is dead. What still
    /// reaches this host goes to `next` from now on: the hooks of a turn
    /// that started here, and those of the session's child agents. The turns
    /// running here go on in `next`'s scopes, under the same cancel tokens.
    pub fn hand_over(&self, next: Arc<LuaHost>) {
        for (session, turn) in self.hooks.actor.scopes().turns() {
            next.hooks.actor.scopes().begin_turn(&session, &turn);
        }
        // The processes that outlive this VM, such as a stdio MCP server's,
        // go on through `next`'s wrappers.
        self.api.exec.hand_over(next.api.exec.clone());
        *self.successor.lock().unwrap_or_else(|e| e.into_inner()) = Some(next);
    }

    /// The host the hooks go to instead of this one: its successor, once its
    /// VM is dead and one took its place.
    fn successor(&self) -> Option<Arc<LuaHost>> {
        if !self.is_dead() {
            return None;
        }
        self.successor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Override the per-callback hook budget. Intended for tests that need a
    /// short deadline to exercise timeout behaviour without waiting seconds.
    #[doc(hidden)]
    pub fn with_load_budget(mut self, budget: Duration) -> Self {
        let budgets = rb_lua::Budgets {
            load: budget,
            ..self.vm.budgets()
        };
        self.vm.set_budgets(budgets);
        self
    }

    #[doc(hidden)]
    pub fn with_hook_budget(self, budget: Duration) -> Self {
        self.hooks.budget_ms.store(
            u64::try_from(budget.as_millis()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
        self
    }

    /// Load the in-tree plugins from disk into this host, with no user files.
    #[doc(hidden)]
    pub fn load_bundled(&self) -> Result<()> {
        self.load_set(&crate::testing::bundled_set())
    }

    /// Call plugin `plugin`'s setup function when it registered one. The
    /// handlers it registers are the plugin's, not whoever registered last
    /// (`user` after the user's files): a plugin never speaks as the user.
    pub fn run_plugin_setup(&self, plugin: &str) -> Result<()> {
        let before = self
            .hooks
            .owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.set_hook_owner(&format!("plugin:{plugin}"));
        let ran = rb_lua::plugin_api::PluginApi::of(&self.lua)
            .run_setup(&self.vm, plugin, self.vm.budgets().load)
            .map(|_| ())
            .map_err(|e| anyhow!("{plugin} setup: {e}"));
        self.set_hook_owner(&before);
        ran
    }

    /// `plugin.setup` for a spec's `config`: the plugin's own setup, with the
    /// handlers it registers the plugin's, as `run_plugin_setup` makes them.
    pub(super) fn plugin_setup(
        &self,
        api: &rb_lua::plugin_api::PluginApi,
        plugin: &str,
    ) -> mlua::Result<mlua::Function> {
        let inner = api.setup_caller(&self.lua, plugin)?;
        let owner = self.hooks.owner.clone();
        let key = format!("plugin:{plugin}");
        self.lua.create_function(move |_, opts: mlua::Value| {
            let before = std::mem::replace(
                &mut *owner.lock().unwrap_or_else(|e| e.into_inner()),
                key.clone(),
            );
            let ran = inner.call::<()>(opts);
            *owner.lock().unwrap_or_else(|e| e.into_inner()) = before;
            ran
        })
    }

    /// Make user modules `require`-able from `dirs` (Neovim-style modular
    /// config). Each directory holds `lua/<module>.lua` and, for the config
    /// directories that exist, `<module>.lua` and `<module>/init.lua`. A
    /// directory named later ranks above the ones before it.
    pub fn setup_require_paths(&self, dirs: &[&Path]) -> Result<()> {
        for dir in dirs {
            rb_lua::runtime_path::prepend_root(
                &self.lua,
                rb_lua::PluginRoot::Config(dir.to_path_buf()),
            )
            .map_err(|e| anyhow!("{e}"))?;
        }
        Ok(())
    }

    /// Install the roots `require` searches, highest priority first: the
    /// user's and the project's config directories, then the enabled plugins
    /// (`ResolvedSet::module_roots`). They replace any set before.
    pub fn set_module_roots(&self, roots: Vec<rb_lua::runtime_path::ModuleRoot>) -> Result<()> {
        rb_lua::runtime_path::set_module_roots(&self.lua, roots).map_err(|e| anyhow!("{e}"))
    }

    /// Run a user's or a project's `init.lua`, as whichever the hook owner
    /// says (see [`set_hook_owner`](Self::set_hook_owner)). The file runs
    /// under the load budget, so a `while true do end` in it fails the load
    /// and does not hang the session open.
    pub fn load_user_init(&self, path: &std::path::Path) -> Result<()> {
        if !path.exists() {
            return Ok(());
        }
        let source = std::fs::read_to_string(path)
            .map_err(|e| anyhow!("reading user init {:?}: {e}", path))?;
        self.run_user_init(path, &source)
    }

    /// [`load_user_init`](Self::load_user_init) for a `source` already read
    /// from `path`.
    pub fn run_user_init(&self, path: &std::path::Path, source: &str) -> Result<()> {
        let name = path.to_string_lossy().to_string();
        let owner =
            rb_lua::Owner::from_key(&self.hooks.owner.lock().unwrap_or_else(|e| e.into_inner()));
        let _window = self.vm.open_registration(owner.clone());
        let budget = self.vm.budgets().load;
        // The chunk is named for its owner, so a function the file defines
        // is the user's or the project's when it is called later.
        let chunk = match owner {
            rb_lua::Owner::Project => format!("@{}", rb_lua::attribution::chunk::project(&name)),
            rb_lua::Owner::User => format!("@{}", rb_lua::attribution::chunk::user(&name)),
            _ => name.clone(),
        };
        lua_exec(
            self.vm
                .with_root(rb_lua::Root::new(owner, name.clone()), || {
                    self.vm.run_chunk(&chunk, source, budget)
                }),
            &format!("user init {name:?}"),
        )
    }

    /// The VM, for descriptor checks and tests.
    pub fn lua(&self) -> &mlua::Lua {
        &self.lua
    }

    pub fn registry(&self) -> Arc<Mutex<PermissionRegistry>> {
        self.registry.clone()
    }

    pub fn agents_registry(&self) -> Arc<Mutex<AgentsRegistry>> {
        self.agents_registry.clone()
    }

    pub fn providers_registry(&self) -> Arc<Mutex<ProviderRegistry>> {
        self.providers_registry.clone()
    }

    /// The VM, for the tests that run a chunk as a plugin.
    #[cfg(test)]
    pub fn vm_for_tests(&self) -> &rb_lua::Vm {
        &self.vm
    }

    /// The commands plugins and scripts registered, and how to run a Lua
    /// one.
    pub fn commands(&self) -> &api::CommandsApi {
        &self.api.commands
    }

    /// The skill roots the VM knows: the session's own and the ones scripts
    /// registered.
    pub fn skills(&self) -> &api::SkillsApi {
        &self.api.skills
    }

    /// Who registered which agent, for the plugin loader.
    pub fn agents(&self) -> &api::AgentsApi {
        &self.api.agents
    }

    /// Read a global string set by the evaluated Lua config (e.g.
    /// `default_model = "anthropic/claude-sonnet-4-5"`). Returns `None` when
    /// the global is unset or not a string. Empty strings are returned as-is;
    /// normalisation is the caller's concern.
    pub fn global_string(&self, name: &str) -> Option<String> {
        self.lua.globals().get::<String>(name).ok()
    }

    /// Explicit nested permission options take precedence over the legacy global.
    pub fn default_permission_mode(&self) -> Option<String> {
        api::permissions::default_mode(&self.lua)
            .or_else(|| self.global_string("default_permission_mode"))
    }

    /// Settle which launch-only modes the session keeps, once its config and
    /// plugins have loaded. They stay when `launched` says the launch unlocked
    /// them (`--dangerous`) or the user's own config named one as
    /// `default_mode`. Otherwise every launch-only mode leaves the registry,
    /// so the rest of the engine sees an unknown mode. Returns the names
    /// dropped.
    pub fn seal_launch_modes(&self, launched: bool) -> Vec<String> {
        let registry = self.registry();
        let mut registry = registry.lock().unwrap_or_else(|e| e.into_inner());
        let by_config = api::permissions::user_default_mode(&self.lua)
            .is_some_and(|name| registry.mode(&name).is_ok_and(|mode| mode.launch_only));
        if launched || by_config {
            return Vec::new();
        }
        registry.remove_launch_only_modes()
    }

    /// Say where the command hooks a script registers start their processes.
    /// Set before `init.lua` loads, which is when they register.
    pub fn set_exec(&self, exec: rb_tools::exec::Exec) {
        // The wrappers scripts register are in the chain from the start, so a
        // hook or a `rb.process` call made before one registered still sees it.
        *self
            .api
            .process
            .exec
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = exec.clone();
        *self.hooks.exec.lock().unwrap_or_else(|e| e.into_inner()) =
            exec.with_wrapper(self.exec_wrapper());
    }

    /// Send the questions `rb.ask` raises to `questions`, which routes them
    /// to the clients of the callback's session.
    pub fn set_questions(&self, questions: Arc<dyn api::ask::PluginQuestions>) {
        self.lua.set_app_data(api::ask::QuestionRoute(questions));
    }

    /// Say whose handlers the next `rb.on` calls register: `user` while the
    /// global `init.lua` loads, `project` while the project's does.
    pub fn set_hook_owner(&self, owner: &str) {
        *self.hooks.owner.lock().unwrap_or_else(|e| e.into_inner()) = owner.to_string();
    }

    /// The handlers as a bus for the one event about to fire.
    fn bus(&self) -> rb_agent::hooks::HookBus {
        self.hooks
            .table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .bus_for_one_event()
    }
}

/// Make the old ways of configuring plugins load errors that name what took
/// their place (overhaul plan: no deprecations).
fn install_removed(lua: &mlua::Lua) -> mlua::Result<()> {
    let plugin: mlua::Table = rb_lua::rb_table(lua)?.get("plugin")?;
    for (name, message) in [
        (
            "configure",
            "rb.plugin.configure is removed: give the plugin's spec entry its options, \
             rb.plugins.setup({ spec = { { \"<name>\", opts = { ... } } } })",
        ),
        (
            "disable",
            "rb.plugin.disable is removed: turn the plugin off in its spec entry, \
             rb.plugins.setup({ spec = { { \"<name>\", enabled = false } } })",
        ),
    ] {
        plugin.set(
            name,
            lua.create_function(move |_, _: mlua::MultiValue| -> mlua::Result<()> {
                Err(mlua::Error::RuntimeError(message.to_string()))
            })?,
        )?;
    }
    Ok(())
}

/// The namespaces only the daemon VM has.
const DAEMON_NAMESPACES: [&str; 1] = ["sessions"];

/// The session VM's own, made inert in the daemon VM for good: the daemon
/// registers no tool and no command, so a call on them at any time does
/// nothing there.
const SESSION_NAMESPACES: [&str; 2] = ["tools", "commands"];

/// The namespaces that exist in the daemon VM for load only (plugins 7.3).
const SCRATCH_NAMESPACES: [&str; 4] = ["permissions", "agents", "team_template", "pipeline"];

/// What a scratch namespace becomes once the daemon VM has loaded: a table
/// that raises on any use.
fn scratch_proxy(lua: &mlua::Lua, name: &'static str) -> mlua::Result<mlua::Table> {
    let refuse = lua.create_function(move |_, (_, key): (mlua::Value, mlua::Value)| {
        let key = match key {
            mlua::Value::String(key) => key.to_string_lossy().to_string(),
            _ => "?".to_string(),
        };
        Err::<(), _>(mlua::Error::RuntimeError(format!(
            "rb.{name}.{key}: not available after the daemon VM has loaded. Its registries are \
             thrown away then. Use it from init.lua, a service/ or plugin/ file while it loads"
        )))
    })?;
    let meta = lua.create_table()?;
    meta.set("__index", refuse.clone())?;
    meta.set("__newindex", refuse)?;
    meta.set("__metatable", false)?;
    let proxy = lua.create_table()?;
    proxy.set_metatable(Some(meta))?;
    Ok(proxy)
}

impl std::ops::Deref for LuaHost {
    type Target = HostParts;

    fn deref(&self) -> &HostParts {
        self.parts
            .as_ref()
            .expect("a host has its parts until it drops")
    }
}

impl std::ops::DerefMut for LuaHost {
    fn deref_mut(&mut self) -> &mut HostParts {
        self.parts
            .as_mut()
            .expect("a host has its parts until it drops")
    }
}

impl Drop for LuaHost {
    /// The actor goes first, so its thread lets go of the VM, then the VM.
    /// Both may wait: the actor's thread finishes the resume it is in, which
    /// a callback stuck in a C function makes last until the watchdog gives
    /// up on it, and freeing the VM takes its lock, which the stuck thread
    /// holds until the call returns, maybe never. So a host dropped on an
    /// async thread, or with a dead VM, is freed on a thread of its own.
    fn drop(&mut self) {
        let dead = self.parts.is_some() && self.is_dead();
        let actor = self.actor.take();
        let parts = self.parts.take();
        let free = move || {
            drop(actor);
            drop(parts);
        };
        if !dead && tokio::runtime::Handle::try_current().is_err() {
            free();
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("rb-session-vm-drop".to_string())
            .spawn(free);
        if let Err(error) = spawned {
            tracing::error!(%error, "could not free a session VM on a thread of its own");
        }
    }
}

/// The session's Lua handlers as hooks: each event goes to the handlers
/// `rb.on` registered, run as one bus. The bus is built per call, so a handler
/// registered or removed while a session runs counts from the next event on.
///
/// The session and turn events also open and close the scopes the handlers'
/// callbacks belong to (plugins 8.6).
///
/// A macro writes the impl, because `async_trait` rewrites the methods of one
/// impl block and cannot see methods a macro inside it would add.
macro_rules! lua_hooks {
    ($($method:ident($ctx:ty) -> $ret:ty;)*) => {
        #[async_trait::async_trait]
        impl Hooks for LuaHost {
            $(
                async fn $method(&self, ctx: &$ctx) -> $ret {
                    if let Some(next) = self.successor() {
                        return next.$method(ctx).await;
                    }
                    self.bus().$method(ctx).await
                }
            )*

            async fn session_start(&self, ctx: &SessionStartCtx) {
                if let Some(next) = self.successor() {
                    return next.session_start(ctx).await;
                }
                self.hooks
                    .actor
                    .scopes()
                    .open_session(&ctx.session_id, ctx.parent_session_id.as_deref());
                self.bus().session_start(ctx).await;
            }

            /// The session's scope ends once its `session.end` handlers,
            /// which run off the turn path, have run.
            async fn session_end(&self, ctx: &SessionEndCtx) {
                if let Some(next) = self.successor() {
                    return next.session_end(ctx).await;
                }
                self.bus().session_end(ctx).await;
                let queue = self.hooks.queue.clone();
                let actor = self.hooks.actor.clone();
                let session = ctx.session_id.clone();
                tokio::spawn(async move {
                    queue.settle().await;
                    actor.scopes().close_session(&session);
                });
            }

            /// The handlers of an active event run in the turn's scope, which
            /// lasts until the turn closes or its cancel token fires.
            fn turn_opened(&self, session_id: &str, cancel: &tokio_util::sync::CancellationToken) {
                if let Some(next) = self.successor() {
                    return next.turn_opened(session_id, cancel);
                }
                self.hooks.actor.scopes().begin_turn(session_id, cancel);
            }

            fn turn_closed(&self, session_id: &str) {
                self.hooks.actor.scopes().end_turn(session_id);
                if let Some(next) = self.successor() {
                    next.turn_closed(session_id);
                }
            }

            /// Lua never sees the request.
            async fn provider_request(&self, _draft: &mut RequestDraft<'_>) {}

            fn wants(&self, event: HookEvent) -> bool {
                if let Some(next) = self.successor() {
                    return next.wants(event);
                }
                self.hooks
                    .table
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .wants(event)
            }

            async fn settle(&self) {
                self.hooks.queue.settle().await;
                if let Some(next) = self.successor() {
                    next.settle().await;
                }
            }
        }
    };
}

lua_hooks! {
    prompt_submit(PromptSubmitCtx) -> PromptSubmitResult;
    turn_start(TurnStartCtx) -> ();
    turn_complete(TurnEndCtx) -> TurnEndDirective;
    turn_step(TurnStepCtx) -> ();
    tool_check(ToolCheckCtx) -> ToolCheckVerdict;
    tool_call(ToolRunCtx) -> ToolVerdict;
    tool_result(ToolResultCtx) -> ToolResultPatch;
    agent_spawn(SpawnCtx) -> SpawnVerdict;
    agent_finish(AgentFinishCtx) -> ();
    approval_requested(ApprovalRequestCtx) -> ApprovalVerdict;
    approval_resolved(ApprovalResolvedCtx) -> ();
    compact_before(CompactCtx) -> CompactReply;
    compact_after(CompactAfterCtx) -> ();
    mode_changed(ModeChangedCtx) -> ();
    model_changed(ModelChangedCtx) -> ();
    roots_changed(RootsChangedCtx) -> ();
    message_added(MessageAddedCtx) -> ();
    usage_updated(UsageUpdatedCtx) -> ();
    turn_error(TurnErrorCtx) -> ();
    tool_call_marked(ToolRunCtx) -> (ToolVerdict, Vec<PatchMark>);
    inject_notes(InjectCtx) -> Vec<Note>;
}

/// What a spec drives a VM with (`rb.test`, in the host).
impl LuaHost {
    /// Run the handlers of `event` as a spec fires it and return their
    /// answers in the order they run. A handler that fails fails the call,
    /// and names the handler.
    pub async fn fire(
        &self,
        event: rb_schema::hook::HookEvent,
        ctx: serde_json::Value,
    ) -> Result<Vec<serde_json::Value>, String> {
        let hooks = self
            .hooks
            .table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .data_hooks();
        let shared = crate::hooks::SharedCtx::new();
        let mut answers = Vec::new();
        for hook in hooks {
            match hook.sharing(&shared).fire(event, &ctx).await {
                None => {}
                Some(Ok(answer)) => answers.push(answer),
                Some(Err(error)) => {
                    return Err(format!(
                        "the {} handler {} failed: {error}",
                        event.name(),
                        hook.meta().id
                    ));
                }
            }
        }
        Ok(answers)
    }

    /// Run `source` as a callback of this VM, as the user's own code, and
    /// return what it returns.
    pub async fn eval(&self, source: &str) -> Result<serde_json::Value, String> {
        use rb_lua::Owner;
        use rb_lua::attribution::Root;
        let spec = rb_lua::actor::Callback {
            label: "spec eval".to_string(),
            root: Root::new(Owner::User, "spec eval"),
            session: None,
            budget: std::time::Duration::from_secs(5),
            exceeded: "the chunk ran too long without waiting",
            user_started: false,
        };
        let source = source.to_string();
        self.hooks
            .actor
            .call(
                spec,
                tokio_util::sync::CancellationToken::new(),
                std::time::Duration::from_secs(30),
                move |lua| {
                    let function = lua.load(&source).set_name("=spec eval").into_function()?;
                    Ok((function, mlua::MultiValue::new()))
                },
                |_, values| rb_lua::json::from_lua(&rb_lua::actor::first(values)),
            )
            .await
            .map_err(|e| e.to_string())
    }
}

/// Helpers for tests elsewhere in the crate that need the shipped policy.
#[cfg(test)]
pub mod test_support {
    use super::LuaHost;
    use rb_tools::permissions::PermissionEngine;
    use std::sync::Arc;

    /// A host with the bundled plugins loaded, and an engine over its permission
    /// registry: what a session runtime builds before any user `init.lua`.
    pub fn bundled_engine() -> (Arc<LuaHost>, PermissionEngine) {
        let host = LuaHost::new().expect("lua host");
        host.load_bundled().expect("stdlib loads");
        let engine = PermissionEngine::new(host.registry());
        (Arc::new(host), engine)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DropMarker(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for DropMarker {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Regression: a session's VM leaked once its `init.lua` called `rb.on`.
    /// Every session open and every `/reload` left a VM behind.
    #[test]
    fn a_host_whose_init_registered_a_handler_frees_its_vm() {
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let host = LuaHost::new().expect("LuaHost::new ok");
        host.load_bundled().expect("load_bundled ok");
        host.lua.set_app_data(DropMarker(dropped.clone()));
        lua_exec(
            host.lua
                .load(
                    r#"
                    rb.on("tool.call", function(ctx) end)
                    rb.on("turn.complete", function(ctx) end, { priority = 10 })
                "#,
                )
                .set_name("test_on")
                .exec(),
            "test_on",
        )
        .expect("lua ok");

        drop(host);

        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn stdlib_loads_default_agents_team_templates_and_pipelines() {
        let host = LuaHost::new().expect("LuaHost::new ok");
        host.load_bundled().expect("load_bundled ok");

        let agents_reg = host.agents_registry();
        let locked = agents_reg.lock().unwrap();

        for name in [
            "explore",
            "planner",
            "executor",
            "reviewer",
            "verifier",
            "writer",
            "quick_task",
        ] {
            assert!(
                locked.get_agent(name).is_some(),
                "expected bundled agent {name}"
            );
        }
        for name in ["solo", "implementation", "research-plan", "review-only"] {
            assert!(
                locked.get_team_template(name).is_some(),
                "expected bundled template {name}"
            );
        }
        for name in ["explore-plan", "implementation-review", "parallel-review"] {
            assert!(
                locked.get_pipeline(name).is_some(),
                "expected bundled pipeline {name}"
            );
        }

        // The whole default graph must validate as-is — proves no defaults
        // reference unknown agents or have invalid waits_for / cycles.
        locked.validate().expect("default catalog should validate");
    }

    #[test]
    fn stdlib_agents_have_the_tools_their_role_needs() {
        use rb_agent::agents::ToolCapability;

        let host = LuaHost::new().expect("LuaHost::new ok");
        host.load_bundled().expect("load_bundled ok");
        let agents_reg = host.agents_registry();
        let locked = agents_reg.lock().unwrap();

        let tools_of = |name: &str| -> Vec<String> {
            match &locked.get_agent(name).expect("agent").tools {
                ToolCapability::Named { names } => names.clone(),
                other => panic!("{name} must list its tools, got {other:?}"),
            }
        };
        let has = |name: &str, tool: &str| tools_of(name).iter().any(|t| t == tool);

        for agent in locked.list_agents() {
            // A fork keeps its parent's tools, so it lists none of its own.
            if agent.name == "fork" {
                continue;
            }
            for tool in ["read_file", "grep", "glob"] {
                assert!(has(&agent.name, tool), "{} lacks {tool}", agent.name);
            }
            assert!(
                agent.description.trim().len() > 40,
                "{} needs a description the model can choose by",
                agent.name
            );
        }
        // Investigation roles omit the file editing tools.
        for name in ["explore", "planner", "reviewer", "verifier"] {
            assert!(
                !has(name, "edit_file") && !has(name, "write_file"),
                "{name}"
            );
        }
        // Agents that change files can edit existing ones and create new ones.
        for name in ["executor", "writer", "quick_task"] {
            assert!(has(name, "edit_file") && has(name, "write_file"), "{name}");
        }
        // Commands: the agents that build, test or inspect history.
        for name in [
            "explore",
            "planner",
            "reviewer",
            "verifier",
            "executor",
            "quick_task",
        ] {
            assert!(has(name, "shell"), "{name}");
        }
        assert!(!has("writer", "shell"));
    }

    #[test]
    fn stdlib_agents_do_not_cap_output_at_4096_tokens() {
        // Reasoning tokens count toward `max_tokens`, so 4096 truncates
        // replies. An agent without a cap gets its model's limit from the
        // registry.
        let host = LuaHost::new().expect("LuaHost::new ok");
        host.load_bundled().expect("load_bundled ok");
        let agents_reg = host.agents_registry();
        let locked = agents_reg.lock().unwrap();
        for agent in locked.list_agents() {
            assert_ne!(
                agent.model.max_tokens,
                Some(4096),
                "{} caps output at 4096",
                agent.name
            );
        }
        for name in ["explore", "verifier", "quick_task"] {
            assert_eq!(
                locked.get_agent(name).expect("agent").model.max_tokens,
                None,
                "{name} takes the per-model output limit"
            );
        }
    }

    #[test]
    fn user_can_patch_stdlib_agent() {
        let host = LuaHost::new().expect("LuaHost::new ok");
        host.load_bundled().expect("load_bundled ok");
        lua_exec(
            host.lua
                .load(
                    r#"
                    rb.agents.patch("explore", {
                      model = { max_tokens = 16384 },
                    })
                "#,
                )
                .set_name("user_patch")
                .exec(),
            "user_patch",
        )
        .unwrap();

        let agents_reg = host.agents_registry();
        let locked = agents_reg.lock().unwrap();
        let explore = locked.get_agent("explore").unwrap();
        assert_eq!(explore.model.max_tokens, Some(16384));
        // unrelated fields preserved
        assert_eq!(
            explore.permission,
            rb_agent::agents::AgentPermissionDefaults::default()
        );
    }

    #[test]
    fn stdlib_registers_default_modes_and_rules() {
        let host = LuaHost::new().expect("LuaHost::new ok");
        host.load_bundled().expect("load_bundled ok");

        let registry = host.registry();
        let locked = registry.lock().unwrap();

        locked.mode("plan").expect("mode plan exists");
        locked.mode("regular").expect("mode regular exists");
        locked.mode("dangerous").expect("mode allow exists");

        locked
            .rule("rule.allow-read-file")
            .expect("allow-read-file rule exists");
        locked
            .rule("rule.ask-shell")
            .expect("ask-shell rule exists");
        locked
            .rule("rule.auto-allow-dev-shell")
            .expect("auto-allow-dev-shell rule exists");
        assert!(
            locked.rule("rule.deny-shell-in-plan").is_err(),
            "a rule no mode listed is gone"
        );
        // `cargo test` is a dev command: the dev catalog tags it. No default
        // mode lists `rule.auto-allow-dev-shell`, which reads the tag: auto
        // adds it with `allow.dev_shell`, and the reviewer sees the tag
        // otherwise.
        use rb_tools::permissions::request::{CwdFacts, PermissionCategory, PermissionRequest};
        let mut req = PermissionRequest {
            session_id: "s1".to_string(),
            mode: "plan".to_string(),
            tool: rb_tools::permissions::ToolName::Shell,
            category: PermissionCategory::Execute,
            cwd: CwdFacts {
                raw: "/tmp".into(),
                canonical: "/tmp".into(),
                inside_workspace: true,
            },
            command: Some(rb_tools::permissions::shell::analyze_shell_command(
                "cargo test --workspace",
            )),
            resources: Vec::new(),
            tags: vec!["tool.shell".to_string()],
            reroot: None,
        };
        locked.classify(&mut req);
        assert_eq!(
            req.tags,
            ["tool.shell", "effect.dev", "cmd.cargo.test"],
            "the dev catalog tags cargo test"
        );
    }

    #[test]
    fn stdlib_registers_rb_providers_with_builtins() {
        let host = LuaHost::new().expect("LuaHost::new ok");
        host.load_bundled().expect("load_bundled ok");

        let registry = host.providers_registry();
        let locked = registry.lock().unwrap();
        let names = locked.names();
        for entry in rb_providers::config::builtin_catalog() {
            let required = &entry.name;
            assert!(
                names.iter().any(|n| n == required),
                "built-in provider {required} registered by stdlib"
            );
        }
    }

    #[test]
    fn builtin_stdlib_modules_are_requireable() {
        // Built-ins load as normal Lua modules (preload + require), so users
        // can `require("rb.providers")` to inspect/extend them — no fixed-path
        // include_str! convention exposed to config authors.
        let host = LuaHost::new().expect("LuaHost::new ok");
        host.load_bundled().expect("load_bundled ok");
        lua_exec(
            host.lua
                .load(r#"require("rb.providers"); require("rb.permissions.modes")"#)
                .set_name("require_builtins")
                .exec(),
            "require_builtins",
        )
        .expect("built-ins are require-able");
    }

    #[test]
    fn user_modules_resolve_via_require() {
        // Neovim-style modular config: a single init.lua OR many modules the
        // user require()s, resolved from their config / project dirs.
        let host = LuaHost::new().expect("LuaHost::new ok");
        host.load_bundled().expect("load_bundled ok");

        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        std::fs::write(dir.join("mymod.lua"), "return { value = 42 }\n").unwrap();
        std::fs::create_dir_all(dir.join("pkg")).unwrap();
        // pkg/init.lua — resolved by require("pkg")
        std::fs::write(dir.join("pkg/init.lua"), "return { from = 'pkg.init' }\n").unwrap();
        // pkg/sub.lua — resolved by require("pkg.sub") (dot -> separator)
        std::fs::write(dir.join("pkg/sub.lua"), "return { from = 'pkg.sub' }\n").unwrap();

        host.setup_require_paths(&[dir])
            .expect("setup_require_paths");

        lua_exec(
            host.lua
                .load(
                    r#"
                    local m = require("mymod")
                    assert(m.value == 42, "mymod.value")
                    local p = require("pkg")
                    assert(p.from == "pkg.init", "pkg.init via require('pkg')")
                    local s = require("pkg.sub")
                    assert(s.from == "pkg.sub", "pkg.sub via dotted name")
                "#,
                )
                .set_name("require_user_modules")
                .exec(),
            "require_user_modules",
        )
        .expect("user modules resolve via require");
    }

    /// Regression (`maps/lua-daemon.md` defect 5): `while true do end` in an
    /// `init.lua` hung session open, `/reload` and daemon start. The file runs
    /// under the load budget now.
    #[test]
    fn a_user_init_that_never_returns_fails_the_load() {
        let host = LuaHost::new()
            .expect("host")
            .with_load_budget(Duration::from_millis(100));
        host.load_bundled().expect("stdlib");
        let tmp = tempfile::tempdir().expect("tempdir");
        let init = tmp.path().join("init.lua");
        std::fs::write(&init, "while true do end").expect("write");
        let error = host
            .load_user_init(&init)
            .expect_err("a runaway init fails");
        assert!(error.to_string().contains("budget exceeded"), "{error}");
        // The host works afterwards, with the stdlib intact.
        assert!(host.registry().lock().unwrap().mode("regular").is_ok());
    }

    /// Regression for A12: a coroutine a script makes escaped the deadline.
    #[test]
    fn a_coroutine_in_a_user_init_hits_the_deadline() {
        let host = LuaHost::new()
            .expect("host")
            .with_load_budget(Duration::from_millis(100));
        let tmp = tempfile::tempdir().expect("tempdir");
        let init = tmp.path().join("init.lua");
        std::fs::write(
            &init,
            "coroutine.wrap(function() coroutine.wrap(function() while true do end end)() end)()",
        )
        .expect("write");
        let error = host
            .load_user_init(&init)
            .expect_err("a runaway coroutine fails");
        assert!(error.to_string().contains("budget exceeded"), "{error}");
    }

    #[test]
    fn the_core_namespaces_and_a_descriptor_for_each_are_there() {
        let host = LuaHost::new().expect("host");
        host.load_bundled().expect("stdlib");
        lua_exec(
            host.lua
                .load(
                    r#"
                    assert(rb.api_level == 1)
                    assert(rb.json.decode(rb.json.encode({ a = { 1, 2 } })).a[2] == 2)
                    assert(type(rb.log.info) == "function")
                    assert(rb.has("nothing") == false)
                    assert(#rb.rtp.list() >= 0)
                "#,
                )
                .set_name("core")
                .exec(),
            "core",
        )
        .expect("core namespaces");
    }

    #[test]
    fn require_walks_the_runtime_path_and_never_the_working_directory() {
        let host = LuaHost::new().expect("host");
        host.load_bundled().expect("stdlib");
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(tmp.path().join("lua")).unwrap();
        std::fs::write(tmp.path().join("lua/neo.lua"), "return { from = 'lua' }").unwrap();
        std::fs::write(tmp.path().join("flat.lua"), "return { from = 'flat' }").unwrap();
        host.setup_require_paths(&[tmp.path()]).expect("roots");
        let (package_path, found): (String, bool) = host
            .lua
            .load(
                r#"
                local ok = require("neo").from == "lua" and require("flat").from == "flat"
                return package.path, ok
            "#,
            )
            .eval()
            .expect("eval");
        assert_eq!(package_path, "", "package.path is empty: no ./?.lua lookup");
        assert!(found);
        assert!(
            host.lua
                .load("return pcall(require, 'not_there')")
                .eval::<bool>()
                .is_ok()
        );
    }

    #[test]
    fn the_string_metatable_is_locked_and_the_full_library_is_kept_for_user_files() {
        let host = LuaHost::new().expect("host");
        let (locked, io_there): (bool, bool) = host
            .lua
            .load("return getmetatable('') == false, io ~= nil and os.execute ~= nil")
            .eval()
            .expect("eval");
        assert!(locked);
        assert!(
            io_there,
            "the user's own init.lua keeps the standard library"
        );
    }
}

/// The table `rb.<name>`, made when it is missing.
fn namespace(lua: &mlua::Lua, name: &str) -> mlua::Result<mlua::Table> {
    let rb = rb_lua::rb_table(lua)?;
    match rb.get::<Option<mlua::Table>>(name)? {
        Some(table) => Ok(table),
        None => {
            let table = lua.create_table()?;
            rb.set(name, table.clone())?;
            Ok(table)
        }
    }
}
