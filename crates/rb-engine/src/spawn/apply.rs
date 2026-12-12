//! Applying an isolated child's changes to the parent's workspace, or
//! discarding them: the `spawn_apply` tool and the engine work under it.
//!
//! The merge and the write-back live in the snapshot store
//! (`rb_tools::snapshots::worktree_apply`); this file resolves the child,
//! decides which paths this call may write and keeps the copy's marker
//! honest about what was already taken.

use crate::*;
use rb_agent::agents::SpawnContext;
use rb_ipc::SkippedPath;
use rb_tools::{
    Concurrency, ToolCategory, ToolContext, ToolDescriptor, ToolOutput, ToolPermissionSpec,
};
use std::sync::Arc;

pub(crate) const SPAWN_APPLY_TOOL_NAME: &str = "spawn_apply";

/// The reason a conflicted path carries: the one line the parent needs to
/// decide what to do with it.
const CONFLICT_REASON: &str = "changed in the workspace since the child started";
/// The reason a path the workspace changed under mid-apply carries: the
/// merged answer never saw the edit that is there now.
const CONFLICT_DURING_APPLY: &str = "changed in the workspace during the apply";
/// The reason a path the protected-path check refused carries.
const REFUSED_REASON: &str =
    "protected path: read it in the child's workspace and apply it yourself with edit_file";
/// The reason a path an earlier apply wrote that the copy has since taken
/// back to the base carries.
const REVERTED_AFTER_APPLY: &str = "the child changed it back after the apply: the workspace \
    still holds the applied edit. Read the copy and take the change back yourself, or discard \
    the child";

/// What applying an isolated child's changes did: the payload of the tool
/// result and of the `ChildChangesApplied` reply.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppliedChanges {
    pub spawn_id: String,
    /// The paths written into the workspace or removed from it.
    pub applied: Vec<String>,
    /// The asked paths an earlier apply already wrote and the copy has not
    /// moved since: nothing was done to them again.
    pub already_applied: Vec<String>,
    /// The paths the three-way merge did not settle — nothing was applied —
    /// or that the workspace changed under while the apply ran, which were
    /// written by no one and the rest still was.
    pub conflicts: Vec<SkippedPath>,
    /// The paths this call would have written but did not: protected
    /// configuration, paths the restore's rules left alone, or a path an
    /// earlier apply wrote that the child has since taken back to the
    /// base.
    pub refused: Vec<SkippedPath>,
    /// Whether the child's copy was taken away: every changed path is
    /// applied, or the child was discarded.
    pub workspace_removed: bool,
}

impl AppliedChanges {
    fn payload(&self) -> serde_json::Value {
        serde_json::json!({
            "spawn_id": self.spawn_id,
            "applied": self.applied,
            "already_applied": self.already_applied,
            "conflicts": self.conflicts,
            "refused": self.refused,
            "workspace_removed": self.workspace_removed,
        })
    }
}

/// Whether the marker's entry for `path` still names what the copy holds
/// and the workspace still holds exactly what the write that applied it
/// left: the path was applied, the copy has not moved it since, and
/// nothing — a rewind, a parent edit, both — has changed it in the
/// workspace. See [`write_stands`].
fn still_taken(
    marker: &crate::spawn::worktrees::WorktreeMarker,
    copy_blobs: &std::collections::HashMap<String, String>,
    ws_blobs: &std::collections::HashMap<String, String>,
    path: &str,
) -> bool {
    marker.applied.iter().any(|taken| {
        taken.path == path
            && taken.blob.as_deref() == copy_blobs.get(path).map(String::as_str)
            && write_stands(taken, ws_blobs.get(path).map(String::as_str))
    })
}

/// Whether the workspace still holds what an applied write left at a
/// path. `holds` is what it holds there now, nothing when the path is
/// gone. Only the exact written content stands: anything else — what the
/// apply replaced, the merge base a rewind put back, a parent edit on top
/// of the applied text, a parent edit after a rewind — cannot tell from
/// the record alone whether the child's edit is still in the workspace, so
/// the path goes to the merge again, which can. An edit on top of the
/// applied text merges as a clean no-op and is answered applied, one that
/// overlaps the child's hunk conflicts and keeps the copy, and after a
/// rewind the child's edit is applied again. A record from before the
/// blobs were kept says nothing about the workspace: the path is taken
/// again rather than trusted.
fn write_stands(taken: &crate::spawn::worktrees::AppliedPath, holds: Option<&str>) -> bool {
    match (taken.written.as_deref(), taken.from.as_deref()) {
        (None, None) => false,
        (written, _) => holds == written,
    }
}

/// What a path of the workspace can be once the child's changes are in:
/// a symlink with its target, a directory, any other file, or nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Node {
    Link(std::path::PathBuf),
    Dir,
    Other,
    Missing,
}

/// How many links one resolution follows before it gives up, as the
/// kernel's own limit (`MAXSYMLINKS`).
const MAX_HOPS: usize = 40;
/// How many ways one resolution may branch before it gives up and calls
/// the link's landing unknowable.
const MAX_LANDINGS: usize = 64;
/// How many entries the walk for links the workspace already holds may
/// look at before it gives up and the change that would move them is
/// refused: a tree the walk did not see whole is a tree it cannot judge.
const MAX_LINK_SCAN: usize = 50_000;

/// The workspace a symlink of the child's would stand in, as the kernel
/// will walk it: what is on disk now, and at every path the child changed,
/// what the copy holds there. A changed path can be either — this apply
/// or a later one may write it, a conflict or a refusal may leave it — so
/// a resolution that reaches one follows both, and every way a link can
/// land is judged, whatever order the child's links are written in.
struct LinkWorld {
    /// The workspace, canonical: every landing is a physical path.
    workspace: std::path::PathBuf,
    overlay: std::collections::HashMap<std::path::PathBuf, Node>,
}

impl LinkWorld {
    /// This world with the child's change at `path` left out: the disk's
    /// state there and nothing else. What a resolution did before the
    /// change, beside what it does with it.
    fn without(&self, path: &std::path::Path) -> Self {
        let mut overlay = self.overlay.clone();
        overlay.remove(path);
        Self {
            workspace: self.workspace.clone(),
            overlay,
        }
    }

    /// The world of the child whose copy is `copy` and whose changed paths
    /// are `changed`, over `workspace`.
    fn new(workspace: &std::path::Path, copy: &std::path::Path, changed: &[String]) -> Self {
        let workspace = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.into());
        let mut overlay = std::collections::HashMap::new();
        for path in changed {
            let node = disk_node(&copy.join(path)).unwrap_or(Node::Missing);
            if node != Node::Missing {
                let mut parent = std::path::Path::new(path).parent();
                while let Some(dir) = parent.filter(|dir| !dir.as_os_str().is_empty()) {
                    overlay.entry(workspace.join(dir)).or_insert(Node::Dir);
                    parent = dir.parent();
                }
            }
            overlay.insert(workspace.join(path), node);
        }
        Self { workspace, overlay }
    }

    /// Every state `path` can be in: the disk's, and the copy's when the
    /// child changed it to something else.
    fn states(&self, path: &std::path::Path) -> Result<Vec<Node>, String> {
        let disk = disk_node(path)?;
        Ok(match self.overlay.get(path) {
            Some(node) if *node != disk => vec![node.clone(), disk],
            _ => vec![disk],
        })
    }
}

