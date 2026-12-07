//! The plugin set of the engine's clients and sessions: where the engine
//! looks for plugins, what a session gets from its set, and the replies to
//! `ListPlugins` and the handshake.

use crate::config::grants::GrantStore;
use crate::config::trust::TrustStore;
use crate::plugins::discover::{Discovery, PluginSources, Scope, discover};
use crate::plugins::{Candidate, GrantApproval, ResolvedSet, WorkspaceTrust};
use crate::*;
use rb_schema::plugin::PluginInfo;
use std::path::{Path, PathBuf};

/// What a session takes from its resolved plugin set.
#[derive(Clone, Debug, Default)]
pub struct SessionPlugins {
    pub set: Arc<ResolvedSet>,
    /// The `--plugin-dir` entries the session was opened with, kept for a
    /// reload.
    pub dirs: Vec<PathBuf>,
    /// Where the session finds skills: the user's and the project's, and
    /// each enabled plugin's `skills/`.
    pub skill_roots: rb_tools::skills::SkillRoots,
    /// Whether the workspace's project code may load, and what waits for
    /// trust. A set built without a decision loads none.
    pub trust: WorkspaceTrust,
    /// What the client that opened the session gave it for itself, kept
    /// for a reload.
    pub run: RunAuthority,
    /// The session's working directory, which its project skills are found
    /// from.
    pub cwd: Option<PathBuf>,
    /// What the VM's bindings are told: where the data, the config and the
    /// home directory are, the session's directory and the session itself.
    pub context: crate::script::HostContext,
    /// The candidates the session's load starts from. The load resolves
    /// `set` from them.
    pub discovery: Arc<Discovery>,
    /// Where the user's trust decisions are kept: the load checks the
    /// project against it. `None` loads no project.
    pub trust_store: Option<PathBuf>,
    /// The globs the plugins the user's files enable treat as project code,
    /// which `/trust` hashes with the project's own files.
    pub project_code: Vec<String>,
}

/// What a client gives its session for itself and records nowhere: trust in
/// the workspace (`rustbucket run --trust`), grants (`rustbucket run --grant`)
/// and the unlock of the launch-only modes (`--dangerous`).
#[derive(Clone, Debug, Default)]
pub struct RunAuthority {
    pub trust: bool,
    pub grants: Vec<GrantApproval>,
    /// The launch unlocked the launch-only modes (`--dangerous`). Kept with
    /// the rest of what the client gave the session, so a reload, a rebuild
    /// and a child agent's runtime reapply it.
    pub dangerous: bool,
}

/// Where the workspace of `cwd` stands with the user, for a process that has
/// no engine: `rustbucket trust`. `dirs` are the `--plugin-dir` entries, whose
/// manifests may declare project files as code. The daemon would reach the
/// same answer for a session opened with the same directories.
pub fn assess_workspace(
    paths: &crate::config::Paths,
    bundled: &[Candidate],
    cwd: &Path,
    dirs: &[PathBuf],
) -> WorkspaceTrust {
    let sources = PluginSources {
        bundled,
        config_dir: &paths.config_dir,
        approvals: GrantStore::at(&paths.state_path).approvals(),
    };
    let discovery = discover(
        &sources,
        Scope::Session {
            cwd,
            dirs,
            project_trusted: false,
        },
        &rb_ipc::stream::rfc3339_now(),
    );
    // The plugins the user's files enable say which project files are code.
    let project_code =
        crate::script::loader::project_code(&discovery, Some(&paths.init_lua_path()))
            .unwrap_or_default();
    WorkspaceTrust::assess(
        cwd,
        &TrustStore::at(&paths.state_path),
        false,
        &project_code,
        &[],
    )
}

impl SessionPlugins {
    /// The same session with another resolved set: the one a VM was built
    /// from after it turned plugins off. The plugins' skill directories
    /// follow the set, and the directories the scripts registered join.
    pub(crate) fn with_set(&self, loaded: &crate::script::loader::Loaded) -> SessionPlugins {
        let set = loaded.set.clone();
        let mut skill_roots = self.skill_roots.clone();
        skill_roots.plugins = set.skill_dirs();
        skill_roots.registered = loaded.skill_roots.clone();
        let mut context = self.context.clone();
        let mut trust = self.trust.clone();
        if self.trust_store.is_some() {
            trust = loaded.trust.clone();
            // The project's `rb.store` is named by the directory trust keeps
            // its record under. Only a workspace that may load code needs it.
            context.project_dir = trust.allows().then(|| trust.root().to_path_buf());
        }
        SessionPlugins {
            set: Arc::new(set),
            dirs: self.dirs.clone(),
            skill_roots,
            trust,
            run: self.run.clone(),
            cwd: self.cwd.clone(),
            context,
            discovery: self.discovery.clone(),
            trust_store: self.trust_store.clone(),
            project_code: loaded.project_code.clone(),
        }
    }
}

