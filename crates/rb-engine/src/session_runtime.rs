//! A session's runtime: its own Lua VM, permission engine and mode.

use crate::*;

/// Per-session permission runtime: an isolated Lua VM plus the active
/// mode. Each session gets its own `PermissionEngine` so editing
/// `~/.config/rustbucket/init.lua` only takes effect on the next
/// `OpenSession` (or explicit `/reload`). Running sessions keep their
/// snapshot of the rules they were started with.
///
/// Wrapped in an `Arc` inside the Engine registry so `send_message`
/// can clone a cheap handle and run the turn without holding the
/// outer registry lock.
pub struct SessionRuntime {
    /// Wrapped in Arc so `send_message` and `spawn_child` can hand a
    /// cheap clone to the agent loop without holding the runtime
    /// registry's read lock for the duration of the turn.
    pub engine: Arc<PermissionEngine>,
    /// The session's Lua VM: it evaluated the plugins and the user's
    /// `init.lua`, holds the registries they filled, and runs their hooks.
    /// The engine reads the permission registry it holds.
    pub host: Arc<LuaHost>,
    /// The hooks every event of the session goes to: the engine's Rust hooks
    /// and command hooks, then the Lua handlers. A child agent shares its
    /// parent's.
    pub hooks: Arc<dyn Hooks>,
    /// How many agents above this session: zero at top level, one for the
    /// child of a top-level session.
    pub depth: u32,
    /// Parent chain at spawn time, used for child construction. Live policy
    /// checks use ancestor_ids to find replacements instead.
    pub(crate) ancestors: Vec<Arc<SessionRuntime>>,
    /// Stable lineage for live policy lookups even after an ancestor is rebuilt.
    pub(crate) ancestor_ids: Vec<String>,
    /// Read with `mode_now` when no await is possible: a short critical
    /// section, never held across an await.
    mode: Arc<std::sync::Mutex<String>>,
    /// Set, under the registry's write lock, when the session's runtime was
    /// replaced or removed: a live check reads it without the lock.
    retired: std::sync::atomic::AtomicBool,
    /// Config files that were loaded, in load order (global first, then
    /// project). Empty strings are never included; only paths that
    /// actually existed and evaluated cleanly appear here. A file that
    /// existed but failed to evaluate is recorded in `config_errors`
    /// instead, not here.
    pub loaded_config_paths: Vec<String>,
    /// User `init.lua` files that failed to evaluate during construction.
    /// A broken user config never aborts session boot: the session comes
    /// up on the bundled plugins' defaults and the failures are recorded
    /// here so the daemon can surface them to the client. Empty on a
    /// clean boot.
    pub config_errors: Vec<ConfigError>,
    /// Plugin entry scripts that did not run to the end. The plugin's later
    /// scripts were skipped, and the other plugins loaded.
    pub plugin_errors: Vec<crate::script::entries::EntryFailure>,
    /// The session's system prompt. It is assembled on the session's first
    /// request and replayed unchanged after that, which keeps the provider's
    /// prompt cache valid. It lives here so its lifetime matches the rest of
    /// the session's config: `/reload` builds a fresh runtime, and with it a
    /// prompt assembled from the current sections and instruction files.
    pub system_prompt: Arc<rb_agent::prompt::SessionPrompt>,
    /// What the session's tools keep between calls: the read cache and the
    /// skills already loaded. It lasts as long as the session: `/reload`
    /// hands it to the fresh runtime, and a child agent starts its own.
    pub tool_state: ToolState,
    /// The plugin set the session runs with: resolved when it opened, and
    /// again by `/reload`. A child agent shares its parent's.
    pub plugins: Arc<SessionPlugins>,
    /// A single pending goal turn, local to this live session.
    pub(crate) goal_run: crate::turns::GoalRun,
    /// The working directory of the session the runtime was built for, which
    /// never changes. A dead VM is rebuilt from it without waiting for the
    /// session's lock, which a running turn holds. `None` for a child agent
    /// and a runtime a test built.
    pub working_dir: Option<String>,
    /// The write refusals this session's turns work under: an isolated child
    /// holds the zones that map writes of the real workspace back into its
    /// copy, and a session it spawns inherits them. Empty at top level and
    /// for a child of no isolation.
    pub(crate) write_refusals: rb_tools::scope::WriteRefusals,
    /// The fingerprint of the config files and plugins this runtime's VM was
    /// built from (`rb_script::fingerprint`). A session whose files now hash
    /// differently is stale and reloads at its next turn boundary. Empty for
    /// a runtime a test built.
    pub config_hash: String,
    /// Reload's winning specs and file diagnostics, resolved before publication.
    pub(crate) mcp_snapshot: Option<(Vec<rb_mcp::config::ServerSpec>, Vec<String>)>,
    /// The mode the session would be in but cannot run: no registered mode
    /// matches it, or its reviewer names no provider or model
    /// (`PermissionEngine::reviewer_missing`). The session runs in the
    /// default mode, or in `regular` for a mode that lacks its reviewer,
    /// meanwhile. A reload that finds the mode able to run restores it; a mode
    /// the user sets clears it.
    pub(crate) lost_mode: std::sync::Mutex<Option<String>>,
    /// The VM's `rb.opt`: every value with the patches that set it, which
    /// `/settings` reads. `None` for a child, whose parent holds them.
    pub(crate) options: Option<rb_lua::config::LiveOptions>,
    /// The values of the user's `settings.json` that hide a different one
    /// the user's `init.lua` set.
    pub(crate) settings_hidden: Vec<rb_lua::settings::Hidden>,
    /// What a non-interactive client set for this session's turns.
    ask: std::sync::Mutex<AskPolicy>,
    limits: std::sync::Mutex<TurnLimits>,
    /// The agent definition the session's own turns run as, when a client
    /// asked for one.
    lead_agent: std::sync::Mutex<Option<rb_agent::agents::AgentDefinition>>,
}

