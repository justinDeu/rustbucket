//! Workspace roots: the directories besides its working directory that a
//! session's file tools may use.
//!
//! Roots come from the `--add-dir` flag, the `add_dirs` config key, the
//! `/add-dir` command, and approvals of the path-scope request. They live in
//! the session record, so a resume keeps them. A project-wide approval also
//! leaves a standing allow in the approvals store, which every later session
//! of the project loads.

use crate::Engine;
use crate::RootsListing;
use crate::SessionHandle;
use anyhow::Result;
use anyhow::anyhow;
use rb_agent::session::SessionRecord;
use rb_ipc::ApprovalScope;
use rb_ipc::ServerEvent;
use rb_ipc::{WorkspaceRootInfo, WorkspaceRootOrigin};
use rb_schema::hook::RootsChangedCtx;
use rb_tools::permissions::AllowSource;
use rb_tools::permissions::PermissionEngine;
use rb_tools::scope::{self, PathAccess, RootAccess, RootChange, WorkspaceRoot};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc::UnboundedSender;

impl Engine {
    /// `/add-dir <path>`: add a directory to the session's workspace with
    /// read and write access. A relative path resolves against the session's
    /// working directory.
    ///
    /// Takes the session lock, so it waits for a turn in flight. The daemon
    /// runs it in the session's lane for that reason.
    pub async fn add_workspace_root(
        &self,
        session_id: &str,
        raw: &str,
    ) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        let session = self
            .get_session(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        let engine = self.get_runtime(session_id).await.map(|r| r.engine.clone());

        let mut sess = session.lock().await;
        let cwd = session_cwd_path(&sess);
        let dir = resolve_dir(raw, &cwd)?;
        let change = scope::merge_root(
            &mut sess.workspace_roots,
            &canonical_or(&cwd),
            &dir,
            RootAccess::ReadWrite,
        );
        let notice = match change {
            RootChange::Added => format!("added {} to the workspace", dir.display()),
            RootChange::Widened => {
                format!("{} is now readable and writable", dir.display())
            }
            RootChange::Covered => format!("{} is already in the workspace", dir.display()),
        };
        if change != RootChange::Covered {
            self.publish_session_dirs(session_id, &sess).await;
            sess.touch();
            self.log.save(&sess).await?;
            tracing::info!(session_id, dir = %dir.display(), "workspace root added");
        }
        let roots = roots_info(
            sess.working_dir.as_deref(),
            &sess.workspace_roots,
            engine.as_deref(),
        );
        let changed = (change != RootChange::Covered).then(|| {
            roots_changed_ctx(session_id, &sess, vec![dir.to_string_lossy().into_owned()])
        });
        drop(sess);
        if let Some(ctx) = changed {
            self.announce_roots_changed(&ctx).await;
        }
        Ok(vec![ServerEvent::WorkspaceRoots {
            session_id: session_id.to_string(),
            roots,
            notice: Some(notice),
        }])
    }

    /// Tell the session's hooks its directories changed.
    async fn announce_roots_changed(&self, ctx: &RootsChangedCtx) {
        if let Some(runtime) = self.get_runtime(&ctx.session_id).await {
            runtime.hooks.roots_changed(ctx).await;
        }
    }