impl Engine {
    /// The files half of a session's config fingerprint (see
    /// `rb_script::fingerprint`), for a session in `cwd` whose plugin set
    /// before the load is `plugins`. Taken before a build, so an edit made
    /// while the VM builds counts as stale. The hashing runs off the async
    /// threads.
    pub(crate) async fn files_hash(&self, cwd: &Path, plugins: &SessionPlugins) -> String {
        let user_init = self.paths.init_lua_path();
        let config_dir = self.paths.config_dir.clone();
        let state_path = self.paths.state_path.clone();
        let cwd = cwd.to_path_buf();
        let globs = rb_script::plugins::project_code_globs(&plugins.set);
        tokio::task::spawn_blocking(move || {
            rb_script::fingerprint::files_fingerprint(&rb_script::fingerprint::FileInputs {
                user_init: &user_init,
                config_dir: &config_dir,
                project: Some((&cwd, &globs)),
                state_path: Some(&state_path),
            })
        })
        .await
        .unwrap_or_default()
    }

    /// The whole fingerprint: `files` from [`Engine::files_hash`], the
    /// plugins found before the load and the set the load kept.
    pub(crate) async fn config_hash_of(
        files: String,
        candidates: Vec<PluginInfo>,
        loaded: Vec<PluginInfo>,
    ) -> String {
        tokio::task::spawn_blocking(move || {
            rb_script::fingerprint::config_fingerprint(&files, &candidates, &loaded)
        })
        .await
        .unwrap_or_default()
    }

    /// Where plugins are found. `bundled` is what the host built the engine
    /// with.
    /// Where the engine finds plugins, with the grants the user decided as
    /// the grants file holds them now.
    fn plugin_sources(&self) -> PluginSources<'_> {
        PluginSources {
            bundled: &self.bundled_plugins,
            config_dir: &self.paths.config_dir,
            approvals: GrantStore::at(&self.paths.state_path).approvals(),
        }
    }

    /// What a new session in `cwd` starts its load from. The plugin
    /// directories are read again, so a plugin added applies to the next
    /// session without a restart.
    ///
    /// The load decides the set and the project's trust: the plugins the
    /// user's files enable say which project files they treat as code, and
    /// those files are part of what the user trusts. `set` here is the set
    /// before any spec, until the load replaces it.
    pub(crate) fn resolve_session_plugins(
        &self,
        cwd: &Path,
        dirs: Vec<PathBuf>,
        run: RunAuthority,
    ) -> SessionPlugins {
        let now = rb_ipc::stream::rfc3339_now();
        let mut sources = self.plugin_sources();
        // The run's own grants go first, so they win over a refusal on file.
        let mut approvals = run.grants.clone();
        approvals.append(&mut sources.approvals);
        sources.approvals = approvals;
        let discovery = discover(
            &sources,
            Scope::Session {
                cwd,
                dirs: &dirs,
                project_trusted: false,
            },
            &now,
        );
        for diagnostic in discovery.diagnostics.iter().filter(|d| d.is_error()) {
            tracing::warn!(target: "rustbucket::plugin", "{}", diagnostic.message);
        }
        let set = discovery.resolve();
        let mut skill_roots = self.paths.skill_roots();
        skill_roots.plugins = set.skill_dirs();
        let context = crate::script::HostContext::for_session(
            self.paths.data_dir.clone(),
            self.paths.config_dir.clone(),
            Some(cwd.to_path_buf()),
            None,
        );
        SessionPlugins {
            set: Arc::new(set),
            dirs,
            skill_roots,
            trust: WorkspaceTrust::default(),
            run,
            cwd: Some(cwd.to_path_buf()),
            context,
            discovery: Arc::new(discovery),
            trust_store: Some(self.paths.state_path.clone()),
            project_code: Vec::new(),
        }
    }

    /// The plugins every client gets: bundled, installed and user plugins.
    /// The handshake carries them, so a client can build its first UI before
    /// any session opens.
    ///
    /// They are the daemon VM's: it ran the user's files once, so the set
    /// carries their spec with no further evaluation. The plugin
    /// directories the daemon itself was started with are not a client's.
    pub async fn client_plugins(&self) -> Result<Vec<PluginInfo>> {
        Ok(self
            .daemon_vm()
            .plugin_infos()
            .into_iter()
            .filter(|plugin| plugin.origin != rb_schema::plugin::PluginOrigin::Session)
            .collect())
    }

    /// The project config `session_id` ran, for its UI: the trusted bytes of
    /// its `.rustbucket/` Lua files and the project root.
    pub async fn session_project_config(
        &self,
        session_id: &str,
    ) -> Option<rb_schema::plugin::ProjectConfig> {
        self.get_runtime(session_id)
            .await?
            .plugins
            .trust
            .ui_config()
    }

    /// The plugins `session_id` runs with, when it is open.
    pub async fn session_plugin_infos(&self, session_id: &str) -> Option<Vec<PluginInfo>> {
        let runtime = self.get_runtime(session_id).await?;
        Some(runtime.plugins.set.infos())
    }

    /// Answer `ListPlugins`: the set of `session_id`, or the client set.
    pub async fn list_plugins(&self, session_id: Option<&str>) -> Result<Vec<ServerEvent>> {
        let plugins = match session_id {
            Some(id) => self
                .session_plugin_infos(id)
                .await
                .ok_or_else(|| anyhow!("no live session: {id}"))?,
            None => self.client_plugins().await?,
        };
        Ok(vec![ServerEvent::PluginList {
            session_id: session_id.map(str::to_string),
            plugins,
        }])
    }

    /// The skill roots of a session: the user's, the project's and its
    /// plugins'. A session whose runtime was not given a plugin set, and one
    /// that is not open, get the engine's own.
    pub(crate) async fn session_skill_roots(
        &self,
        session_id: &str,
    ) -> rb_tools::skills::SkillRoots {
        let roots = match self.get_runtime(session_id).await {
            Some(runtime) => runtime
                .tool_state
                .get::<rb_tools::skills::SkillRoots>()
                .cloned(),
            None => None,
        };
        roots.unwrap_or_else(|| self.paths.skill_roots())
    }
}