/// The tool state of a new session: the plan-mode state, and the skill roots
/// of its plugins, where `use_skill` reads them.
fn tool_state_for(plugins: &SessionPlugins) -> ToolState {
    let mut state = crate::modes::exit_plan::session_state();
    state.insert(plugins.skill_roots.clone());
    state.insert(rb_agent::auto::AutoAuthority::root());
    state.insert(rb_agent::auto::AutoCircuit::default());
    state.insert(rb_agent::auto::WritesSeenThrough::default());
    state
}

pub use rb_script::script::loader::ConfigError;

/// The mode a session opens in when neither the user's files nor a saved
/// choice name one.
pub const SHIPPED_DEFAULT_MODE: &str = "auto";

/// Where a session goes while the mode it wants lacks its reviewer: the
/// shipped default before `auto` was.
pub const UNREVIEWED_FALLBACK: &str = "regular";

impl SessionRuntime {
    /// Build a fresh permission runtime from the session's plugins, then the
    /// user's `init.lua` on top: the order of plugins 2.4.
    ///
    /// `global_init_path` is the user's global `init.lua` (normally
    /// `AppConfig::init_lua_path()`, resolved once at the composition root and
    /// threaded in by the caller). Passing it explicitly keeps runtime
    /// construction free of process-global env reads, so concurrent callers
    /// never race on `RUSTBUCKET_CONFIG_DIR`.
    ///
    /// `project` is a project `.rustbucket/init.lua` the caller trusted itself. The
    /// engine passes none: the load checks the project of the session's
    /// working directory once the user's files have said which plugins are
    /// on, and runs what trust allows.
    #[cfg(test)]
    pub fn new(
        global_init_path: &std::path::Path,
        project: Option<crate::plugins::ProjectInit>,
    ) -> Result<Self> {
        Self::with_hooks(
            global_init_path,
            project,
            |_, _| Vec::new(),
            Exec::local(),
            crate::testing::bundled_session_plugins(rb_tools::skills::SkillRoots::default()),
        )
    }

    /// [`SessionRuntime::new`] for a session the launch unlocked, which has
    /// the launch-only modes.
    #[cfg(test)]
    pub fn new_unlocked(
        global_init_path: &std::path::Path,
        project: Option<crate::plugins::ProjectInit>,
    ) -> Result<Self> {
        Self::with_hooks(
            global_init_path,
            project,
            |_, _| Vec::new(),
            Exec::local(),
            crate::testing::unlocked_session_plugins(rb_tools::skills::SkillRoots::default()),
        )
    }

