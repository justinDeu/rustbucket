//! The daemon VM (plugins 7.3 and A1): the one Lua VM the engine keeps for
//! what outlives a session. It resolves the providers, holds the `service/`
//! halves of plugins, runs the handlers of the daemon's events and answers
//! `rb.sessions`.
//!
//! It loads the plugins every client gets (bundled, installed and user) and
//! the user's global `init.lua`, once, in the order of the loader: the
//! user's files first, then each plugin's `service/` half and `config`. The
//! session-only namespaces exist in it as scratch: the one `init.lua` every
//! VM runs calls them here too, and what they hold is thrown away when the
//! load is over ([`LuaHost::freeze_scratch`]).
//!
//! Boot builds one of these and no other VM. Reload builds a second beside it
//! and swaps it in when it loads clean (`Engine::reload_daemon_scripts`).

use super::LuaHost;
use super::loader::ConfigError;
use super::loader::{self, LoadPlan};
use super::provider_load::ProviderLoad;
use crate::config::Paths;
use crate::config::grants::GrantStore;
use crate::plugins::discover::{PluginSources, Scope, discover};
use crate::plugins::{Candidate, ResolvedSet};
use anyhow::Result;
use rb_lua::doc::VmKind;
use rb_schema::hook::DaemonEvent;
use rb_schema::plugin::{Phase, PluginInfo};
use rb_tools::exec::Exec;
use std::path::PathBuf;
use std::sync::Arc;

pub struct DaemonVm {
    host: Arc<LuaHost>,
    /// The plugins every client gets, as the VM loaded them, with what
    /// loading them found.
    set: ResolvedSet,
    /// What it declared for providers.
    providers: ProviderLoad,
    /// The user's files that failed to evaluate.
    init_errors: Vec<ConfigError>,
    /// The fingerprint of the files and plugins the VM was built from.
    config_hash: String,
}

impl DaemonVm {
    /// Resolve the client plugin set and load it into a new daemon VM, with
    /// the user's `init.lua` of `paths`. A file that fails to evaluate does
    /// not stop the build: it is logged and listed in
    /// [`DaemonVm::problems`], and the rest loads, so a broken config never
    /// keeps the built-in providers from resolving.
    pub fn build(paths: &Paths, bundled: &[Candidate], exec: &Exec) -> Result<Self> {
        Self::build_with(paths, bundled, &[], exec)
    }

    /// [`DaemonVm::build`] with plugin directories to load besides the
    /// client set, each as a plugin of the session origin
    /// (`EngineBuilder::daemon_plugin_dirs`).
    pub fn build_with(
        paths: &Paths,
        bundled: &[Candidate],
        dirs: &[PathBuf],
        exec: &Exec,
    ) -> Result<Self> {
        Self::build_bootstrap(paths, bundled, dirs, exec, false)
    }

    pub fn build_bootstrap(
        paths: &Paths,
        bundled: &[Candidate],
        dirs: &[PathBuf],
        exec: &Exec,
        dormant: bool,
    ) -> Result<Self> {
        Self::build_gated(paths, bundled, dirs, exec, dormant, None)
    }

    pub fn build_bound(
        paths: &Paths,
        bundled: &[Candidate],
        dirs: &[PathBuf],
        exec: &Exec,
        lifecycle: &crate::admission::Lifecycle,
    ) -> Result<Self> {
        Self::build_gated(paths, bundled, dirs, exec, false, Some(lifecycle))
    }