/// The line the transcript shows when a session's plugin set has errors: how
/// many, and the first one, so the cause is visible before a `/plugins` view
/// exists. `ListPlugins` has the rest.
pub(crate) fn error_notice(set: &ResolvedSet) -> Option<String> {
    let first = set.all_diagnostics().into_iter().find(|d| d.is_error())?;
    let errors = set.error_count();
    Some(format!(
        "{errors} plugin error{}. First, in {}: {}",
        if errors == 1 { "" } else { "s" },
        first.plugin.as_deref().unwrap_or("config"),
        crate::hooks::clip_text(first.message.lines().next().unwrap_or_default(), 200)
    ))
}

impl EngineBuilder {
    /// The plugins built into the host, as the lowest root of the plugin set.
    pub fn bundled_plugins(mut self, plugins: Vec<Candidate>) -> Self {
        self.bundled_plugins = plugins;
        self
    }

    /// The plugins the host embeds, as a table of `<plugin>/<path>` and
    /// source: what `crates/rustbucket/build.rs` writes from `runtime/` and
    /// `plugins/`.
    pub fn bundle(self, files: &'static [(&'static str, &'static str)]) -> Self {
        self.bundled_plugins(crate::plugins::bundled(files))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUNDLED: &[(&str, &str)] = &[(
        "runtime/compat/plugin.json",
        r#"{ "name": "compat", "project_code": [".claude/settings.json"] }"#,
    )];

    // Regression: `rustbucket trust` assessed with no bundled plugins, so a bundled
    // plugin's `project_code` was in the hash the daemon computed and not in
    // the one the CLI recorded. The session said "changed since you trusted
    // it" for ever, and `rustbucket trust` could not fix it.
    #[test]
    fn a_bundled_plugins_project_files_are_part_of_what_rb_trust_records() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::new(tmp.path().join("data"), tmp.path().join("config"));
        let project = tmp.path().join("project");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        std::fs::create_dir_all(project.join(".claude")).unwrap();
        std::fs::write(project.join(".claude/settings.json"), "{}").unwrap();
        let project = std::fs::canonicalize(&project).unwrap();

        let none = assess_workspace(&paths, &[], &project, &[]);
        assert!(none.items().is_empty(), "no plugin, no project code");

        let bundled = crate::plugins::bundled(BUNDLED);
        let with = assess_workspace(&paths, &bundled, &project, &[]);
        assert_eq!(with.items(), [".claude/settings.json"]);
        with.record(
            &TrustStore::at(&paths.state_path),
            "2026-10-05T12:00:00.000Z",
        )
        .unwrap();
        assert_eq!(
            assess_workspace(&paths, &bundled, &project, &[]).state(),
            crate::plugins::TrustState::Trusted,
            "the CLI and the daemon see the same files"
        );
    }
}
