//! Finding the plugin set for a scope (plugins 2.1 and 2.3) with no Lua:
//! the directories that are roots. The loader runs the config files, folds
//! their spec into enable layers and resolves (`script/loader.rs`).
//!
//! The roots, lowest priority first:
//!
//! 1. bundled: what the host built the engine with;
//! 2. installed: the plugin store. Nothing reads it before `rustbucket plugin add`
//!    exists;
//! 3. user: `<config>/plugins/<name>/`, and a spec entry's `dir`;
//! 4. project: `.rustbucket/plugins/<name>/` of the one project layer, the nearest
//!    `.rustbucket/` up to the git root. A trusted workspace only: the loader adds
//!    them once trust allows ([`discover_project`]);
//! 5. session: each directory the client named for this session, one plugin
//!    each.

use super::resolve::{EnableLayer, GrantApproval, ResolveInputs, ResolvedSet, resolve};
use super::source::{Candidate, scan};
use rb_schema::plugin::{Phase, PluginDiagnostic, PluginOrigin, Severity};
use rb_schema::registry::Layer;
use std::path::{Path, PathBuf};

/// Which set to resolve.
#[derive(Clone, Copy, Debug)]
pub enum Scope<'a> {
    /// The set every client gets: bundled, installed and user plugins. It
    /// does not depend on a session (plugins 2.3).
    Client,
    /// The set one session runs with: the client set plus the session's own
    /// plugins, and the project's when [`resolve_scope`] is told it is
    /// trusted.
    Session {
        cwd: &'a Path,
        /// `--plugin-dir` entries. A relative one starts at `cwd`.
        dirs: &'a [PathBuf],
        /// Whether the workspace is trusted. Only [`resolve_scope`] reads it:
        /// a load decides trust itself.
        project_trusted: bool,
    },
}

/// Where the engine finds plugins.
#[derive(Clone, Debug)]
pub struct PluginSources<'a> {
    /// The bundled plugins.
    pub bundled: &'a [Candidate],
    /// The user's config directory, which holds `plugins/`.
    pub config_dir: &'a Path,
    /// The grants the user decided (`GrantStore`), and those a headless run
    /// approved for itself.
    pub approvals: Vec<GrantApproval>,
}

/// What a load starts from, found without running Lua.
#[derive(Clone, Debug, Default)]
pub struct Discovery {
    pub candidates: Vec<Candidate>,
    pub approvals: Vec<GrantApproval>,
    /// What belongs to no plugin: a session directory that does not exist.
    pub diagnostics: Vec<PluginDiagnostic>,
    pub now: String,
}

/// What a trusted project adds: its `.rustbucket/plugins/`.
#[derive(Clone, Debug)]
pub struct ProjectDiscovery {
    pub candidates: Vec<Candidate>,
}

impl Discovery {
    /// A discovery of `candidates` alone, with no config, for tests and the
    /// hosts that build a set from plugins they were handed.
    pub fn of(candidates: Vec<Candidate>) -> Self {
        Self {
            candidates,
            now: rb_schema::time::rfc3339_now(),
            ..Self::default()
        }
    }

    /// Resolve with `layers` (every enable layer, lowest first) and
    /// `extra` candidates besides the discovered ones.
    pub fn resolve_with(&self, layers: Vec<EnableLayer>, extra: &[Candidate]) -> ResolvedSet {
        let mut candidates = self.candidates.clone();
        candidates.extend(extra.iter().cloned());
        let mut set = resolve(&ResolveInputs {
            candidates,
            layers,
            approvals: self.approvals.clone(),
            api_level: rb_lua::API_LEVEL,
            now: self.now.clone(),
        });
        set.diagnostics.extend(self.diagnostics.iter().cloned());
        set
    }

    /// This discovery with `approvals` ahead of the ones it holds, so they
    /// win over a refusal on file: what the user's spec gives.
    pub fn with_approvals_first(&self, approvals: Vec<GrantApproval>) -> Self {
        let mut out = self.clone();
        let mut all = approvals;
        all.append(&mut out.approvals);
        out.approvals = all;
        out
    }

    /// Resolve with no layer: the set as the manifests say, before any
    /// spec.
    pub fn resolve(&self) -> ResolvedSet {
        self.resolve_with(Vec::new(), &[])
    }

    /// The runtime alone, every component on: what is on the module path
    /// before any init file runs, whether or not a plugin of a component's
    /// name takes its place later.
    pub fn resolve_runtime(&self) -> ResolvedSet {
        let mut runtime = self.clone();
        runtime
            .candidates
            .retain(|candidate| candidate.origin.is_runtime());
        runtime.resolve()
    }
}

/// What a load of `scope` starts from: the bundled, user and session
/// candidates. No Lua runs.
pub fn discover(sources: &PluginSources<'_>, scope: Scope<'_>, now: &str) -> Discovery {
    let mut candidates: Vec<Candidate> = sources.bundled.to_vec();
    candidates.extend(scan(
        &PluginOrigin::User,
        0,
        &sources.config_dir.join("plugins"),
    ));
    let mut diagnostics = Vec::new();
    if let Scope::Session { cwd, dirs, .. } = scope {
        for dir in dirs {
            let dir = if dir.is_absolute() {
                dir.clone()
            } else {
                cwd.join(dir)
            };
            if dir.is_dir() {
                candidates.push(Candidate::dir(PluginOrigin::Session, 0, &dir));
            } else {
                diagnostics.push(PluginDiagnostic::new(
                    None,
                    Layer::Session,
                    Severity::Error,
                    Phase::Resolve,
                    format!("plugin directory {} does not exist", dir.display()),
                    now,
                ));
            }
        }
    }
    Discovery {
        candidates,
        approvals: sources.approvals.clone(),
        diagnostics,
        now: now.to_string(),
    }
}