/// What `path` is on disk, without following a link at its end. An error
/// other than "not there" is a state that cannot be told.
fn disk_node(path: &std::path::Path) -> Result<Node, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_symlink() => std::fs::read_link(path)
            .map(Node::Link)
            .map_err(|e| format!("{}: {e}", path.display())),
        Ok(meta) if meta.is_dir() => Ok(Node::Dir),
        Ok(_) => Ok(Node::Other),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ENOTDIR) =>
        {
            Ok(Node::Missing)
        }
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// One resolution in progress: the physical directory reached, the
/// components still to walk, the links followed, and whether a component
/// that is no directory was passed — past one, the rest is only names.
#[derive(Clone)]
struct Walk {
    at: std::path::PathBuf,
    rest: std::collections::VecDeque<std::ffi::OsString>,
    hops: usize,
    beyond: bool,
}

/// The components of a link target, to walk: `.` dropped, `..` kept, an
/// absolute target's root left to the caller.
fn walk_components(target: &std::path::Path) -> Vec<std::ffi::OsString> {
    target
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(name) => Some(name.to_os_string()),
            std::path::Component::ParentDir => Some("..".into()),
            _ => None,
        })
        .collect()
}

/// Every place a link standing in directory `dir` with `target` lands, as
/// the kernel resolves it: component by component, each link followed
/// where it stands, `..` taken physically from the directory reached — not
/// lexically from the text, which a link earlier in the path makes a lie.
/// An error is a landing that cannot be told: a `..` past a component that
/// is no directory, more than [`MAX_HOPS`] links, more than
/// [`MAX_LANDINGS`] ways, a path whose state cannot be read.
fn link_landings(
    world: &LinkWorld,
    dir: &std::path::Path,
    target: &std::path::Path,
) -> Result<Vec<std::path::PathBuf>, String> {
    let start = if target.is_absolute() {
        std::path::PathBuf::from("/")
    } else {
        dir.to_path_buf()
    };
    let mut landings: Vec<std::path::PathBuf> = Vec::new();
    let mut walks = vec![Walk {
        at: start,
        rest: walk_components(target).into(),
        hops: 0,
        beyond: false,
    }];
    while let Some(mut walk) = walks.pop() {
        loop {
            let Some(name) = walk.rest.pop_front() else {
                landings.push(walk.at);
                break;
            };
            if name == ".." {
                if walk.beyond {
                    return Err(format!(
                        "`..` after {}, which is no directory",
                        walk.at.display()
                    ));
                }
                walk.at.pop();
                continue;
            }
            let next = walk.at.join(&name);
            if walk.beyond {
                walk.at = next;
                continue;
            }
            let mut states = world.states(&next)?.into_iter();
            let first = states.next().unwrap_or(Node::Missing);
            for other in states {
                walks.push(step(walk.clone(), &next, other)?);
            }
            walk = step(walk, &next, first)?;
        }
        if landings.len() + walks.len() > MAX_LANDINGS {
            return Err(format!("more than {MAX_LANDINGS} ways to resolve it"));
        }
    }
    Ok(landings)
}

/// `walk` one component on, to `next`, which is `node`.
fn step(mut walk: Walk, next: &std::path::Path, node: Node) -> Result<Walk, String> {
    match node {
        Node::Link(target) => {
            walk.hops += 1;
            if walk.hops > MAX_HOPS {
                return Err(format!("more than {MAX_HOPS} links in a row"));
            }
            if target.is_absolute() {
                walk.at = std::path::PathBuf::from("/");
            }
            for name in walk_components(&target).into_iter().rev() {
                walk.rest.push_front(name);
            }
        }
        Node::Dir => walk.at = next.to_path_buf(),
        Node::Other | Node::Missing => {
            walk.at = next.to_path_buf();
            walk.beyond = true;
        }
    }
    Ok(walk)
}

/// Why applying `link` — a symlink at `rel` in the child's copy — is
/// refused, or `None` when it is not. The link would stand at `rel` in the
/// workspace, and a write through it lands at its target, so every place
/// the target can resolve to ([`link_landings`]) is judged the way the
/// path itself is: protected configuration or one of the harness's own
/// directories (`protected`), anywhere outside the workspace's writable
/// roots, or a directory that holds the link — a loop, through which a
/// `..` of a link already in the workspace would climb out of where it
/// pointed. A landing that cannot be told is refused too.
fn symlink_refused(
    link: &std::path::Path,
    rel: &str,
    world: &LinkWorld,
    write_roots: &[std::path::PathBuf],
    protected: &dyn Fn(&std::path::Path) -> bool,
) -> Option<String> {
    if !std::fs::symlink_metadata(link)
        .map(|meta| meta.is_symlink())
        .unwrap_or(false)
    {
        return None;
    }
    let target = std::fs::read_link(link).ok()?;
    let stands = world.workspace.join(rel);
    let dir = stands.parent()?;
    let landings = match link_landings(world, dir, &target) {
        Ok(landings) => landings,
        Err(why) => {
            return Some(format!(
                "symlink to {}: where it lands cannot be told for sure ({why}). Read the link in \
                 the child's workspace and make it yourself.",
                target.display()
            ));
        }
    };
    landings
        .iter()
        .find_map(|landed| landing_refused(landed, &stands, world, write_roots, protected))
}

/// Why a link standing at `stands` may not land at `landed`, or `None`:
/// a protected or harness path, outside the writable roots, or a
/// directory that holds the link (a loop).
fn landing_refused(
    landed: &std::path::Path,
    stands: &std::path::Path,
    world: &LinkWorld,
    write_roots: &[std::path::PathBuf],
    protected: &dyn Fn(&std::path::Path) -> bool,
) -> Option<String> {
    let shown = landed.to_string_lossy();
    if protected(landed) {
        return Some(format!(
            "symlink to {shown}: its target is a protected path. Read the link in the child's \
             workspace and make it yourself with edit_file."
        ));
    }
    if !rb_tools::scope::inside(landed, &world.workspace, write_roots) {
        return Some(format!(
            "symlink to {shown}: its target is outside the workspace's writable roots."
        ));
    }
    if stands.starts_with(landed) {
        return Some(format!(
            "symlink to {shown}: a directory that holds the link, so the tree loops through \
             it. Read the link in the child's workspace and make it yourself."
        ));
    }
    None
}