    /// `/add-dir` with no argument: the session's workspace directories.
    pub async fn list_workspace_roots(&self, session_id: &str) -> Result<RootsListing> {
        let session = self
            .get_session(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        let engine = self.get_runtime(session_id).await.map(|r| r.engine.clone());
        let sess = session.lock().await;
        let roots = roots_info(
            sess.working_dir.as_deref(),
            &sess.workspace_roots,
            engine.as_deref(),
        );
        let notice = format_roots(&roots);
        Ok(RootsListing { roots, notice })
    }

    /// The state refresh a client gets after `SessionOpened`.
    pub(super) fn workspace_roots_event(
        session_id: &str,
        working_dir: Option<&str>,
        roots: &[WorkspaceRoot],
        engine: &PermissionEngine,
    ) -> ServerEvent {
        ServerEvent::WorkspaceRoots {
            session_id: session_id.to_string(),
            roots: roots_info(working_dir, roots, Some(engine)),
            notice: None,
        }
    }

    /// Directories to add when a session opens: the host's `add_dirs`
    /// setting, then the ones the client asked for. `rb.opt.dirs.add` of
    /// the session's files replaces the setting.
    pub(super) async fn startup_dirs(&self, requested: &[String]) -> Vec<String> {
        let mut dirs = self.settings.read(|s| s.add_dirs.clone()).await;
        dirs.extend(requested.iter().cloned());
        dirs
    }

    /// Open the directories a user answered "for the session" or "for the
    /// project" to: add them as roots of the session, with the access the
    /// call needed, and for the project also persist a standing allow.
    pub(super) async fn grant_directories(
        &self,
        session_id: &str,
        session: &SessionHandle,
        engine: &PermissionEngine,
        grants: &[(scope::ScopeNeed, ApprovalScope)],
        sink: &UnboundedSender<ServerEvent>,
    ) {
        if grants.is_empty() {
            return;
        }
        let mut announce = None;
        let project;
        {
            let mut sess = session.lock().await;
            project = sess
                .working_dir
                .as_deref()
                .and_then(|dir| Self::key_of_dir(Path::new(dir)));
            let cwd = canonical_or(&session_cwd_path(&sess));
            let mut added = Vec::new();
            for (need, _) in grants {
                // The answer lets the session read this exact path though the
                // deny list covers it. The root below may be covered already.
                if need.access == PathAccess::Read {
                    engine.grant_denied_read(&need.path, &cwd);
                }
                let access = match need.access {
                    PathAccess::Read => RootAccess::Read,
                    PathAccess::Write => RootAccess::ReadWrite,
                };
                if scope::merge_root(&mut sess.workspace_roots, &cwd, &need.dir, access)
                    != RootChange::Covered
                {
                    added.push(need.dir.to_string_lossy().into_owned());
                }
            }
            if !added.is_empty() {
                self.publish_session_dirs(session_id, &sess).await;
                announce = Some(roots_changed_ctx(session_id, &sess, added));
                sess.touch();
                if let Err(e) = self.log.save(&sess).await {
                    tracing::warn!(error = %e, "failed to save workspace roots");
                }
                // Tell the clients, so the session panel lists the new root
                // without waiting for a /add-dir or a reopen.
                let _ = sink.send(Self::workspace_roots_event(
                    session_id,
                    sess.working_dir.as_deref(),
                    &sess.workspace_roots,
                    engine,
                ));
            }
        }
        if let Some(ctx) = announce {
            self.announce_roots_changed(&ctx).await;
        }
        // The session lock is released: persisting names the project by the
        // session's working directory, read above.
        for (need, scope) in grants {
            if *scope != ApprovalScope::Project {
                continue;
            }
            let rule = PermissionEngine::synthesize_scope_allow(need, AllowSource::Project);
            engine.add_standing(AllowSource::Project, rule.clone());
            let Some(key) = &project else {
                continue;
            };
            if let Err(e) = self.persist_allow_rule_in(key, &rule).await {
                tracing::warn!(error = %e, "failed to persist directory allow");
            }
        }
    }
}

/// Add each of `dirs` to the session's roots with read and write access.
/// Returns a line for every directory that could not be added.
pub(super) fn add_startup_roots(session: &mut SessionRecord, dirs: &[String]) -> Vec<String> {
    let cwd = session_cwd_path(session);
    let canonical_cwd = canonical_or(&cwd);
    let mut problems = Vec::new();
    for raw in dirs {
        match resolve_dir(raw, &cwd) {
            Ok(dir) => {
                scope::merge_root(
                    &mut session.workspace_roots,
                    &canonical_cwd,
                    &dir,
                    RootAccess::ReadWrite,
                );
            }
            Err(e) => problems.push(format!("not added to the workspace: {e}")),
        }
    }
    problems
}

/// The `roots.changed` context for a session whose roots just gained `added`.
fn roots_changed_ctx(
    session_id: &str,
    session: &SessionRecord,
    added: Vec<String>,
) -> RootsChangedCtx {
    RootsChangedCtx {
        session_id: session_id.to_string(),
        cwd: session
            .working_dir
            .clone()
            .unwrap_or_else(|| ".".to_string()),
        roots: session
            .workspace_roots
            .iter()
            .map(|root| root.path.clone())
            .collect(),
        added,
        removed: Vec::new(),
    }
}

/// What a plugin's `$cwd` covers for a session: the working directory, then
/// each directory added to the workspace.
pub(crate) fn session_dirs(
    cwd: Option<&str>,
    roots: &[WorkspaceRoot],
) -> Vec<crate::script::SessionDir> {
    std::iter::once(crate::script::SessionDir {
        path: PathBuf::from(cwd.unwrap_or(".")),
        writable: true,
    })
    .chain(roots.iter().map(|root| crate::script::SessionDir {
        path: PathBuf::from(&root.path),
        writable: root.access == RootAccess::ReadWrite,
    }))
    .collect()
}

impl Engine {
    /// Tell the session's Lua VM where its workspace is now.
    async fn publish_session_dirs(&self, session_id: &str, session: &SessionRecord) {
        if let Some(runtime) = self.get_runtime(session_id).await {
            runtime.host.set_session_dirs(
                session_id,
                session_dirs(session.working_dir.as_deref(), &session.workspace_roots),
            );
        }
    }
}

fn session_cwd_path(session: &SessionRecord) -> PathBuf {
    PathBuf::from(session.working_dir.as_deref().unwrap_or("."))
}

fn canonical_or(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The canonical directory `raw` names, or why it cannot join the workspace.
fn resolve_dir(raw: &str, cwd: &Path) -> Result<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(anyhow!("a directory path is required"));
    }
    let abs = scope::absolute(raw, &canonical_or(cwd));
    let dir = std::fs::canonicalize(&abs).map_err(|e| anyhow!("cannot use {raw}: {e}"))?;
    if !dir.is_dir() {
        return Err(anyhow!("{} is not a directory", dir.display()));
    }
    if dir.to_str().is_none() {
        return Err(anyhow!("{} is not valid UTF-8", dir.display()));
    }
    Ok(dir)
}