    fn build_gated(
        paths: &Paths,
        bundled: &[Candidate],
        dirs: &[PathBuf],
        exec: &Exec,
        dormant: bool,
        lifecycle: Option<&crate::admission::Lifecycle>,
    ) -> Result<Self> {
        let scope = if dirs.is_empty() {
            Scope::Client
        } else {
            Scope::Session {
                cwd: &paths.config_dir,
                dirs,
                project_trusted: false,
            }
        };
        let discovery = discover(
            &PluginSources {
                bundled,
                config_dir: &paths.config_dir,
                approvals: GrantStore::at(&paths.state_path).approvals(),
            },
            scope,
            &rb_schema::time::rfc3339_now(),
        );
        let init = paths.init_lua_path();
        // The files half is taken before the load: a file edited while the
        // VM builds then shows as stale rather than going unnoticed.
        let files = crate::fingerprint::files_fingerprint(&crate::fingerprint::FileInputs {
            user_init: &init,
            config_dir: &paths.config_dir,
            project: None,
            state_path: None,
        });
        let candidates = discovery.resolve().infos();
        let plan = LoadPlan {
            kind: VmKind::Daemon,
            discovery: &discovery,
            user_init: Some(&init),
            project: None,
            exec: exec.clone(),
            skills: Default::default(),
            cwd: None,
            context: crate::script::HostContext::for_session(
                paths.data_dir.clone(),
                paths.config_dir.clone(),
                None,
                None,
            ),
        };
        let loaded = match lifecycle {
            Some(lifecycle) => loader::load_bound(&plan, lifecycle),
            None => loader::load_bootstrap(&plan, dormant),
        }?;
        for failure in &loaded.init_errors {
            tracing::warn!(
                path = %failure.path,
                error = %failure.message,
                "the daemon VM could not evaluate a config file; using what loaded before it"
            );
        }
        for failure in crate::script::entries::entry_failures(&loaded.set) {
            tracing::warn!(
                target: "rustbucket::plugin",
                plugin = %failure.plugin,
                file = %failure.file,
                "{} (daemon VM)",
                failure.message
            );
        }
        loaded.host.freeze_scratch()?;
        // A reload's candidate (built bound to the engine's lifecycle) starts
        // its timers when the engine takes it ([`DaemonVm::start_timers`]); a
        // refused one starts none. Boot takes the VM it builds.
        if lifecycle.is_none() {
            loaded.host.start_timers();
        }
        let providers = ProviderLoad::of(&loaded.host)?;
        let config_hash =
            crate::fingerprint::config_fingerprint(&files, &candidates, &loaded.set.infos());
        Ok(Self {
            host: Arc::new(loaded.host),
            set: loaded.set,
            providers,
            init_errors: loaded.init_errors,
            config_hash,
        })
    }

    /// The fingerprint of the config this VM was built from.
    pub fn config_hash(&self) -> &str {
        &self.config_hash
    }

    /// Start the timers the files made: the engine took this VM.
    pub fn start_timers(&self) {
        self.host.start_timers();
    }

    pub fn host(&self) -> &Arc<LuaHost> {
        &self.host
    }

    /// The providers the VM declared, the bundled catalog and the user's
    /// own.
    pub fn providers(&self) -> &[rb_providers::config::ProviderConfig] {
        &self.providers.providers
    }

    pub fn provider_load(&self) -> &ProviderLoad {
        &self.providers
    }

    /// The plugins every client gets, as this VM loaded them.
    pub fn plugin_infos(&self) -> Vec<PluginInfo> {
        self.set.infos()
    }

    /// What the VM's own files got wrong while it loaded, one line each: a
    /// file of the user's that failed to evaluate (it stopped there and the
    /// rest loaded) and an error of a plugin's `service/` half, of a setup or
    /// of the freeze (that plugin failed and the rest loaded). A reload
    /// applies the new VM whatever these say. Diagnostics of the set itself
    /// (a manifest that does not parse, a conflict, a cycle) are in
    /// [`DaemonVm::set_errors`].
    pub fn problems(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .init_errors
            .iter()
            .map(|e| format!("{}: {}", e.path, first_line(&e.message)))
            .collect();
        lines.extend(
            self.error_lines(|phase| matches!(phase, Phase::Load | Phase::Setup | Phase::Freeze)),
        );
        lines
    }

    /// How many effects the scripts tried during a dormant load. Each was
    /// refused; the host builds the VM again after commit to apply them.
    pub fn bootstrap_refusals(&self) -> usize {
        self.host.bootstrap_refusals()
    }

    /// The error diagnostics of resolving the plugin set, which the daemon
    /// runs with: reported, never a reason to keep an old VM.
    pub fn set_errors(&self) -> Vec<String> {
        self.error_lines(|phase| !matches!(phase, Phase::Load | Phase::Setup | Phase::Freeze))
    }

    fn error_lines(&self, wanted: impl Fn(Phase) -> bool) -> Vec<String> {
        self.set
            .all_diagnostics()
            .into_iter()
            .filter(|d| d.is_error() && wanted(d.phase))
            .map(|diagnostic| {
                let place = match (&diagnostic.plugin, &diagnostic.file) {
                    (Some(plugin), Some(file)) => format!("plugin {plugin}, {file}"),
                    (Some(plugin), None) => format!("plugin {plugin}"),
                    (None, _) => "plugins".to_string(),
                };
                format!("{place}: {}", first_line(&diagnostic.message))
            })
            .collect()
    }

    /// Run the handlers of `event`. Must be called inside a tokio runtime.
    pub fn fire(&self, event: DaemonEvent, ctx: &impl serde::Serialize) {
        self.host.fire_daemon(event, ctx);
    }

    /// Wait until the handlers fired so far have run.
    pub async fn settle(&self) {
        self.host.settle_daemon().await;
    }
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default()
}