/// The symlinks the workspace holds, for [`existing_link_moved`]: walked
/// once per apply, the first time a change needs them.
type ExistingLinks = Result<Vec<(std::path::PathBuf, std::path::PathBuf)>, String>;

/// Why the child's change at `rel` — a symlink where the workspace holds
/// anything else: nothing, a file, a directory, or another link — is
/// refused for the links the workspace already holds, or `None`. Every
/// existing link (`existing`, from [`rb_tools::snapshots::symlinks_under`])
/// is resolved twice, chains and all ([`link_landings`]): in the world with
/// this change and in the same world without it. A landing only the change
/// brings is judged as a new link's would be ([`landing_refused`]): a write
/// through the link lands there, and the apply must not move a link the
/// user made to somewhere the writable roots do not cover. A link that
/// could not be resolved before but can with the change has every landing
/// judged; one that cannot be resolved either way is no more reachable
/// than it was. A walk that failed or passed its bound refuses the change.
fn existing_link_moved(
    rel: &str,
    world: &LinkWorld,
    existing: &ExistingLinks,
    write_roots: &[std::path::PathBuf],
    protected: &dyn Fn(&std::path::Path) -> bool,
) -> Option<String> {
    let stands = world.workspace.join(rel);
    let Some(Node::Link(new)) = world.overlay.get(&stands) else {
        return None;
    };
    let cannot = |what: &str| {
        Some(format!(
            "making \"{rel}\" a symlink cannot be judged: {what}. Read the link in the child's \
             workspace and make it yourself."
        ))
    };
    match disk_node(&stands) {
        Ok(Node::Link(old)) if old == *new => return None,
        Ok(_) => {}
        Err(why) => return cannot(&why),
    }
    let existing = match existing {
        Ok(existing) => existing,
        Err(why) => return cannot(why),
    };
    let before = world.without(&stands);
    for (link_rel, target) in existing {
        let at = world.workspace.join(link_rel);
        // The link the change replaces is the change itself.
        if at == stands {
            continue;
        }
        let Some(dir) = at.parent() else {
            continue;
        };
        let moved: Vec<std::path::PathBuf> = match (
            link_landings(world, dir, target),
            link_landings(&before, dir, target),
        ) {
            (Ok(after), Ok(before)) => after
                .into_iter()
                .filter(|landed| !before.contains(landed))
                .collect(),
            (Ok(after), Err(_)) => after,
            (Err(why), Ok(_)) => {
                return Some(format!(
                    "making \"{rel}\" a symlink would move \"{}\", a link already in the \
                     workspace, to where it cannot be told for sure ({why}). Read the link in \
                     the child's workspace and make it yourself.",
                    link_rel.display()
                ));
            }
            (Err(_), Err(_)) => continue,
        };
        if let Some(reason) = moved
            .iter()
            .find_map(|landed| landing_refused(landed, &at, world, write_roots, protected))
        {
            return Some(format!(
                "making \"{rel}\" a symlink would move \"{}\", a link already in the \
                 workspace: {reason}",
                link_rel.display()
            ));
        }
    }
    None
}

/// The child's gate, claimed for a whole apply or discard of it. A child
/// still running is refused at once — the apply would take half-finished
/// files, a discard the copy from under the run — and so is one a resume
/// has claimed, whose run holds the gate from before it starts to after
/// it is forgotten. A run that just ended holds the gate only for the
/// moment its session takes to be forgotten, and that is waited out, not
/// refused.
async fn claim_child_for_apply(
    spawns: &std::sync::Arc<crate::spawn::SpawnService>,
    child_id: &str,
    name: &str,
) -> anyhow::Result<rb_script::spawn::SpawnClaim> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Some(claim) = spawns.try_claim_child_run(child_id) {
            return Ok(claim);
        }
        if spawns
            .view(child_id)
            .is_some_and(|run| run.outcome.is_none())
        {
            anyhow::bail!(
                "spawn \"{name}\" is still running: wait for it to finish, or cancel it with \
                 spawn_cancel, then apply or discard again"
            );
        }
        if std::time::Instant::now() > deadline {
            anyhow::bail!(
                "spawn \"{name}\" is being resumed, or its last run has not finished being \
                 cleaned up: wait for that to end, then apply or discard again"
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

pub(crate) fn spawn_apply_descriptor() -> ToolDescriptor {
    ToolDescriptor {
        name: SPAWN_APPLY_TOOL_NAME.to_string(),
        description: "Apply a worktree-isolated child's changes to the workspace, or discard \
             them. `paths` applies only those (default: all). `discard` drops the copy unapplied. \
             The reply lists `applied`, `already_applied`, `refused` (protected) and `conflicts` \
             (changed in the workspace since the child started: nothing applies; retry without \
             them or edit by hand from the copy), and `workspace_removed`. A partial apply keeps \
             the copy."
            .to_string(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "spawn_id": { "type": "string" },
                "paths": { "type": "array", "items": { "type": "string" } },
                "discard": { "type": "boolean" }
            },
            "required": ["spawn_id"]
        }),
        category: ToolCategory::Write,
        permission: ToolPermissionSpec {
            category: ToolCategory::Write,
            params: vec![],
        },
        concurrency: Concurrency::Exclusive,
    }
}

/// Applies or discards an isolated child's changes. A write: plan mode
/// refuses it like any other, and the apply itself refuses each path a
/// file tool's write would have asked about.
pub(crate) struct SpawnApplyTool {
    pub(crate) engine: Arc<Engine>,
    pub(crate) descriptor: ToolDescriptor,
}

#[async_trait::async_trait]
impl Tool for SpawnApplyTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn run(&self, input: serde_json::Value, ctx: &ToolContext) -> ToolOutput {
        let Some(name) = input.get("spawn_id").and_then(|v| v.as_str()) else {
            return ToolOutput::error("spawn_apply requires {\"spawn_id\": \"...\"}");
        };
        if input
            .get("discard")
            .map(|v| !v.is_boolean())
            .unwrap_or(false)
        {
            return ToolOutput::error("spawn_apply: discard must be a boolean");
        }
        let paths = match input.get("paths") {
            None => None,
            Some(serde_json::Value::Array(paths)) => {
                let mut names = Vec::with_capacity(paths.len());
                for path in paths {
                    let Some(path) = path.as_str() else {
                        return ToolOutput::error("spawn_apply: paths must be strings");
                    };
                    names.push(path.to_string());
                }
                Some(names)
            }
            Some(_) => return ToolOutput::error("spawn_apply: paths must be an array of strings"),
        };
        let discard = input
            .get("discard")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        // The fork's tool list is its parent's, so the call fails here
        // instead of removing a tool from every request's definitions: the
        // parent's children are not the fork's to apply.
        if ctx
            .state
            .get::<SpawnContext>()
            .is_some_and(|parent| parent.fork)
        {
            return ToolOutput::error(
                "spawn_apply is not available in a fork: the children belong to the session it \
                 was forked from",
            );
        }
        match self
            .engine
            .clone()
            .apply_child_changes_with_roots(
                &ctx.session_id,
                name,
                paths,
                discard,
                "",
                Some(ctx.roots.write_roots().to_vec()),
            )
            .await
        {
            Ok(changes) => ToolOutput::ok(changes.payload().to_string()),
            Err(e) => ToolOutput::error(format!("spawn_apply failed: {e:#}")),
        }
    }
}