/// The directories of a session for display: the working directory, the
/// session's roots, then the directories a persisted approval opened for the
/// whole project.
fn roots_info(
    working_dir: Option<&str>,
    session_roots: &[WorkspaceRoot],
    engine: Option<&PermissionEngine>,
) -> Vec<WorkspaceRootInfo> {
    let mut roots = vec![WorkspaceRootInfo {
        path: working_dir.unwrap_or(".").to_string(),
        writable: true,
        origin: WorkspaceRootOrigin::Cwd,
    }];
    for root in session_roots {
        roots.push(WorkspaceRootInfo {
            path: root.path.clone(),
            writable: root.access == RootAccess::ReadWrite,
            origin: WorkspaceRootOrigin::Added,
        });
    }
    let Some(engine) = engine else {
        return roots;
    };
    for (source, rule) in engine.list_standing_allows() {
        // A write tool's allow names a directory too, but opens nothing.
        let (AllowSource::Project, Some(path), true) = (
            source,
            &rule.matcher.path,
            rule.matcher.is_directory_allow(),
        ) else {
            continue;
        };
        let dir = path.inside.to_string_lossy().to_string();
        if let Some(existing) = roots.iter_mut().find(|r| r.path == dir) {
            existing.writable |= path.write;
            continue;
        }
        roots.push(WorkspaceRootInfo {
            path: dir,
            writable: path.write,
            origin: WorkspaceRootOrigin::Project,
        });
    }
    roots
}

/// The `/add-dir` listing, one directory per line.
fn format_roots(roots: &[WorkspaceRootInfo]) -> String {
    let mut text = String::from("workspace directories:");
    for root in roots {
        let origin = match root.origin {
            WorkspaceRootOrigin::Cwd => "working directory",
            WorkspaceRootOrigin::Added => "added",
            WorkspaceRootOrigin::Project => "project",
        };
        let access = if root.writable { "read, write" } else { "read" };
        text.push_str(&format!("\n  {}  ({origin}, {access})", root.path));
    }
    text
}