    /// [`SessionRuntime::new`] with `producers`, the hooks that run before the
    /// session's Lua handlers: the engine's Rust hooks, then command hooks.
    /// They are built from the plugins the session ends up with, which are
    /// fewer than `plugins` when the user's `init.lua` turned one off.
    ///
    /// `plugins` holds what the load starts from: the candidates. The load
    /// runs the user's files, resolves the set
    /// with their spec and loads it; the runtime keeps the set it built.
    pub fn with_hooks(
        global_init_path: &std::path::Path,
        project: Option<crate::plugins::ProjectInit>,
        producers: impl FnOnce(&SessionPlugins, &Exec) -> Vec<Arc<dyn Hooks>>,
        exec: Exec,
        plugins: Arc<SessionPlugins>,
    ) -> Result<Self> {
        let runtime = Self::with_hooks_held(global_init_path, project, producers, exec, plugins)?;
        runtime.host.start_timers();
        Ok(runtime)
    }

    /// [`SessionRuntime::with_hooks`] whose timers wait: the caller starts
    /// them with `host.start_timers()` once it takes the runtime, so one a
    /// reload refuses never runs a timer.
    pub(crate) fn with_hooks_held(
        global_init_path: &std::path::Path,
        project: Option<crate::plugins::ProjectInit>,
        producers: impl FnOnce(&SessionPlugins, &Exec) -> Vec<Arc<dyn Hooks>>,
        exec: Exec,
        plugins: Arc<SessionPlugins>,
    ) -> Result<Self> {
        Self::with_hooks_bound(global_init_path, project, producers, exec, plugins, None)
    }