/// Who asks for an apply, which says where its writable roots come from
/// and whether running work refuses it.
enum ApplyCaller {
    /// A tool call of the session's own turn, with its call's roots: the
    /// turn holds the record, so the roots cannot be read from it.
    Turn(Vec<std::path::PathBuf>),
    /// The engine's own entry point: the roots are read from the record.
    Engine,
    /// A client's direct request: the roots are read from the record, and
    /// work running in the workspace refuses the apply, checked again
    /// under the root lock.
    Client,
}

/// The refusal of a client's apply while the session works in its tree.
const WORK_RUNNING: &str = "this session has work running in its workspace — a turn, a job, a \
    background child or a team member. Wait for it to end, or stop it, then apply again.";

/// How long an apply that is not a turn's own waits for the session's
/// record before it refuses. A turn holds the record for its whole length,
/// so a record that stays held is a turn running; the wait holds no other
/// lock, so it can only be slow, never stuck.
const RECORD_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

impl Engine {
    /// The writable roots of `session_id` over `workspace`, read from its
    /// record before the apply takes any other lock, and let go of at once.
    /// A record held past [`RECORD_WAIT`] is a turn running: the apply is
    /// refused rather than queued behind it. A session with no record
    /// writes the workspace alone.
    async fn write_roots_of(
        &self,
        session_id: &str,
        workspace: &std::path::Path,
    ) -> anyhow::Result<Vec<std::path::PathBuf>> {
        let Some(handle) = self.sessions.record(session_id).await else {
            return Ok(Vec::new());
        };
        let Ok(session) = tokio::time::timeout(RECORD_WAIT, handle.lock()).await else {
            anyhow::bail!("{WORK_RUNNING}");
        };
        Ok(
            rb_tools::scope::ScopeRoots::new(workspace, &session.workspace_roots, None)
                .write_roots()
                .to_vec(),
        )
    }

    /// Apply some or all of an isolated child's changed paths to the
    /// parent's workspace, or discard the child's copy whole. `name` is a
    /// spawn id or alias among `parent_session_id`'s own children — a
    /// live run, a roster row, or the saved sessions a restart left as
    /// the only record; `paths` of `None` means every changed path. A
    /// shared-workspace child, and an isolated one whose copy is gone,
    /// are errors; a conflicted merge applies nothing and names the paths.
    ///
    /// A client's request carries an `action_id`: a retry of the same
    /// request gets the reply the first one produced instead of a second
    /// apply. The tool passes none — its calls are each their own.
    pub async fn apply_child_changes(
        self: &Arc<Self>,
        parent_session_id: &str,
        name: &str,
        paths: Option<Vec<String>>,
        discard: bool,
        action_id: &str,
    ) -> anyhow::Result<AppliedChanges> {
        self.apply_child_changes_as(
            parent_session_id,
            name,
            paths,
            discard,
            action_id,
            ApplyCaller::Engine,
        )
        .await
    }

    /// [`Engine::apply_child_changes`] for a client's direct request. A
    /// tool call of the session's own turn passes the gate, which judges
    /// the call by the session's mode; a request from a client passes no
    /// tool call, so the same checks are made here: plan mode refuses an
    /// apply like any other write, and work of the session's that would
    /// race the apply in its workspace — a running turn, a job, a
    /// background child, a team member mid-task — refuses it until it
    /// ends.
    pub async fn apply_child_changes_client(
        self: &Arc<Self>,
        parent_session_id: &str,
        name: &str,
        paths: Option<Vec<String>>,
        discard: bool,
        action_id: &str,
    ) -> anyhow::Result<AppliedChanges> {
        if let Some((mode, _)) = self.permission_mode_snapshot(parent_session_id).await {
            anyhow::ensure!(
                mode != "plan",
                "plan mode refuses applying a child's changes: it writes the workspace. Change \
                 the session's mode, or let the model apply it in a turn."
            );
        }
        anyhow::ensure!(
            !self.workspace_work_running(parent_session_id).await,
            "{WORK_RUNNING}"
        );
        self.apply_child_changes_as(
            parent_session_id,
            name,
            paths,
            discard,
            action_id,
            ApplyCaller::Client,
        )
        .await
    }

    /// [`Engine::apply_child_changes`] with the writable roots the caller
    /// already holds. A tool call of the session's own turn passes its
    /// call's roots — the turn holds the session's record for its whole
    /// length, so reading them here would wait for the turn to end, which
    /// for a tool of that turn never comes. `None` reads the record, as
    /// [`Engine::apply_child_changes`] does.
    pub async fn apply_child_changes_with_roots(
        self: &Arc<Self>,
        parent_session_id: &str,
        name: &str,
        paths: Option<Vec<String>>,
        discard: bool,
        action_id: &str,
        write_roots: Option<Vec<std::path::PathBuf>>,
    ) -> anyhow::Result<AppliedChanges> {
        let caller = match write_roots {
            Some(roots) => ApplyCaller::Turn(roots),
            None => ApplyCaller::Engine,
        };
        self.apply_child_changes_as(parent_session_id, name, paths, discard, action_id, caller)
            .await
    }

    /// The apply with its action id handled: a retry of a finished request
    /// gets the first reply.
    async fn apply_child_changes_as(
        self: &Arc<Self>,
        parent_session_id: &str,
        name: &str,
        paths: Option<Vec<String>>,
        discard: bool,
        action_id: &str,
        caller: ApplyCaller,
    ) -> anyhow::Result<AppliedChanges> {
        anyhow::ensure!(action_id.len() <= 128, "invalid action id");
        if !action_id.is_empty() {
            match self.spawns.claim_apply_action(parent_session_id, action_id) {
                crate::spawn::service::AppliedAction::First => {}
                crate::spawn::service::AppliedAction::Running => {
                    anyhow::bail!("an apply with this action id is still running")
                }
                crate::spawn::service::AppliedAction::Done(changes) => return Ok(changes),
            }
        }
        let outcome = self
            .apply_child_changes_serialized(parent_session_id, name, paths, discard, caller)
            .await;
        match outcome {
            Ok(changes) => {
                if discard || !changes.applied.is_empty() {
                    self.note_changes_applied(parent_session_id, &changes.spawn_id, discard)
                        .await;
                }
                if !action_id.is_empty() {
                    self.spawns
                        .finish_apply_action(parent_session_id, action_id, &changes);
                }
                Ok(changes)
            }
            Err(error) => {
                if !action_id.is_empty() {
                    self.spawns
                        .forget_apply_action(parent_session_id, action_id);
                }
                Err(error)
            }
        }
    }