/// What the trusted project of `rb_dir` (its one `.rustbucket/`) adds.
pub fn discover_project(rb_dir: &Path) -> ProjectDiscovery {
    let origin = PluginOrigin::Project {
        dir: rb_dir.display().to_string(),
    };
    ProjectDiscovery {
        candidates: scan(&origin, 0, &rb_dir.join("plugins")),
    }
}

/// Resolve the plugin set of `scope` from the manifests alone. No Lua runs,
/// so a spec in `init.lua` is not in it: a load is what knows the set a VM
/// runs. For tools that need the plugins on disk and tests.
pub fn resolve_scope(sources: &PluginSources<'_>, scope: Scope<'_>, now: &str) -> ResolvedSet {
    let discovery = discover(sources, scope, now);
    let mut extra = Vec::new();
    if let Scope::Session {
        cwd,
        project_trusted: true,
        ..
    } = scope
        && let Some(rb_dir) = rb_tools::workspace::project_config_dir(cwd)
    {
        extra = discover_project(&rb_dir).candidates;
    }
    discovery.resolve_with(Vec::<EnableLayer>::new(), &extra)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;

    const NOW: &str = "2026-10-05T12:00:00.000Z";

    fn write(dir: &Path, rel: &str, text: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn manifest(dir: &Path, name: &str) -> PathBuf {
        let plugin = dir.join(name);
        write(
            &plugin,
            "plugin.json",
            &json!({ "name": name, "default_enabled": true }).to_string(),
        );
        plugin
    }

    fn sources<'a>(config_dir: &'a Path, bundled: &'a [Candidate]) -> PluginSources<'a> {
        PluginSources {
            bundled,
            config_dir,
            approvals: Vec::new(),
        }
    }

    #[test]
    fn the_client_set_holds_bundled_and_user_plugins_only() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        manifest(&config.join("plugins"), "mine");
        let bundled_dir = manifest(&tmp.path().join("bundle"), "shipped");
        let bundled = [Candidate::dir(PluginOrigin::Bundled, 0, &bundled_dir)];
        let project = tmp.path().join("work");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        manifest(&project.join(".rustbucket/plugins"), "theirs");

        let set = resolve_scope(&sources(&config, &bundled), Scope::Client, NOW);
        let listed: Vec<(&str, &str)> = set
            .plugins
            .iter()
            .map(|p| (p.info.name.as_str(), p.info.origin.word()))
            .collect();
        assert_eq!(listed, [("mine", "user"), ("shipped", "bundled")]);
    }

    #[test]
    fn a_session_set_adds_the_named_directories_with_the_session_origin() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        let dev = manifest(&tmp.path().join("dev"), "devplug");
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        // A relative directory starts at the session's working directory.
        manifest(&work, "local");
        let set = resolve_scope(
            &sources(&config, &[]),
            Scope::Session {
                cwd: &work,
                dirs: &[
                    dev.clone(),
                    PathBuf::from("local"),
                    tmp.path().join("missing"),
                ],
                project_trusted: false,
            },
            NOW,
        );
        let listed: Vec<(&str, &str, bool)> = set
            .plugins
            .iter()
            .map(|p| (p.info.name.as_str(), p.info.origin.word(), p.info.enabled))
            .collect();
        assert_eq!(
            listed,
            [("devplug", "session", true), ("local", "session", true)]
        );
        assert_eq!(set.diagnostics.len(), 1);
        assert!(set.diagnostics[0].message.contains("does not exist"));
        assert!(set.diagnostics[0].is_error());
        assert_eq!(
            set.get("devplug").unwrap().info.root,
            dev.display().to_string()
        );
    }

    #[test]
    fn project_plugins_load_only_in_a_trusted_workspace_from_the_nearest_rb() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        let repo = tmp.path().join("repo");
        let sub = repo.join("pkg");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        write(
            &repo,
            ".rustbucket/plugins/shared/plugin.json",
            r#"{"version":"1.0.0","default_enabled":true}"#,
        );
        write(
            &sub,
            ".rustbucket/plugins/shared/plugin.json",
            r#"{"version":"2.0.0","default_enabled":true}"#,
        );
        manifest(&repo.join(".rustbucket/plugins"), "only-top");
        let run = |trusted| {
            resolve_scope(
                &sources(&config, &[]),
                Scope::Session {
                    cwd: &sub,
                    dirs: &[],
                    project_trusted: trusted,
                },
                NOW,
            )
        };
        assert!(
            run(false).plugins.is_empty(),
            "an untrusted workspace lists no project plugin"
        );
        let trusted = run(true);
        let shared = trusted.get("shared").unwrap();
        assert_eq!(
            shared.info.version, "2.0.0",
            "the nearer .rustbucket is the layer"
        );
        assert!(matches!(shared.info.origin, PluginOrigin::Project { .. }));
        assert!(
            trusted.get("only-top").is_none(),
            "an outer .rustbucket never stacks on the nearer one"
        );
    }
}