    pub(crate) fn with_hooks_bound(
        global_init_path: &std::path::Path,
        project: Option<crate::plugins::ProjectInit>,
        producers: impl FnOnce(&SessionPlugins, &Exec) -> Vec<Arc<dyn Hooks>>,
        exec: Exec,
        plugins: Arc<SessionPlugins>,
        lifecycle: Option<&crate::handoff::Lifecycle>,
    ) -> Result<Self> {
        let global_path = global_init_path;

        // A project's init.lua runs with the full Lua library and can
        // redefine the permission modes, so one in a cloned repository does
        // not run until the user trusts the workspace. The load runs it from
        // the bytes the trust check hashed, and the session tells the user
        // what waited (`WorkspaceTrust::notice`).
        let project_init = project;

        // Fault-isolate user init: a broken global or project `init.lua`
        // must not abort session boot. The plugins' defaults (including the
        // required permission modes) load before any user config runs, so a
        // failed user init leaves those defaults intact. Each failure is
        // recorded so the daemon can surface it; the session keeps going on
        // the built-ins.
        let session_exec = exec.clone();
        let trust_store = plugins
            .trust_store
            .as_ref()
            .map(crate::config::trust::TrustStore::at);
        let project = match (&project_init, &trust_store, plugins.cwd.as_deref()) {
            (Some(init), _, _) => Some(crate::script::loader::ProjectPlan::Trusted(
                crate::script::loader::TrustedInit {
                    path: &init.path,
                    source: &init.source,
                    approved: &init.approved,
                },
            )),
            (None, Some(store), Some(cwd)) => Some(crate::script::loader::ProjectPlan::Assess {
                cwd,
                trust: store,
                run_trust: plugins.run.trust,
            }),
            _ => None,
        };
        let plan = crate::script::loader::LoadPlan {
            kind: rb_lua::doc::VmKind::Session,
            discovery: &plugins.discovery,
            user_init: Some(global_path),
            project,
            exec,
            skills: plugins.skill_roots.clone(),
            cwd: plugins.cwd.as_deref(),
            context: plugins.context.clone(),
        };
        let loaded = match lifecycle {
            Some(lifecycle) => crate::script::loader::load_bound(&plan, lifecycle),
            None => crate::script::loader::load(&plan),
        }?;
        let mut loaded = loaded;
        // The launch-only modes stay only in an unlocked session: the launch
        // flag, or the user's own `default_mode`. Everything downstream then
        // sees an unknown mode.
        let sealed = loaded.host.seal_launch_modes(plugins.run.dangerous);
        // The mode the session opens in. Without one registered (the
        // permissions component is off or failed) the session still opens,
        // in a built-in mode that asks before every action, and says why.
        let mut config_errors = std::mem::take(&mut loaded.init_errors);
        let mut unreviewed = None;
        let default_mode = {
            let engine = PermissionEngine::new(loaded.host.registry());
            let named = loaded.host.default_permission_mode();
            let wanted = named
                .clone()
                .unwrap_or_else(|| SHIPPED_DEFAULT_MODE.to_string());
            if engine.has_mode(&wanted) && !engine.reviewer_missing(&wanted).is_empty() {
                // A mode whose reviewer the user has not named does not run:
                // the session opens in `regular` and comes back to the mode
                // once a reload finds the reviewer named.
                unreviewed = Some(wanted);
                if engine.has_mode(UNREVIEWED_FALLBACK) {
                    UNREVIEWED_FALLBACK.to_string()
                } else {
                    fallback_mode(&loaded.host, &mut loaded.set, UNREVIEWED_FALLBACK)
                }
            } else if engine.has_mode(&wanted) {
                wanted
            } else if named.is_none() && engine.has_mode("regular") {
                // The shipped default is gone (a replaced permissions
                // component): the mode it replaced, quietly.
                "regular".to_string()
            } else if engine.has_mode("regular") {
                let why = if sealed.contains(&wanted) {
                    "is launch-only and this session is not unlocked: start it with \
                     --dangerous, or set rb.opt.permissions.default_mode in your own \
                     init.lua"
                } else {
                    "is not registered"
                };
                config_errors.push(ConfigError {
                    path: global_path.to_string_lossy().into_owned(),
                    message: format!(
                        "the default permission mode '{wanted}' {why}. The session opens in \
                         'regular'"
                    ),
                });
                "regular".to_string()
            } else {
                // The shipped default is not the user's word: name the mode
                // it replaced.
                let named = named.as_deref().unwrap_or(UNREVIEWED_FALLBACK);
                fallback_mode(&loaded.host, &mut loaded.set, named)
            }
        };
        // The plugins the VM was built from, with what loading them found,
        // and the project's trust as the load decided it.
        let plugins = Arc::new(plugins.with_set(&loaded));
        let host = loaded.host;
        let options = rb_lua::config::LiveOptions::of(host.lua());
        let settings_hidden = loaded.settings_hidden;
        let prompt_plan = Arc::new(loaded.prompt);
        let loaded_paths = loaded.loaded_paths;
        // The plugin scripts that failed, for the transcript.
        let plugin_errors = crate::script::entries::entry_failures(&plugins.set);
        for failure in &plugin_errors {
            tracing::warn!(
                target: "rustbucket::plugin",
                plugin = %failure.plugin,
                file = %failure.file,
                "{}",
                failure.message
            );
        }

        // The harness's own files are protected by where they are: the config
        // dir and the data dir.
        let engine = PermissionEngine::new(host.registry()).with_harness_dirs(
            [
                plugins.context.config_dir.clone(),
                plugins.context.data_dir.clone(),
            ]
            .into_iter()
            .flatten(),
        );
        let host = Arc::new(host);
        // The command hooks start their programs through the session's
        // `Exec`, with the wrappers its scripts registered.
        let hook_exec = session_exec.with_wrapper(host.exec_wrapper());
        let mut bus = HookBus::new(producers(&plugins, &hook_exec));
        bus.push(host.clone());
        Ok(Self {
            engine: Arc::new(engine),
            host,
            hooks: Arc::new(bus),
            depth: 0,
            ancestors: Vec::new(),
            ancestor_ids: Vec::new(),
            mode: Arc::new(std::sync::Mutex::new(default_mode)),
            retired: std::sync::atomic::AtomicBool::new(false),
            options,
            settings_hidden,
            loaded_config_paths: loaded_paths,
            config_errors,
            plugin_errors,
            // The global init path's parent is the config dir, the same
            // directory the require path above is rooted at. A bare file
            // name has an empty parent, which is no directory at all.
            system_prompt: Arc::new(
                rb_agent::prompt::SessionPrompt::new(
                    global_path
                        .parent()
                        .filter(|dir| !dir.as_os_str().is_empty())
                        .map(std::path::Path::to_path_buf),
                )
                .project_files(plugins.trust.allows())
                .plan(prompt_plan),
            ),
            tool_state: tool_state_for(&plugins),
            goal_run: Default::default(),
            plugins,
            working_dir: None,
            write_refusals: Default::default(),
            config_hash: String::new(),
            mcp_snapshot: None,
            lost_mode: std::sync::Mutex::new(unreviewed),
            ask: std::sync::Mutex::new(AskPolicy::default()),
            limits: std::sync::Mutex::new(TurnLimits::default()),
            lead_agent: std::sync::Mutex::new(None),
        })
    }

    /// Settle `mode` as the session's mode when it can run: a mode whose
    /// reviewer the user has not named stays wanted (`lost_mode`) and the
    /// session keeps the mode it has. Whether the session took `mode`.
    pub(crate) async fn take_mode_if_reviewed(&self, mode: String) -> bool {
        if !self.engine.reviewer_missing(&mode).is_empty() {
            *self.lost_mode.lock().unwrap_or_else(|e| e.into_inner()) = Some(mode);
            return false;
        }
        *self.lost_mode.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.set_mode(mode).await;
        true
    }