    /// The apply itself, serialized per root session under the worktree
    /// lock the spawn itself takes: two applies of one tree cannot read a
    /// marker the other is between reading and saving.
    ///
    /// The locks go in the order [`crate::spawn::worktrees::WorktreeLocks`]
    /// sets down, and no other: the session's record first and alone (a
    /// turn's tool call already holds it; any other caller reads the
    /// writable roots out of it and lets go before anything else), then
    /// the child's gate, then the root lock, then — inside the snapshot
    /// store — the shadow's serial lock. Nothing under the root lock waits
    /// for the record, so a turn that holds the record and wants the root
    /// lock for an isolated spawn always gets it.
    async fn apply_child_changes_serialized(
        self: &Arc<Self>,
        parent_session_id: &str,
        name: &str,
        paths: Option<Vec<String>>,
        discard: bool,
        caller: ApplyCaller,
    ) -> anyhow::Result<AppliedChanges> {
        let child_id = self.resolve_saved_child(parent_session_id, name).await?;
        let (root, workspace) = {
            let Some(marker) = self.read_worktree_marker(&child_id) else {
                anyhow::bail!(
                    "spawn \"{name}\" has no isolated workspace to apply: it ran in the parent's \
                     tree, or its copy is already gone"
                );
            };
            (marker.root_session_id, marker.workspace)
        };
        let client = matches!(caller, ApplyCaller::Client);
        // The record, first and alone.
        let write_roots: Vec<std::path::PathBuf> = match caller {
            ApplyCaller::Turn(roots) => roots,
            ApplyCaller::Engine | ApplyCaller::Client => {
                self.write_roots_of(parent_session_id, &workspace).await?
            }
        };
        // An apply or a discard of a child still running would take half its
        // work: the copy's files mid-write, or the copy itself from under
        // it. The child's gate is claimed for the whole apply or discard,
        // atomically with the check, so a resume that would start the child
        // again cannot begin while the apply reads the copy — and an apply
        // cannot begin while a resume holds the gate: whichever claims
        // first, the other refuses. The wait for a run winding down happens
        // here, before the root lock, so it never holds up a spawn of the
        // tree.
        let _child_claim = claim_child_for_apply(&self.spawns, &child_id, name).await?;
        let worktree = self.worktree_locks.lock_of(&root);
        let _worktree = worktree.lock().await;
        #[cfg(test)]
        self.worktree_locks.pause_apply().await;
        // A client's request was checked for plan mode and for running
        // work before any lock; what changed since — the session switched
        // to plan mode, or a turn started (it holds the record, so it may
        // be about to ask for this very lock) — refuses the apply now,
        // under the lock, where nothing new can slip in after the check.
        if client {
            if let Some((mode, _)) = self.permission_mode_snapshot(parent_session_id).await {
                anyhow::ensure!(
                    mode != "plan",
                    "plan mode refuses applying a child's changes: it writes the workspace. \
                     Change the session's mode, or let the model apply it in a turn."
                );
            }
            anyhow::ensure!(
                !self.workspace_work_running(parent_session_id).await,
                "{WORK_RUNNING}"
            );
        }
        let Some(mut marker) = self.read_worktree_marker(&child_id) else {
            anyhow::bail!(
                "spawn \"{name}\" has no isolated workspace to apply: it ran in the parent's \
                 tree, or its copy is already gone"
            );
        };
        if let Some(project) = &marker.project {
            anyhow::bail!(
                "project worktree {} uses Git branch {}. Use Git or a merge request to integrate it. spawn_apply cannot apply or discard it.",
                marker.dir.display(),
                project.branch
            );
        }
        if discard {
            self.remove_child_worktree(&child_id).await;
            return Ok(AppliedChanges {
                spawn_id: child_id,
                workspace_removed: true,
                ..AppliedChanges::default()
            });
        }
        // A shared-workspace child of this session still writing the same
        // tree races the apply's writes — the same rule a code restore
        // restores under. An isolated child works in a copy and never
        // blocks anything.
        if let Some(names) = self.shared_children_running(parent_session_id) {
            anyhow::bail!(
                "a background child working in this session's workspace is still running: \
                 {names}. Cancel it with spawn_cancel, or wait for it to end, then apply again."
            );
        }
        if !marker.dir.is_dir() {
            anyhow::bail!(
                "the isolated workspace of \"{name}\" is gone: spawn a new child for the rest"
            );
        }
        // The child's changes as they stand now, against the pinned base:
        // what `paths` of `None` means, and what "everything applied" is
        // judged against.
        let diff = self
            .snapshots
            .worktree_changes(&marker.shadow, &marker.dir, &marker.base_commit)
            .await
            .map_err(|e| anyhow::anyhow!("reading the child's changes failed: {e}"))?;
        let changed: Vec<String> = diff.files.iter().map(|file| file.path.clone()).collect();
        let asked: Vec<String> = paths.unwrap_or_else(|| changed.clone());
        // What the workspace holds at the paths an earlier apply of this
        // copy wrote: a taken path is one only while the workspace holds
        // exactly what that apply wrote. A rewind of the turn that applied
        // it, or a parent edit since, makes it a path for the merge again
        // instead of one answered "already applied" while the child's edit
        // may sit in no tree at all.
        let mut ws_blobs = if marker.applied.is_empty() {
            std::collections::HashMap::new()
        } else {
            let probe: Vec<String> = marker
                .applied
                .iter()
                .map(|taken| taken.path.clone())
                .filter(|path| changed.contains(path))
                .collect();
            self.snapshots
                .workspace_blobs(&marker.shadow, &marker.workspace, &probe)
                .await
        };
        // Every asked path must be a path the child changed, and not one the
        // copy never covered: a nested repository of the workspace is empty
        // in the copy, and a directory over the file cap was left behind —
        // neither has anything to apply.
        for path in &asked {
            if let Some(skipped) = diff.skipped.iter().find(|skipped| {
                skipped.path == *path || path.starts_with(&format!("{}/", skipped.path))
            }) {
                anyhow::bail!(
                    "spawn \"{name}\" never copied {path}: {reason}. The paths an apply may \
                     write are the ones its changes payload lists.",
                    reason = skipped.reason
                );
            }
            if !changed.contains(path) {
                anyhow::bail!(
                    "spawn \"{name}\" did not change {path}. The paths an apply may write are \
                     the ones its changes payload lists."
                );
            }
        }
        // Every asked path passes the same protected-path check a
        // write_file would, before anything is merged: an apply never
        // writes the harness's own directories or a protected name, not
        // even under an approval of the call itself. A path the child made
        // a symlink is judged by its target too — where a write through
        // the link would land. Paths an earlier apply already wrote are
        // not asked for again: the parent may have changed them since.
        let engine = self
            .get_runtime(parent_session_id)
            .await
            .map(|runtime| runtime.engine.clone())
            .ok_or_else(|| anyhow::anyhow!("session {parent_session_id} is not open"))?;
        // A path an earlier apply wrote that the copy has since taken back
        // to the base is in no list this apply answers from — `changed` no
        // longer names it, so nothing would ever move its revert and the
        // completion check would take the copy away with the workspace
        // still holding the applied edit. It is named as a refusal
        // instead, and it keeps the copy until the parent takes the change
        // back itself or discards the child.
        let reverted: Vec<SkippedPath> = marker
            .applied
            .iter()
            .filter(|taken| !changed.contains(&taken.path))
            .map(|taken| SkippedPath {
                path: taken.path.clone(),
                reason: REVERTED_AFTER_APPLY.to_string(),
            })
            .collect();
        // The workspace a symlink of the child's would stand in: the disk
        // now, and every path the child changed as the copy holds it.
        let links = LinkWorld::new(&marker.workspace, &marker.dir, &changed);
        let mut existing: Option<ExistingLinks> = None;
        let protected = |landed: &std::path::Path| {
            engine.write_is_protected(&landed.to_string_lossy(), &marker.workspace)
        };
        let mut refused: Vec<SkippedPath> = reverted;
        let mut already_applied: Vec<String> = Vec::new();
        let mut to_apply: Vec<String> = Vec::new();
        for path in &asked {
            // A path an earlier apply wrote while the copy still holds what
            // went is not asked for again: nothing about it changed. One the
            // copy moved since — a child that resumed and re-edited — falls
            // through and is taken like any other.
            if changed.contains(path) && still_taken(&marker, &diff.blobs, &ws_blobs, path) {
                already_applied.push(path.clone());
                continue;
            }
            if engine.write_is_protected(path, &marker.workspace) {
                refused.push(SkippedPath {
                    path: path.clone(),
                    reason: REFUSED_REASON.to_string(),
                });
                continue;
            }
            let mut reason = symlink_refused(
                &marker.dir.join(path),
                path,
                &links,
                &write_roots,
                &protected,
            );
            // A symlink this change makes where the workspace holds
            // anything else can move the links the workspace already
            // holds, so each is resolved again with the change in.
            if reason.is_none()
                && matches!(
                    links.overlay.get(&links.workspace.join(path)),
                    Some(Node::Link(_))
                )
            {
                let existing = existing.get_or_insert_with(|| {
                    rb_tools::snapshots::symlinks_under(&links.workspace, MAX_LINK_SCAN)
                });
                reason = existing_link_moved(path, &links, existing, &write_roots, &protected);
            }
            if let Some(reason) = reason {
                refused.push(SkippedPath {
                    path: path.clone(),
                    reason,
                });
            } else {
                to_apply.push(path.clone());
            }
        }
        if to_apply.is_empty() {
            return Ok(AppliedChanges {
                spawn_id: child_id,
                refused,
                already_applied,
                ..AppliedChanges::default()
            });
        }
        let outcome = self
            .snapshots
            .worktree_apply(
                parent_session_id,
                &marker.workspace,
                &self.snapshot_options(parent_session_id).await,
                &rb_tools::snapshots::WorktreeChild {
                    shadow: marker.shadow.clone(),
                    dir: marker.dir.clone(),
                    base: marker.base_commit.clone(),
                },
                &to_apply,
                // What earlier applies of this copy wrote, with the blob
                // each path held when it went: the merge treats a path the
                // workspace still holds that way as this apply's own.
                &marker
                    .applied
                    .iter()
                    .map(|taken| (taken.path.clone(), taken.blob.clone()))
                    .collect::<std::collections::HashMap<String, Option<String>>>(),
            )
            .await;
        let (restored, removed, skipped, during, written_blobs) = match outcome {
            rb_tools::snapshots::ApplyOutcome::Conflicted { conflicts } => {
                return Ok(AppliedChanges {
                    spawn_id: child_id,
                    conflicts: conflicts
                        .into_iter()
                        .map(|path| SkippedPath {
                            path,
                            reason: CONFLICT_REASON.to_string(),
                        })
                        .collect(),
                    refused,
                    already_applied,
                    ..AppliedChanges::default()
                });
            }
            rb_tools::snapshots::ApplyOutcome::Unavailable(reason) => {
                anyhow::bail!("applying the child's changes failed: {reason}");
            }
            rb_tools::snapshots::ApplyOutcome::Applied {
                restored,
                removed,
                skipped,
                during,
                blobs,
            } => (restored, removed, skipped, during, blobs),
        };
        // A path the workspace changed under while the apply ran is not
        // the merge's to have written: it is named, and the paths the
        // workspace held still did go through.
        let conflicts: Vec<SkippedPath> = during
            .into_iter()
            .map(|path| SkippedPath {
                path,
                reason: CONFLICT_DURING_APPLY.to_string(),
            })
            .collect();
        refused.extend(
            skipped
                .into_iter()
                .map(|(path, reason)| SkippedPath { path, reason }),
        );
        let mut applied: Vec<String> = Vec::with_capacity(restored.len() + removed.len());
        for path in restored.iter().chain(removed.iter()) {
            if !applied.contains(path) {
                applied.push(path.clone());
            }
        }
        // The copy is kept for the paths that are left. A path the restore
        // refused stays unapplied, so the parent can take it itself and
        // discard what remains. Each applied path is recorded with what the
        // copy holds for it, the content the apply wrote and the content it
        // replaced, so a later apply can tell a path that stands as taken
        // from one the copy moved since or a rewind took back.
        for path in &applied {
            let blob = diff.blobs.get(path).cloned();
            let blobs = written_blobs.get(path);
            let (written, from) = match blobs {
                Some(blobs) => (blobs.written.clone(), blobs.from.clone()),
                None => (None, None),
            };
            // The workspace now holds exactly what this apply wrote at the
            // path, so the completion check below judges it as it stands.
            match &written {
                Some(blob) => {
                    ws_blobs.insert(path.clone(), blob.clone());
                }
                None => {
                    ws_blobs.remove(path);
                }
            }
            match marker.applied.iter_mut().find(|taken| &taken.path == path) {
                Some(taken) => {
                    taken.blob = blob;
                    taken.written = written;
                    taken.from = from;
                }
                None => marker.applied.push(crate::spawn::worktrees::AppliedPath {
                    path: path.clone(),
                    blob,
                    written,
                    from,
                }),
            }
        }
        if changed
            .iter()
            .chain(marker.applied.iter().map(|taken| &taken.path))
            .all(|path| still_taken(&marker, &diff.blobs, &ws_blobs, path))
        {
            self.remove_child_worktree(&child_id).await;
            return Ok(AppliedChanges {
                spawn_id: child_id,
                applied,
                already_applied,
                refused,
                workspace_removed: true,
                conflicts: conflicts.clone(),
            });
        }
        self.save_worktree_marker(&child_id, &marker);
        Ok(AppliedChanges {
            spawn_id: child_id,
            applied,
            already_applied,
            refused,
            workspace_removed: false,
            conflicts,
        })
    }

    /// Settle the roster row of a child whose changes were applied or
    /// discarded and push the roster again, so a client's badge goes with
    /// the answer without polling.
    async fn note_changes_applied(&self, parent: &str, child: &str, discard: bool) {
        self.spawns.mark_changes_applied(child, discard);
        self.push_roster(parent).await;
    }

    /// The files an isolated child's copy holds against the base it
    /// started from, for `ListChildChanges`: the roster row carries only
    /// the counts. Read-only — it takes the root worktree lock so it never
    /// reads a copy an apply of the same tree is halfway through taking
    /// away, and holds nothing else.
    pub async fn list_child_changes(
        &self,
        parent_session_id: &str,
        name: &str,
    ) -> anyhow::Result<ListedChildChanges> {
        let child_id = self.resolve_saved_child(parent_session_id, name).await?;
        let root = {
            let Some(marker) = self.read_worktree_marker(&child_id) else {
                anyhow::bail!(
                    "spawn \"{name}\" has no isolated workspace to list: it ran in the parent's \
                     tree, or its copy is already gone"
                );
            };
            marker.root_session_id
        };
        let worktree = self.worktree_locks.lock_of(&root);
        let _held = worktree.lock().await;
        let marker = self.read_worktree_marker(&child_id).ok_or_else(|| {
            anyhow::anyhow!(
                "spawn \"{name}\" has no isolated workspace to list: it ran in the parent's \
                 tree, or its copy is already gone"
            )
        })?;
        anyhow::ensure!(
            marker.dir.is_dir(),
            "the isolated workspace of \"{name}\" is gone: spawn a new child for the rest"
        );
        let diff = self
            .checkout_diff(&marker.checkout())
            .await
            .map_err(|e| anyhow::anyhow!("reading the child's changes failed: {e}"))?;
        let mut skipped: Vec<SkippedPath> = marker
            .skipped
            .iter()
            .map(|entry| SkippedPath {
                path: entry.path.clone(),
                reason: entry.reason.clone(),
            })
            .collect();
        for entry in &diff.skipped {
            if !skipped.iter().any(|kept| kept.path == entry.path) {
                skipped.push(SkippedPath {
                    path: entry.path.clone(),
                    reason: entry.reason.clone(),
                });
            }
        }
        let truncated = diff.files.len() > super::worktrees::CHANGES_CAP
            || skipped.len() > super::worktrees::CHANGES_CAP;
        let changed: Vec<&str> = diff.files.iter().map(|file| file.path.as_str()).collect();
        let applied = !changed.is_empty()
            && changed
                .iter()
                .all(|path| marker.applied.iter().any(|taken| &taken.path == path));
        Ok(ListedChildChanges {
            spawn_id: child_id,
            workspace: marker.dir.display().to_string(),
            files: diff
                .files
                .into_iter()
                .take(super::worktrees::CHANGES_CAP)
                .map(|file| rb_ipc::ChildFileChange {
                    path: file.path,
                    status: file.status.to_string(),
                    added: file.added,
                    removed: file.removed,
                })
                .collect(),
            skipped: skipped
                .into_iter()
                .take(super::worktrees::CHANGES_CAP)
                .collect(),
            truncated,
            applied,
        })
    }
}