    /// The notice that the mode the session wants lacks its reviewer, and
    /// which mode it runs in meanwhile. `None` when nothing waits for one.
    pub(crate) async fn unavailable_notice(&self, session_id: &str) -> Option<ServerEvent> {
        let wanted = self
            .lost_mode
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        if !self.engine.has_mode(&wanted) {
            return None;
        }
        let missing = self.engine.reviewer_missing(&wanted);
        if missing.is_empty() {
            return None;
        }
        Some(ServerEvent::ModeUnavailable {
            session_id: session_id.to_string(),
            label: self.engine.mode_label(&wanted),
            mode: wanted,
            fallback: Some(self.current_mode().await),
            missing: missing.into_iter().map(str::to_string).collect(),
        })
    }

    /// What a call that would ask does in this session's next turn.
    pub fn ask_policy(&self) -> AskPolicy {
        *self.ask.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Change what a call that would ask does. Takes effect from the next
    /// turn.
    pub fn set_ask_policy(&self, policy: AskPolicy) {
        *self.ask.lock().unwrap_or_else(|e| e.into_inner()) = policy;
    }

    /// The limits in force for this session's next turn.
    pub fn turn_limits(&self) -> TurnLimits {
        *self.limits.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Change the session's turn limits. Takes effect from the next turn.
    pub fn update_turn_limits(&self, change: impl FnOnce(&mut TurnLimits)) {
        change(&mut self.limits.lock().unwrap_or_else(|e| e.into_inner()));
    }

    /// The runtime of a child agent of this session. The child shares loaded
    /// config but owns its standing grants, mode and prompt. It
    /// inherits the ask policy, so a call that would ask cannot stall a turn no
    /// one is watching, and no turn cap: the cap counts the parent's turns.
    pub(crate) fn child(&self, mode: String) -> Self {
        Self {
            engine: Arc::new(self.engine.fork()),
            host: self.host.clone(),
            hooks: self.hooks.clone(),
            depth: self.depth + 1,
            goal_run: Default::default(),
            ancestors: Vec::new(),
            ancestor_ids: Vec::new(),
            mode: Arc::new(std::sync::Mutex::new(mode)),
            retired: std::sync::atomic::AtomicBool::new(false),
            loaded_config_paths: self.loaded_config_paths.clone(),
            // The child evaluates no init.lua of its own, so it has no config
            // errors to record. Any parent init failures were already
            // surfaced when the parent session opened; do not re-surface
            // them per spawn.
            config_errors: Vec::new(),
            plugin_errors: Vec::new(),
            // The child assembles its own prompt (its agent's prompt, the
            // subagent contract, the instruction files for its cwd) from the
            // same config dir and the same sections.
            system_prompt: Arc::new(
                rb_agent::prompt::SessionPrompt::new(
                    self.system_prompt
                        .config_dir()
                        .map(std::path::Path::to_path_buf),
                )
                .project_files(self.system_prompt.reads_project_files())
                .shape(rb_schema::prompt::Shape::Child)
                .plan(self.system_prompt.get_plan().clone()),
            ),
            // The child's session is its own: what the parent read or loaded
            // is not in the child's context. It sees the parent's plugins'
            // skills, though.
            tool_state: self.child_tool_state(),
            plugins: self.plugins.clone(),
            working_dir: None,
            // What the parent's writes were refused by, this child's are too:
            // an isolated child of an isolated child keeps the zones that
            // hold its parent in its copy.
            write_refusals: self.write_refusals.clone(),
            config_hash: self.config_hash.clone(),
            mcp_snapshot: None,
            lost_mode: std::sync::Mutex::new(None),
            options: None,
            settings_hidden: Vec::new(),
            ask: std::sync::Mutex::new(self.ask_policy()),
            limits: std::sync::Mutex::new(TurnLimits::default()),
            lead_agent: std::sync::Mutex::new(None),
        }
    }

    /// A fresh tool state for a child, holding the skill roots the session's
    /// plugins gave it, when it has any.
    fn child_tool_state(&self) -> ToolState {
        let mut state = ToolState::for_session();
        state.insert(rb_agent::auto::AutoCircuit::default());
        // A child's written-paths window starts empty: nothing its reviewer
        // was told about has run under this state yet.
        state.insert(rb_agent::auto::WritesSeenThrough::default());
        if let Some(authority) = self.tool_state.get::<rb_agent::auto::AutoAuthority>() {
            state.insert(authority.descendant());
        }
        if let Some(roots) = self.tool_state.get::<rb_tools::skills::SkillRoots>() {
            state.insert(roots.clone());
        }
        state
    }

    /// Carry `state` over from the runtime this one replaces: the session
    /// goes on with what it read and loaded. The skill roots stay the ones of
    /// this runtime's plugins.
    pub fn adopt_tool_state(&mut self, mut state: ToolState) {
        state.insert(self.plugins.skill_roots.clone());
        self.tool_state = state;
    }

    /// The write refusals this session's turns work under. An isolated child
    /// holds the zones that map writes of the real workspace back into its
    /// copy, and whatever spawns a child of the session passes them on, so a
    /// grandchild of an isolated child never writes through the copy's back.
    pub fn write_refusals(&self) -> &rb_tools::scope::WriteRefusals {
        &self.write_refusals
    }

    /// The agent definition the session's own turns run as, if a client
    /// chose one.
    pub fn lead_agent(&self) -> Option<rb_agent::agents::AgentDefinition> {
        self.lead_agent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Run the session's own turns as `agent`. Takes effect from the next
    /// turn, though the system prompt is fixed once the first request went
    /// out.
    pub fn set_lead_agent(&self, agent: rb_agent::agents::AgentDefinition) {
        *self.lead_agent.lock().unwrap_or_else(|e| e.into_inner()) = Some(agent);
    }

    pub async fn current_mode(&self) -> String {
        self.mode_now()
    }

    /// Mark the runtime as no longer the session's.
    pub(crate) fn retire(&self) {
        self.retired
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// True once the session's runtime was replaced or removed.
    pub(crate) fn is_retired(&self) -> bool {
        self.retired.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The mode for a caller that cannot await: a Lua binding.
    pub fn mode_now(&self) -> String {
        self.mode.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn mode_handle(&self) -> Arc<std::sync::Mutex<String>> {
        self.mode.clone()
    }

    pub async fn set_mode(&self, m: String) {
        *self.mode.lock().unwrap_or_else(|e| e.into_inner()) = m;
    }

    /// Resolved provider registry as evaluated by this session's own Lua VM
    /// (global + project `init.lua`). Reading providers here reuses the single
    /// evaluation the runtime already performed at construction, so provider
    /// resolution no longer spins up a throwaway VM that re-runs `init.lua`.
    ///
    /// Takes the registry lock briefly and returns an owned snapshot; the lock
    /// is never held across an await.
    pub fn providers(&self) -> Result<Vec<ProviderConfig>> {
        let registry = self.host.providers_registry();
        let locked = registry
            .lock()
            .map_err(|e| anyhow!("provider registry lock poisoned: {e}"))?;
        Ok(locked.all())
    }
}

/// Register the built-in mode that asks before every action, report why the
/// session has no other as an error of the set, and return its name.
fn fallback_mode(
    host: &crate::script::LuaHost,
    set: &mut crate::plugins::ResolvedSet,
    wanted: &str,
) -> String {
    let cause = match set.get("permissions") {
        Some(plugin) if !plugin.info.enabled => format!(
            "the permissions component is off ({})",
            plugin.info.disabled_reason.as_deref().unwrap_or("disabled")
        ),
        Some(_) => format!("the permissions component registered no mode '{wanted}' or 'regular'"),
        None => "there is no permissions component".to_string(),
    };
    let message = format!(
        "no permission mode is registered: {cause}. The session opens in the built-in mode \
         '{}', which asks before every action. Turn the component back on with \
         rb.opt.permissions.enabled = true, or register a mode",
        rb_tools::permissions::registry::FALLBACK_MODE
    );
    tracing::error!(target: "rustbucket::plugin", "{message}");
    set.push_diagnostic(
        Some("permissions"),
        rb_schema::plugin::PluginDiagnostic::new(
            Some("permissions"),
            rb_schema::registry::Layer::Plugin,
            rb_schema::plugin::Severity::Error,
            rb_schema::plugin::Phase::Load,
            message,
            &rb_schema::time::rfc3339_now(),
        ),
    );
    let registry = host.registry();
    let mut registry = registry.lock().unwrap_or_else(|e| e.into_inner());
    registry.register_mode(rb_tools::permissions::PermissionMode::fallback());
    rb_tools::permissions::registry::FALLBACK_MODE.to_string()
}