/// The answer of [`Engine::list_child_changes`], the `ChildChangesListed`
/// payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedChildChanges {
    pub spawn_id: String,
    pub workspace: String,
    pub files: Vec<rb_ipc::ChildFileChange>,
    pub skipped: Vec<SkippedPath>,
    pub truncated: bool,
    pub applied: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    /// A workspace and a copy beside it, with what is outside both.
    struct Trees {
        root: PathBuf,
        ws: PathBuf,
        copy: PathBuf,
    }

    fn new_trees() -> Trees {
        let root = std::fs::canonicalize(crate::testing::scratch_dir()).unwrap();
        let (ws, copy) = (root.join("ws"), root.join("copy"));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&copy).unwrap();
        Trees { root, ws, copy }
    }

    /// The refusal of the copy's link at `rel`, with `changed` the paths the
    /// child changed and nothing protected.
    fn judge(trees: &Trees, rel: &str, changed: &[&str]) -> Option<String> {
        let changed: Vec<String> = changed.iter().map(|path| path.to_string()).collect();
        let world = LinkWorld::new(&trees.ws, &trees.copy, &changed);
        symlink_refused(&trees.copy.join(rel), rel, &world, &[], &|_: &Path| false)
    }

    /// The probe: `c -> .` and `b -> c/../secret` in one apply. Lexically
    /// `b` lands on the workspace's own `secret`; the kernel follows `c`
    /// to the workspace and `..` climbs out of it. With `c` a plain
    /// directory on disk until the apply writes the link, both states are
    /// followed and the one outside refuses `b`. `c` alone is a loop.
    #[test]
    fn a_link_through_a_new_link_is_judged_where_the_kernel_lands_it() {
        let trees = new_trees();
        std::fs::create_dir_all(trees.ws.join("c")).unwrap();
        symlink(".", trees.copy.join("c")).unwrap();
        symlink("c/../secret", trees.copy.join("b")).unwrap();
        let outside = trees.root.join("secret");
        assert_eq!(
            judge(&trees, "b", &["b", "c"]),
            Some(format!(
                "symlink to {}: its target is outside the workspace's writable roots.",
                outside.display()
            ))
        );
        let refused = judge(&trees, "c", &["b", "c"]).expect("a link to its own directory");
        assert!(refused.contains("loops"), "{refused}");
        // With nothing at `c` on disk, `..` after it has no answer at all:
        // refused as unknowable, not judged by its text.
        std::fs::remove_dir(trees.ws.join("c")).unwrap();
        let refused = judge(&trees, "b", &["b", "c"]).expect("refused");
        assert!(refused.contains("cannot be told"), "{refused}");
    }

    /// Two new links in a row: whichever is written first, the chain's end
    /// is judged, and an end outside refuses the first link.
    #[test]
    fn a_chain_of_two_new_links_is_judged_at_its_end() {
        let trees = new_trees();
        let elsewhere = trees.root.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        symlink("two", trees.copy.join("one")).unwrap();
        symlink(&elsewhere, trees.copy.join("two")).unwrap();
        assert_eq!(
            judge(&trees, "one", &["one", "two"]),
            Some(format!(
                "symlink to {}: its target is outside the workspace's writable roots.",
                elsewhere.display()
            ))
        );
        // A chain that ends inside is fine, in either state of `two`.
        let inside = new_trees();
        std::fs::create_dir_all(inside.copy.join("src")).unwrap();
        std::fs::write(inside.copy.join("src/main.rs"), "fn main() {}\n").unwrap();
        symlink("two", inside.copy.join("one")).unwrap();
        symlink("src/main.rs", inside.copy.join("two")).unwrap();
        assert_eq!(judge(&inside, "one", &["one", "two", "src/main.rs"]), None);
    }

    /// A new link through a link the workspace already holds: `..` is taken
    /// from where the existing link really points, not from its name.
    #[test]
    fn a_new_link_through_an_existing_directory_link_is_resolved_physically() {
        let trees = new_trees();
        let deep = trees.root.join("outside").join("deep");
        std::fs::create_dir_all(&deep).unwrap();
        symlink(&deep, trees.ws.join("d")).unwrap();
        symlink("d/../secret", trees.copy.join("b")).unwrap();
        assert_eq!(
            judge(&trees, "b", &["b"]),
            Some(format!(
                "symlink to {}: its target is outside the workspace's writable roots.",
                trees.root.join("outside").join("secret").display()
            ))
        );
    }

    /// A relative target that stays inside the workspace is applied.
    #[test]
    fn a_relative_target_inside_the_workspace_is_allowed() {
        let trees = new_trees();
        std::fs::create_dir_all(trees.ws.join("src")).unwrap();
        std::fs::create_dir_all(trees.ws.join("lib")).unwrap();
        std::fs::write(trees.ws.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::create_dir_all(trees.copy.join("lib")).unwrap();
        symlink("../src/main.rs", trees.copy.join("lib/link")).unwrap();
        assert_eq!(judge(&trees, "lib/link", &["lib/link"]), None);
    }

    /// Links that point at each other never resolve: refused, not looped
    /// on.
    #[test]
    fn a_link_cycle_is_refused_past_the_hop_limit() {
        let trees = new_trees();
        symlink("two", trees.copy.join("one")).unwrap();
        symlink("one", trees.copy.join("two")).unwrap();
        let refused = judge(&trees, "one", &["one", "two"]).expect("refused");
        assert!(refused.contains("cannot be told"), "{refused}");
    }

    /// The refusal for the child's change at `rel` as a whole: its own
    /// link judgment, and — when the change makes a symlink — the move of
    /// every existing link it would carry somewhere new. Nothing
    /// protected, no extra roots.
    fn judge_change(trees: &Trees, rel: &str, changed: &[&str]) -> Option<String> {
        judge_change_scanning(trees, rel, changed, MAX_LINK_SCAN)
    }

    /// [`judge_change`] with the walk for existing links bounded at `limit`.
    fn judge_change_scanning(
        trees: &Trees,
        rel: &str,
        changed: &[&str],
        limit: usize,
    ) -> Option<String> {
        let changed: Vec<String> = changed.iter().map(|path| path.to_string()).collect();
        let world = LinkWorld::new(&trees.ws, &trees.copy, &changed);
        let existing = rb_tools::snapshots::symlinks_under(&world.workspace, limit);
        symlink_refused(&trees.copy.join(rel), rel, &world, &[], &|_: &Path| false)
            .or_else(|| existing_link_moved(rel, &world, &existing, &[], &|_: &Path| false))
    }

    /// A link already in the workspace, resolved today through a real
    /// directory, moves when the apply replaces that directory with a
    /// symlink: `a/b/cfg -> tools/../../../x` lands on the workspace's own
    /// `x` while `a/b/tools` is a directory, and on something outside it
    /// once `tools` is a link to `../../c`, because the `..`s are taken
    /// from where the link lands. The child's own link points inside, so
    /// only the move of the existing one refuses the change, and it is
    /// named.
    #[test]
    fn a_directory_replaced_by_a_link_is_refused_for_the_links_it_moves() {
        let trees = new_trees();
        std::fs::create_dir_all(trees.ws.join("a/b/tools")).unwrap();
        std::fs::create_dir_all(trees.ws.join("c")).unwrap();
        symlink("tools/../../../x", trees.ws.join("a/b/cfg")).unwrap();
        std::fs::create_dir_all(trees.copy.join("a/b")).unwrap();
        symlink("../../c", trees.copy.join("a/b/tools")).unwrap();

        // The child's link on its own is fine: it lands on the
        // workspace's own `c` in either state of the directory.
        assert_eq!(judge(&trees, "a/b/tools", &["a/b/tools"]), None);
        // The change is refused for the link it would move.
        let refused = judge_change(&trees, "a/b/tools", &["a/b/tools"]).expect("refused");
        assert!(
            refused.contains("a/b/cfg") && refused.contains("outside the workspace's writable"),
            "{refused}"
        );
        // The same change with no existing link through the directory
        // applies.
        std::fs::remove_file(trees.ws.join("a/b/cfg")).unwrap();
        assert_eq!(judge_change(&trees, "a/b/tools", &["a/b/tools"]), None);
    }

    /// A link already in the workspace whose target walks through the
    /// directory but lands the same way either way — here the link it
    /// would follow is a link to the directory itself — is judged, not
    /// assumed safe; a landing that loops refuses the change.
    #[test]
    fn an_existing_link_through_the_directory_is_re_judged_not_trusted() {
        let trees = new_trees();
        std::fs::create_dir_all(trees.ws.join("d/sub")).unwrap();
        // Through `d`, and already resolving where the change would send
        // it: refused only if the re-judged landing is a loop.
        symlink("d/.", trees.ws.join("cfg")).unwrap();
        symlink(".", trees.copy.join("d")).unwrap();
        let refused = judge_change(&trees, "d", &["d"]).expect("refused");
        assert!(refused.contains("loops"), "{refused}");
    }

    /// The walk for existing links is bounded: past the bound the
    /// directory-to-symlink change is refused rather than judged on a
    /// tree it did not see whole.
    #[test]
    fn a_walk_past_its_bound_refuses_the_directory_to_link_change() {
        let trees = new_trees();
        std::fs::create_dir_all(trees.ws.join("tools")).unwrap();
        std::fs::create_dir_all(trees.ws.join("other")).unwrap();
        symlink("other", trees.copy.join("tools")).unwrap();
        std::fs::create_dir_all(trees.ws.join("many")).unwrap();
        // The bound is a parameter of the walk, so the tree is a few links
        // past a small one, not 50,000 files past `MAX_LINK_SCAN`.
        const LIMIT: usize = 20;
        for n in 0..=LIMIT {
            std::fs::write(trees.ws.join("many").join(format!("f{n}")), "x\n").unwrap();
        }
        let refused = judge_change_scanning(&trees, "tools", &["tools"], LIMIT).expect("refused");
        assert!(
            refused.contains("cannot be judged") && refused.contains("20"),
            "{refused}"
        );
    }
}
