use crate::permissions::arity;
use crate::permissions::constants::FIELD_COMMAND;
use crate::permissions::decision::PermissionEffect;
use crate::permissions::request::{CommandFacts, PATH_SCOPE_TOOL, ReadRedirect, ShellParseState};
use crate::permissions::request::{CwdFacts, ResourceAccess, ResourceFacts, ResourceKind};
use crate::permissions::shell::analyze_shell_command;
use crate::permissions::{
    CommandMatcher, PathMatcher, PermissionCategory, PermissionDecision, PermissionMode,
    PermissionRegistry, PermissionRequest, PermissionRule, RuleMatcher, ToolName,
    combine_rule_decisions,
};
use crate::scope::{PathAccess, ScopeNeed, absolute, canonicalize_lenient};
use anyhow::{Result, anyhow};
use rb_schema::approval::GrantBreadth;
use rb_schema::auto_review::AutoReviewConfig;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Files under `/proc` that name no process of the caller.
const PROC_ALLOWED: [&str; 5] = [
    "/proc/cpuinfo",
    "/proc/meminfo",
    "/proc/version",
    "/proc/loadavg",
    "/proc/uptime",
];

/// The directory holding the `.git` that governs `base`, or `base`.
fn repo_root_of(base: &Path) -> PathBuf {
    let root = base
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(base);
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

/// Whether a word names a path the daemon and the shell resolve differently
/// or a descriptor of the daemon: `/proc/self/cwd/..` resolves against the
/// daemon's own process, `/dev/fd/N` and `/dev/std*` against its descriptors.
/// Judged on the lexical form (`.` and `..` applied), because the canonical
/// form of a magic link is a real directory that hides it.
fn is_magic_path(raw: &str, base: &Path) -> bool {
    let mut clean = PathBuf::new();
    for component in absolute(raw, base).components() {
        match component {
            Component::ParentDir => {
                clean.pop();
            }
            Component::CurDir => {}
            other => clean.push(other.as_os_str()),
        }
    }
    let path = clean.to_string_lossy();
    let proc = path == "/proc" || path.starts_with("/proc/");
    (proc && !PROC_ALLOWED.contains(&&*path))
        || path.starts_with("/dev/fd")
        || path.starts_with("/dev/std")
}

/// Whether an input redirection names a sensitive path, or one that cannot
/// be told. Targets come from the lexer, after quote removal.
fn redirect_reads_sensitive(
    redirects: &[ReadRedirect],
    base: &Path,
    sensitive: impl Fn(&Path) -> bool,
) -> bool {
    for redirect in redirects {
        let target = redirect.path.as_str();
        if target.is_empty() {
            return true;
        }
        if redirect.tilde && target != "~" && !target.starts_with("~/") {
            return true;
        }
        // A quoted `~` is a plain file name; `absolute` would expand it, which
        // only makes the check stricter.
        if is_magic_path(target, base) {
            return true;
        }
        let path = absolute(target, base);
        match canonicalize_lenient(&path) {
            None => return true,
            Some(real) => {
                if sensitive(&path) || sensitive(&real) {
                    return true;
                }
            }
        }
    }
    false
}

/// Directories where every write asks, whatever standing allows exist: a
/// repository's `.git` (its config runs commands, `core.fsmonitor` on the
/// next `git status`) and a project's `.rustbucket` (its config runs as the owner).
const ASK_EVERY_WRITE: [&str; 2] = [".git", ".rustbucket"];

/// Where a standing allow came from: an answer on an approval card.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllowSource {
    /// "Allow for this session": kept in memory, gone when the session ends.
    Session,
    /// "Allow for this project": kept in `state.json` under the project.
    Project,
}

impl AllowSource {
    /// The prefix of the ids of the rules a card answer of this source makes.
    fn id_prefix(self) -> &'static str {
        match self {
            Self::Session => "session-allow-",
            Self::Project => "project-allow-",
        }
    }
}

/// Holds a permission registry and exposes the
/// classify-then-evaluate-then-combine pipeline used by the agent loop.
pub struct PermissionEngine {
    registry: Arc<Mutex<PermissionRegistry>>,
    /// Owner grants from approval cards; Auto cannot use these to bypass
    /// explicit checkpoints, and no mode lets one beat a deny or a rule the
    /// config wrote.
    session_rules: Mutex<Vec<(AllowSource, PermissionRule)>>,
    /// The config dir and the data dir, with their canonical forms.
    harness_dirs: Vec<PathBuf>,
    /// The harness's credential files by exact path (as given and canonical):
    /// what a read inside the workspace may not open silently even though
    /// the data dir as a whole is left out there.
    harness_secrets: Vec<PathBuf>,
    /// Exact paths the owner let a session read though the deny list covers
    /// them, canonical.
    granted_reads: Mutex<Vec<PathBuf>>,
}

/// The files of the config and data dirs that hold credentials.
pub const HARNESS_SECRET_FILES: [&str; 3] = ["secrets.json", "auth.json", "credentials.json"];

impl PermissionEngine {
    /// Build an engine over `registry`. The daemon passes the registry its
    /// Lua host filled from the stdlib and the user's `init.lua`.
    pub fn new(registry: Arc<Mutex<PermissionRegistry>>) -> Self {
        Self {
            registry,
            session_rules: Mutex::new(Vec::new()),
            harness_dirs: Vec::new(),
            harness_secrets: Vec::new(),
            granted_reads: Mutex::new(Vec::new()),
        }
    }

    /// Directories of the harness's own files, the config dir and the data
    /// dir: a write inside either is protected configuration. The engine
    /// keeps each as given and canonical, so a symlinked dir matches too.
    pub fn with_harness_dirs(mut self, dirs: impl IntoIterator<Item = PathBuf>) -> Self {
        for dir in dirs {
            if let Some(real) = canonicalize_lenient(&dir)
                && real != dir
            {
                self.harness_dirs.push(real);
            }
            self.harness_dirs.push(dir);
        }
        let secrets: Vec<PathBuf> = self
            .harness_dirs
            .iter()
            .flat_map(|dir| HARNESS_SECRET_FILES.iter().map(|name| dir.join(name)))
            .collect();
        self.harness_secrets = secrets;
        self
    }

    /// Let this session read `raw` (relative to `cwd`) though the deny list
    /// covers it: the owner answered for the session. The grant is the exact
    /// path, nothing around it.
    pub fn grant_denied_read(&self, raw: &str, cwd: &Path) {
        let Some(real) = canonicalize_lenient(&absolute(raw, cwd)) else {
            return;
        };
        if let Ok(mut granted) = self.granted_reads.lock()
            && !granted.contains(&real)
        {
            granted.push(real);
        }
    }

    /// Whether a search rooted at `raw` walks into denied paths: the
    /// directory is an ancestor of a deny glob's literal prefix. A tool that
    /// filters its walk (`grep`, `glob`, `read_file`) skips them and needs no
    /// answer; any other tool that reads a tree must ask.
    pub fn read_reaches_denied(&self, raw: &str, cwd: &Path) -> bool {
        let deny = self.read_deny();
        canonicalize_lenient(&absolute(raw, cwd)).is_some_and(|real| {
            deny.is_ancestor_of_denied(&real)
                && !self.granted_reads.lock().is_ok_and(|g| g.contains(&real))
        })
    }

    /// The compiled read deny list now in effect.
    pub fn read_deny(&self) -> Arc<crate::permissions::ReadDeny> {
        self.registry.lock().map_or_else(
            |_| {
                Arc::new(crate::permissions::ReadDeny::new(
                    &rb_schema::config_permissions::default_read_deny(),
                ))
            },
            |registry| registry.read_deny(),
        )
    }

    /// Whether the call writes protected configuration: a path inside the
    /// harness's config or data dir, or one with a component named in
    /// `rb.opt.permissions.protected`. The plan file lives in the data dir
    /// and is the one write there the session makes for itself.
    pub fn writes_protected_config(&self, req: &PermissionRequest) -> bool {
        let names = self
            .registry
            .lock()
            .map(|registry| registry.protected_names())
            .unwrap_or_else(|_| rb_schema::config_permissions::default_protected());
        let plan = req.tags.iter().any(|tag| tag == crate::plan::PLAN_FILE_TAG);
        writes_where_every_write_asks(req)
            || req.resources.iter().any(|resource| {
                let protected = |path: &Path| {
                    path.components().any(|component| {
                        matches!(component, Component::Normal(name)
                            if name.to_str().is_some_and(|name| names.iter().any(|n|
                                rb_schema::config_permissions::protected_name_matches(name, n))))
                    }) || (!plan && self.harness_dirs.iter().any(|dir| path.starts_with(dir)))
                };
                resource.kind == ResourceKind::Path
                    && resource.access != ResourceAccess::Read
                    && (protected(Path::new(&resource.raw))
                        || resource.canonical.as_deref().is_some_and(protected))
            })
    }

    /// Whether writing `path`, named the way the session would name it under
    /// `cwd`, is a write the gate would ask about: protected configuration,
    /// one of the harness's own directories, or a name every write asks in.
    /// The same judgment [`PermissionEngine::writes_protected_config`]
    /// makes of a call's resources, for a writer that learns each path only
    /// as it works — an apply of a child's changes — so no path of it slips
    /// past the check a file tool's write passes.
    pub fn write_is_protected(&self, path: &str, cwd: &Path) -> bool {
        let absolute_path = absolute(path, cwd);
        let request = PermissionRequest {
            session_id: String::new(),
            mode: String::new(),
            tool: ToolName::Other(String::new()),
            category: PermissionCategory::Write,
            cwd: CwdFacts {
                raw: cwd.to_path_buf(),
                canonical: cwd.to_path_buf(),
                inside_workspace: true,
            },
            command: None,
            resources: vec![ResourceFacts {
                kind: ResourceKind::Path,
                access: ResourceAccess::Write,
                raw: path.to_string(),
                canonical: canonicalize_lenient(&absolute_path),
                inside_workspace: false,
            }],
            tags: Vec::new(),
            reroot: None,
        };
        self.writes_protected_config(&request)
    }

    /// Inherit the current standing rules without sharing later session grants.
    pub fn fork(&self) -> Self {
        Self {
            registry: self.registry.clone(),
            session_rules: Mutex::new(self.list_standing_allows()),
            harness_dirs: self.harness_dirs.clone(),
            harness_secrets: self.harness_secrets.clone(),
            granted_reads: Mutex::new(
                self.granted_reads
                    .lock()
                    .map_or_else(|_| Vec::new(), |g| g.clone()),
            ),
        }
    }

    /// Whether a read of the directory `dir`, or of the path `raw` as the
    /// call named it, is sensitive: the read deny list covers it
    /// (`rb.opt.permissions.read_deny` over the shipped defaults), or it
    /// sits in one of the harness's own directories (its config and data,
    /// where the credentials live). A path-scope request for such a read is
    /// tagged `path.sensitive`, so a mode that allows reads anywhere still
    /// asks and no reviewer settles it.
    pub fn read_is_sensitive(&self, dir: &Path, raw: &str, cwd: &Path) -> bool {
        self.read_matches(dir, raw, cwd, true)
    }

    /// Whether the read deny list alone covers the read: what asks inside
    /// the workspace roots. The harness's directories are left out there,
    /// because a workspace may sit in or around them.
    pub fn read_is_denied(&self, dir: &Path, raw: &str, cwd: &Path) -> bool {
        self.read_matches(dir, raw, cwd, false)
    }

    fn read_matches(&self, dir: &Path, raw: &str, cwd: &Path, harness: bool) -> bool {
        let deny = self.read_deny();
        let named = canonicalize_lenient(&absolute(raw, cwd));
        if let Some(named) = &named
            && self.granted_reads.lock().is_ok_and(|g| g.contains(named))
        {
            return false;
        }
        let sensitive = |path: &Path| {
            deny.is_denied(path)
                || self.harness_secrets.iter().any(|file| path == file)
                || (harness
                    && self
                        .harness_dirs
                        .iter()
                        .any(|harness| path.starts_with(harness)))
        };
        sensitive(dir) || named.as_deref().is_some_and(sensitive)
    }

    /// A command the catalog vouched for as read-only still reads whatever
    /// its arguments name. Drop the tag when an argument reaches a path the
    /// read deny list or the harness's own directories cover (or a directory
    /// that holds one, which a recursive command walks), and when the
    /// arguments cannot be resolved: a glob, `~user`, or a `<` redirect.
    fn drop_read_only_on_sensitive_args(
        &self,
        req: &mut PermissionRequest,
        globs: &crate::permissions::ReadDeny,
    ) {
        use crate::permissions::request::EFFECT_READ_ONLY_TAG;
        if !req.tags.iter().any(|tag| tag == EFFECT_READ_ONLY_TAG) {
            return;
        }
        let (facts, base) = match &req.reroot {
            Some(reroot) => (reroot.facts.clone(), reroot.dir.clone()),
            None => match &req.command {
                Some(command) => (command.clone(), req.cwd.canonical.clone()),
                None => return,
            },
        };
        let repo_root = repo_root_of(&base);
        let mut unsafe_args = facts.commands.is_empty()
            || redirect_reads_sensitive(&facts.read_redirects, &base, |p| {
                self.path_reaches_sensitive(globs, p)
            });
        'outer: for command in facts.commands.iter().filter(|_| !unsafe_args) {
            if self.recursive_read_reaches_sensitive(command, &base, globs) {
                unsafe_args = true;
                break 'outer;
            }
            let is_git = Path::new(&command.program)
                .file_name()
                .is_some_and(|name| name == "git");
            let mut operands_only = false;
            for arg in &command.args {
                if !operands_only && arg == "--" {
                    operands_only = true;
                    continue;
                }
                // A value glued to an option can climb out of the directory
                // the glue split guessed at (`-Ssrc/../../x`).
                if !operands_only && arg.starts_with('-') && arg.contains("..") {
                    unsafe_args = true;
                    break 'outer;
                }
                // An option may carry a path: `--file=~/.netrc`, or glued to
                // a short option: `-f/etc/shadow`, `-m../x`.
                let glued;
                let value = if operands_only {
                    arg.as_str()
                } else if arg.starts_with("--") {
                    match arg.split_once('=') {
                        Some((_, value)) => value,
                        None => continue,
                    }
                } else if arg.starts_with('-') && arg.len() > 1 {
                    glued = glued_path(arg);
                    match (arg.split_once('='), glued) {
                        (_, Some(path)) => path,
                        (Some((_, value)), None) => value,
                        (None, None) => continue,
                    }
                } else {
                    arg.as_str()
                };
                if value.is_empty() {
                    continue;
                }
                if is_magic_path(value, &base) {
                    unsafe_args = true;
                    break 'outer;
                }
                if is_git && (operands_only || !arg.starts_with('-')) {
                    // `git diff /var/empty .` is `--no-index` without the
                    // flag, and `HEAD:.env` reads a committed secret.
                    let outside = {
                        let path = absolute(value, &base);
                        path.exists()
                            && canonicalize_lenient(&path)
                                .is_none_or(|real| !real.starts_with(&repo_root))
                    };
                    let committed = value.match_indices(':').any(|(at, _)| {
                        let rest = &value[at + 1..];
                        !rest.is_empty()
                            && [&repo_root, &base].into_iter().any(|dir| {
                                let path = absolute(rest, dir);
                                self.path_reaches_sensitive(globs, &path)
                            })
                    });
                    if outside || committed {
                        unsafe_args = true;
                        break 'outer;
                    }
                }
                if command.has_glob && value.contains(['*', '?', '[']) {
                    // A bare pattern in the directory matches only its
                    // entries, never a dotfile. Anything else is unknown.
                    let bare = !value.contains('/') && !value.starts_with(['.', '~']);
                    let clear = bare
                        && std::fs::read_dir(&base).map_or(true, |entries| {
                            entries.flatten().all(|entry| {
                                entry.file_name().to_string_lossy().starts_with('.')
                                    || !self.path_reaches_sensitive(globs, &entry.path())
                                        && canonicalize_lenient(&entry.path()).is_some_and(|real| {
                                            !self.path_reaches_sensitive(globs, &real)
                                        })
                            })
                        });
                    if !clear {
                        unsafe_args = true;
                        break 'outer;
                    }
                    continue;
                }
                if value.starts_with('~') && value != "~" && !value.starts_with("~/") {
                    unsafe_args = true;
                    break 'outer;
                }
                let path = absolute(value, &base);
                let Some(real) = canonicalize_lenient(&path) else {
                    unsafe_args = true;
                    break 'outer;
                };
                if [path.as_path(), real.as_path()]
                    .into_iter()
                    .any(|p| self.path_reaches_sensitive(globs, p))
                {
                    unsafe_args = true;
                    break 'outer;
                }
            }
        }
        if unsafe_args {
            req.tags.retain(|tag| tag != EFFECT_READ_ONLY_TAG);
        }
    }

    /// Whether a command that walks directories on its own (`grep -r`, `rg`,
    /// `find`) would read something sensitive, or follows symlinks into trees
    /// nobody looked at.
    fn recursive_read_reaches_sensitive(
        &self,
        command: &crate::permissions::request::PlainCommand,
        base: &Path,
        globs: &crate::permissions::ReadDeny,
    ) -> bool {
        use crate::permissions::recursive_read::{recursion, walk_meets};
        let Some(walk) = recursion(command, base) else {
            return false;
        };
        let sensitive = |path: &Path| self.path_reaches_sensitive(globs, path);
        walk.follows
            || walk.roots.iter().any(|root| {
                let real = canonicalize_lenient(root);
                sensitive(root)
                    || real.as_deref().is_none_or(|real| {
                        sensitive(real) || walk_meets(real, walk.skips_hidden, &sensitive)
                    })
            })
    }

    /// Whether `path` is denied, inside a harness directory, or an ancestor
    /// of one or of an absolute deny glob's fixed prefix.
    fn path_reaches_sensitive(&self, deny: &crate::permissions::ReadDeny, path: &Path) -> bool {
        deny.is_denied(path)
            || deny.is_ancestor_of_denied(path)
            || self
                .harness_dirs
                .iter()
                .any(|dir| path.starts_with(dir) || dir.starts_with(path))
    }

    /// Whether an answer given on a card may replace `decision`: never a
    /// deny (deny beats allow, wherever each comes from), never what a rule
    /// of the config decided, and never a checkpoint's ask.
    pub fn card_answer_may_settle(&self, decision: &PermissionDecision) -> bool {
        decision.effect != PermissionEffect::Deny
            && !decision.from_config
            && self.registry.lock().is_ok_and(|registry| {
                !decision
                    .matched_rules
                    .iter()
                    .any(|id| registry.is_checkpoint(id))
            })
    }

    /// The checkpoint rule among those that decided `decision`, if any.
    pub fn checkpoint_of(&self, decision: &PermissionDecision) -> Option<String> {
        let registry = self.registry.lock().ok()?;
        decision
            .matched_rules
            .iter()
            .find(|id| registry.is_checkpoint(id))
            .cloned()
    }

    /// Auto grants settle only unmatched default asks. Other modes retain
    /// their established owner-grant precedence; directory scope is separate.
    /// No grant beats a deny, a checkpoint or a decision of a rule the config
    /// wrote.
    pub fn evaluate(&self, mut req: PermissionRequest, mode: &str) -> Result<PermissionDecision> {
        let mut decision = self.evaluate_mode(&mut req, mode)?;
        if self.card_answer_may_settle(&decision)
            && (self.auto_review_config(mode).is_none()
                || (decision.effect == PermissionEffect::Ask && decision.matched_rules.is_empty()))
            && let Some(standing) = self.standing_tool_allow(&req, mode)?
        {
            decision = standing;
        }
        Ok(decision)
    }

    /// Evaluate the policy while retaining the classified request so the
    /// gate can first honor a tool-declared default before considering a
    /// grant.
    ///
    /// The overlay (rules the config files wrote with `rb.permissions.allow`,
    /// `ask` and `deny`) holds in every mode. Deny beats ask beats allow
    /// across it and the mode, whose rules and default are combined first:
    ///
    /// 1. a deny of the overlay;
    /// 2. the mode's deny, by a rule or by its default;
    /// 3. an ask of the overlay;
    /// 4. a directory the user opened on a card, in a mode that takes card
    ///    answers, for the path-scope request alone;
    /// 5. an allow of the overlay, which settles only a soft ask of the mode
    ///    ([`PermissionRegistry::is_soft_ask`]), never a checkpoint or an ask
    ///    the user or a project added, and never a write under `.git` or
    ///    `.rustbucket`;
    /// 6. the mode's decision.
    pub(crate) fn evaluate_mode(
        &self,
        req: &mut PermissionRequest,
        mode: &str,
    ) -> Result<PermissionDecision> {
        let registry = self
            .registry
            .lock()
            .map_err(|_| anyhow!("permission registry mutex poisoned"))?;
        registry.classify(req);
        let globs = registry.read_deny();
        self.drop_read_only_on_sensitive_args(req, &globs);

        let config = registry.evaluate_config(req);
        let takes_answers = registry.mode(mode)?.standing_allows;
        let (default_effect, decisions) = registry.evaluate_rules(req, mode)?;
        let decided = combine_rule_decisions(&decisions, default_effect);
        let of_config = |effect: PermissionEffect| {
            let matched: Vec<_> = config
                .iter()
                .filter(|decision| decision.effect == effect)
                .cloned()
                .collect();
            (!matched.is_empty()).then(|| PermissionDecision {
                from_config: true,
                ..combine_rule_decisions(&matched, effect)
            })
        };
        if let Some(deny) = of_config(PermissionEffect::Deny) {
            return Ok(deny);
        }
        if decided.effect == PermissionEffect::Deny {
            return Ok(decided);
        }
        if let Some(ask) = of_config(PermissionEffect::Ask) {
            return Ok(ask);
        }
        if decided.effect != PermissionEffect::Ask {
            return Ok(decided);
        }

        // A directory approval settles only the synthetic path-scope request.
        // It cannot authorize the underlying tool call.
        let every_write_asks = writes_where_every_write_asks(req);
        if takes_answers && !every_write_asks {
            let session_rules = self
                .session_rules
                .lock()
                .map_err(|_| anyhow!("session rules mutex poisoned"))?;
            if let Some((_, rule)) = session_rules.iter().find(|(_, rule)| {
                rule.matcher.is_directory_allow()
                    && rule.enabled
                    && standing_rule_matches(rule, req)
            }) {
                return Ok(standing_decision(rule));
            }
        }

        if !every_write_asks
            && registry.is_soft_ask(&decided.matched_rules)
            && let Some(allow) = of_config(PermissionEffect::Allow)
        {
            return Ok(allow);
        }
        Ok(decided)
    }

    /// A user-approved tool grant, if the mode accepts it and the request
    /// matches. Auto callers first honor explicit policy and tool defaults.
    pub(crate) fn standing_tool_allow(
        &self,
        req: &PermissionRequest,
        mode: &str,
    ) -> Result<Option<PermissionDecision>> {
        if writes_where_every_write_asks(req) {
            return Ok(None);
        }
        let registry = self
            .registry
            .lock()
            .map_err(|_| anyhow!("permission registry mutex poisoned"))?;
        if !registry.mode(mode).is_ok_and(|m| m.standing_allows) {
            return Ok(None);
        }
        let session_rules = self
            .session_rules
            .lock()
            .map_err(|_| anyhow!("session rules mutex poisoned"))?;
        Ok(session_rules
            .iter()
            .map(|(_, rule)| rule)
            .find(|rule| {
                !rule.matcher.is_directory_allow()
                    && rule.enabled
                    && standing_rule_matches(rule, req)
            })
            .map(standing_decision))
    }

    pub fn list_modes(&self) -> Result<Vec<PermissionMode>> {
        let registry = self
            .registry
            .lock()
            .map_err(|_| anyhow!("permission registry mutex poisoned"))?;
        Ok(registry.modes_vec())
    }

    /// Whether git may run the programs a repository's own config names in
    /// `mode`'s shell calls. True for a mode that does not exist.
    pub fn mode_runs_repo_programs(&self, mode: &str) -> bool {
        self.registry
            .lock()
            .ok()
            .and_then(|r| r.mode(mode).ok().map(|m| m.repo_programs))
            .unwrap_or(true)
    }

    /// Whether processes started in `mode` inherit the daemon's environment,
    /// minus the names that look like secrets. False for a mode that does not
    /// exist, so an unknown mode gets the strict allowlist.
    pub fn mode_inherits_env(&self, mode: &str) -> bool {
        self.registry
            .lock()
            .ok()
            .and_then(|r| r.mode(mode).ok().map(|m| m.inherit_env))
            .unwrap_or(false)
    }

    /// Whether `mode` is registered and starts only with a launch.
    pub fn mode_is_launch_only(&self, mode: &str) -> bool {
        self.registry
            .lock()
            .ok()
            .and_then(|r| r.mode(mode).ok().map(|m| m.launch_only))
            .unwrap_or(false)
    }

    /// Configured reviewer for this mode, if any. Unknown modes fail closed.
    pub fn auto_review_config(&self, mode: &str) -> Option<AutoReviewConfig> {
        self.registry
            .lock()
            .ok()?
            .mode(mode)
            .ok()?
            .auto_review
            .clone()
    }

    /// What the reviewer of `mode` lacks before the mode may run: `provider`,
    /// `model`, or both. Empty for a mode with no reviewer, or one that names
    /// both. Nothing picks a reviewer the user did not name, so a mode that
    /// lacks one does not run.
    pub fn reviewer_missing(&self, mode: &str) -> Vec<&'static str> {
        let Some(config) = self.auto_review_config(mode) else {
            return Vec::new();
        };
        let mut missing = Vec::new();
        if config.provider.is_none() {
            missing.push("provider");
        }
        if config.model.is_none() {
            missing.push("model");
        }
        missing
    }

    /// The label a mode shows (`Auto`), or its name when it has none.
    pub fn mode_label(&self, mode: &str) -> String {
        self.registry
            .lock()
            .ok()
            .and_then(|r| r.mode(mode).ok().map(|m| m.label.clone()))
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| mode.to_string())
    }

    /// The mode's `decide` function, when a script gave one.
    pub fn mode_decider(
        &self,
        mode: &str,
    ) -> Option<std::sync::Arc<dyn crate::permissions::registry::ModeDecider>> {
        self.registry.lock().ok()?.decider(mode)
    }

    /// Whether a tool's declared default decides a call no rule matched in
    /// `mode`. Not in the fallback mode, which asks before every action.
    pub fn honors_tool_defaults(&self, mode: &str) -> bool {
        self.registry
            .lock()
            .ok()
            .and_then(|registry| registry.mode(mode).ok().map(|m| m.honor_tool_defaults))
            .unwrap_or(true)
    }

    pub fn has_mode(&self, name: &str) -> bool {
        self.registry
            .lock()
            .map(|r| r.mode(name).is_ok())
            .unwrap_or(false)
    }

    /// Add a standing allow from an approval card; mode policy decides its
    /// precedence.
    pub fn add_standing(&self, source: AllowSource, rule: PermissionRule) {
        if let Ok(mut rules) = self.session_rules.lock() {
            rules.push((source, rule));
        }
    }

    /// Add an answer "for this session".
    pub fn add_session_rule(&self, rule: PermissionRule) {
        self.add_standing(AllowSource::Session, rule);
    }

    /// Drop the standing allow `id`. Returns it and its source when there
    /// was one.
    pub fn remove_standing(&self, id: &str) -> Option<(AllowSource, PermissionRule)> {
        let mut rules = self.session_rules.lock().ok()?;
        let index = rules.iter().position(|(_, rule)| rule.id == id)?;
        Some(rules.remove(index))
    }

    /// The registry this engine judges with.
    pub fn registry(&self) -> &Arc<Mutex<PermissionRegistry>> {
        &self.registry
    }

    /// Synthesize an Allow rule from a tool invocation. For the shell tool
    /// `grant` says how broad the rule is: the exact approved line, the
    /// pattern the arity table reads off it, or every plain command of its
    /// program. A breadth the table cannot vouch for (a command list, a line
    /// with expansions) falls back to the exact line. For `web_fetch` the
    /// rule covers the approved host. For `write_file` and `edit_file` it
    /// covers writes in the directory of the approved path, resolved against
    /// `cwd`. For other tools, matches by tool name only.
    pub fn synthesize_allow_rule(
        tool_name: &ToolName,
        args: &serde_json::Value,
        cwd: &Path,
        source: AllowSource,
        grant: GrantBreadth,
    ) -> PermissionRule {
        let matcher = match tool_name {
            ToolName::Shell => {
                if let Some(cmd_str) = args.get(FIELD_COMMAND).and_then(|v| v.as_str()) {
                    let facts = analyze_shell_command(cmd_str);
                    let command = match (grant, arity::pattern_of(&facts)) {
                        (GrantBreadth::Prefix, Some(pattern)) if pattern.vouched => {
                            build_pattern_matcher(&pattern)
                        }
                        (GrantBreadth::Program, Some(pattern)) => {
                            build_pattern_matcher(&pattern.program_only())
                        }
                        _ => build_command_matcher_from_facts(&facts),
                    };
                    RuleMatcher {
                        tool: Some(ToolName::Shell),
                        command: Some(command),
                        ..RuleMatcher::default()
                    }
                } else {
                    RuleMatcher {
                        tool: Some(ToolName::Shell),
                        ..RuleMatcher::default()
                    }
                }
            }
            // A fetch is approved for the host it asked for. An approval whose
            // URL has no host covers no host: the tool refuses such a call
            // anyway, and a tool-wide rule would open every domain.
            ToolName::WebFetch => RuleMatcher {
                tool: Some(ToolName::WebFetch),
                domain: Some(
                    args.get("url")
                        .and_then(|v| v.as_str())
                        .and_then(crate::web_fetch::request_host)
                        .unwrap_or_default(),
                ),
                ..RuleMatcher::default()
            },
            // A write is approved for the directory of the file it named. A
            // tool-wide rule would let the model write anywhere in the
            // workspace after one answer.
            ToolName::WriteFile | ToolName::EditFile => RuleMatcher {
                tool: Some(tool_name.clone()),
                path: Some(PathMatcher {
                    inside: approved_dir(args, cwd),
                    write: true,
                }),
                ..RuleMatcher::default()
            },
            // Non-shell (including future Other tools): match by tool identity only.
            other => RuleMatcher {
                tool: Some(other.clone()),
                ..RuleMatcher::default()
            },
        };

        PermissionRule {
            id: format!("{}{}", source.id_prefix(), uuid::Uuid::new_v4()),
            effect: PermissionEffect::Allow,
            matcher,
            reason: Some(format!("user-approved ({source:?})")),
            enabled: true,
        }
    }

    /// Present the very matcher enforcement synthesizes for an answer that
    /// names no breadth: the pattern the arity table reads off a shell
    /// command, the exact line when the table cannot vouch for it. `scope`
    /// contains only newly requested directories.
    pub fn approval_grants(
        tool_name: &ToolName,
        args: &serde_json::Value,
        cwd: &Path,
        tool_asked: bool,
        scope: &[ScopeNeed],
        standing: bool,
    ) -> Option<rb_schema::approval::ApprovalGrants> {
        use rb_schema::approval::{
            ApprovalDirectoryAccess, ApprovalDirectoryGrant, ApprovalGrants, ApprovalScope,
            ApprovalToolGrant,
        };
        let tool = tool_name.as_str().to_string();
        if tool == "exit_plan" {
            return None;
        }
        let grant = if tool_asked || scope.is_empty() {
            let matcher = Self::synthesize_allow_rule(
                tool_name,
                args,
                cwd,
                AllowSource::Session,
                GrantBreadth::Prefix,
            )
            .matcher;
            // A program the arity table does not know offers its exact line
            // and the whole program, with no words between.
            let program_only = (tool_name == &ToolName::Shell)
                .then(|| args.get(FIELD_COMMAND).and_then(|v| v.as_str()))
                .flatten()
                .and_then(|cmd| arity::pattern_of(&analyze_shell_command(cmd)))
                .filter(|pattern| !pattern.vouched);
            Some(if let Some(pattern) = program_only {
                ApprovalToolGrant::CommandPrefix {
                    tool,
                    program: pattern.program,
                    args: Vec::new(),
                }
            } else if let Some(command) = matcher.command {
                if let Some(command) = command.raw {
                    ApprovalToolGrant::ExactCommand { tool, command }
                } else {
                    ApprovalToolGrant::CommandPrefix {
                        tool,
                        program: command.program.unwrap_or_default(),
                        args: command.args,
                    }
                }
            } else if let Some(host) = matcher.domain {
                ApprovalToolGrant::Host { tool, host }
            } else if let Some(path) = matcher.path {
                ApprovalToolGrant::WriteDirectory {
                    tool,
                    directory: path.inside,
                }
            } else {
                ApprovalToolGrant::WholeTool { tool }
            })
        } else {
            None
        };
        Some(ApprovalGrants {
            tool: grant,
            directories: scope
                .iter()
                .map(|need| ApprovalDirectoryGrant {
                    directory: need.dir.clone(),
                    access: match need.access {
                        PathAccess::Read => ApprovalDirectoryAccess::Read,
                        PathAccess::Write => ApprovalDirectoryAccess::ReadWrite,
                    },
                })
                .collect(),
            // "For this project" needs a project: a session with no working
            // directory has none, and its answer would hold nowhere.
            standing_scopes: if !standing {
                // A rule of the config or a checkpoint asked: no answer for
                // later settles it, so the card offers none.
                Vec::new()
            } else if cwd.is_absolute() {
                vec![ApprovalScope::Session, ApprovalScope::Project]
            } else {
                vec![ApprovalScope::Session]
            },
        })
    }

    /// Synthesize the standing allow for one directory a file tool reached
    /// outside the workspace. It matches path-scope requests inside that
    /// directory and nothing else. A read need yields a read rule, so
    /// approving a read never lets the model write there.
    pub fn synthesize_scope_allow(need: &ScopeNeed, source: AllowSource) -> PermissionRule {
        let matcher = RuleMatcher {
            tool: Some(ToolName::from_str(PATH_SCOPE_TOOL)),
            path: Some(PathMatcher {
                inside: need.dir.clone(),
                write: need.access == PathAccess::Write,
            }),
            ..RuleMatcher::default()
        };
        PermissionRule {
            id: format!("{}{}", source.id_prefix(), uuid::Uuid::new_v4()),
            effect: PermissionEffect::Allow,
            matcher,
            reason: Some(format!("user-approved ({source:?})")),
            enabled: true,
        }
    }

    /// Every standing allow, with where it came from, in the order they
    /// were added.
    pub fn list_standing_allows(&self) -> Vec<(AllowSource, PermissionRule)> {
        match self.session_rules.lock() {
            Ok(rules) => rules.clone(),
            Err(_) => Vec::new(),
        }
    }
}

/// Build the matcher for a standing approval of one shell command.
///
/// The user approved a specific command line, so the rule matches that text
/// exactly (`raw`). Anything looser turns one approval into a grant for
/// commands the user never saw: a program-only rule for `cd x && make` would
/// allow every later line that starts with `cd`. `program` and `args` are
/// kept so the rule can be listed, and so a build that predates `raw` reads
/// it as the strictest thing it understands.
fn build_command_matcher_from_facts(facts: &CommandFacts) -> CommandMatcher {
    CommandMatcher {
        program: facts.program.clone(),
        args: facts.args.clone(),
        allow_extra_args: false,
        raw: Some(facts.raw.trim().to_string()),
        ..CommandMatcher::default()
    }
}

/// Build the matcher for a standing approval at a breadth wider than the
/// exact line: the program (and the subcommand words of
/// [`arity::prefix_words`], when the pattern carries them) with any further
/// arguments, on one plain command only — a pipe, a redirect or a subshell
/// disqualifies the line, so `cargo nextest run; rm x` never rides in on an
/// approval of `cargo nextest run -p a`.
fn build_pattern_matcher(pattern: &arity::CommandPattern) -> CommandMatcher {
    CommandMatcher {
        program: Some(pattern.program.clone()),
        args: pattern.args.clone(),
        allow_extra_args: true,
        no_pipe: true,
        no_redirect: true,
        no_subshell: true,
        plain: true,
        ..CommandMatcher::default()
    }
}

/// The directory of the path a write tool was approved for, resolved the way
/// the request resolves it. Empty, so the rule covers nothing, when the call
/// named no path.
fn approved_dir(args: &serde_json::Value, cwd: &Path) -> PathBuf {
    let Some(raw) = args.get("path").and_then(|v| v.as_str()) else {
        return PathBuf::new();
    };
    let path = absolute(raw, cwd);
    let path = canonicalize_lenient(&path).unwrap_or(path);
    path.parent().map(Path::to_path_buf).unwrap_or(path)
}

/// Whether the request writes a path with a `.git` or `.rustbucket` component, as
/// typed or as resolved.
fn writes_where_every_write_asks(req: &PermissionRequest) -> bool {
    let protected = |path: &Path| {
        path.components().any(|component| {
            matches!(component, Component::Normal(name)
                if ASK_EVERY_WRITE.iter().any(|dir| name == *dir))
        })
    };
    req.resources.iter().any(|resource| {
        resource.kind == ResourceKind::Path
            && resource.access != ResourceAccess::Read
            && (protected(Path::new(&resource.raw))
                || resource.canonical.as_deref().is_some_and(protected))
    })
}

fn standing_decision(rule: &PermissionRule) -> PermissionDecision {
    PermissionDecision {
        effect: PermissionEffect::Allow,
        reason: Some(format!("allowed by {} rule", rule.id)),
        matched_rules: vec![rule.id.clone()],
        from_config: false,
    }
}

/// Whether a standing allow rule covers this request.
///
/// Rules written before approvals pinned the command text carry only a
/// program and its arguments, and matched by prefix: an approval of bare
/// `ls`, or of any compound line, covered every command starting with that
/// program. Such a rule now holds only for the one command it can describe
/// exactly: a simple command with the same program and the same arguments.
/// A pattern grant (`plain`) says what it covers itself — one plain command
/// of the program and its subcommand words, further arguments allowed — so
/// it needs no tightening.
fn standing_rule_matches(rule: &PermissionRule, req: &PermissionRequest) -> bool {
    if !rule.matcher.matches(req) {
        return false;
    }
    // A write to a path needs a rule that names where. A tool-wide rule,
    // as earlier builds persisted for write tools, covers none.
    let writes_a_path = req.resources.iter().any(|resource| {
        resource.kind == ResourceKind::Path && resource.access == ResourceAccess::Write
    });
    if writes_a_path && rule.matcher.path.is_none() {
        return false;
    }
    match (&rule.matcher.command, &req.command) {
        (Some(matcher), Some(command)) if matcher.raw.is_none() && !matcher.plain => {
            command.parse_state == ShellParseState::Simple && command.args == matcher.args
        }
        _ => true,
    }
}

/// The path glued to a short option (`-f/etc/x`, `-rf~/y`): the rest of the
/// word from the first `/`, `~` or `.` that follows the option letters.
fn glued_path(arg: &str) -> Option<&str> {
    let body = arg.strip_prefix('-')?;
    let at = body.find(['/', '~', '.'])?;
    Some(&body[at..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::PermissionEffect;
    use crate::permissions::request::{CwdFacts, PermissionCategory, PermissionRequest};
    use crate::permissions::tool_name::ToolName;
    use std::path::PathBuf;

    #[test]
    fn approval_grants_project_enforcement_and_only_new_scope() {
        use rb_schema::approval::{ApprovalDirectoryAccess, ApprovalToolGrant};
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));
        let project = |name: &str, args, asked, scope: &[ScopeNeed]| {
            PermissionEngine::approval_grants(
                &ToolName::from_str(name),
                &args,
                cwd,
                asked,
                scope,
                true,
            )
        };
        let shell = project(
            "shell",
            serde_json::json!({"command":"  echo one && echo two  "}),
            true,
            &[],
        )
        .unwrap();
        assert_eq!(
            shell.tool,
            Some(ApprovalToolGrant::ExactCommand {
                tool: "shell".into(),
                command: "echo one && echo two".into(),
            })
        );
        assert_eq!(
            project(
                "web_fetch",
                serde_json::json!({"url":"https://example.com/a"}),
                true,
                &[]
            )
            .unwrap()
            .tool,
            Some(ApprovalToolGrant::Host {
                tool: "web_fetch".into(),
                host: "example.com".into()
            })
        );
        assert_eq!(
            project(
                "write_file",
                serde_json::json!({"path":"Cargo.toml"}),
                true,
                &[]
            )
            .unwrap()
            .tool,
            Some(ApprovalToolGrant::WriteDirectory {
                tool: "write_file".into(),
                directory: cwd.canonicalize().unwrap()
            })
        );
        assert_eq!(
            project("custom", serde_json::json!({}), true, &[])
                .unwrap()
                .tool,
            Some(ApprovalToolGrant::WholeTool {
                tool: "custom".into()
            })
        );
        let needs = [ScopeNeed {
            dir: cwd.into(),
            access: PathAccess::Write,
            path: "file".into(),
        }];
        let directory_only = project("write_file", serde_json::json!({}), false, &needs).unwrap();
        assert!(directory_only.tool.is_none());
        assert_eq!(directory_only.directories.len(), 1);
        assert_eq!(
            directory_only.directories[0].access,
            ApprovalDirectoryAccess::ReadWrite
        );
        assert!(
            project("write_file", serde_json::json!({}), true, &needs)
                .unwrap()
                .tool
                .is_some()
        );
        assert!(project("exit_plan", serde_json::json!({}), true, &[]).is_none());
    }

    /// An engine over a registry built in Rust: one mode, `regular`, with
    /// no rules, where every call asks. Enough to test what the engine adds
    /// on top of a mode: session rules and their matching.
    fn shell_asks_engine() -> PermissionEngine {
        let mut registry = PermissionRegistry::default();
        registry.register_mode(PermissionMode {
            name: "regular".to_string(),
            label: "Regular".to_string(),
            description: None,
            default_effect: PermissionEffect::Ask,
            rule_ids: Vec::new(),
            standing_allows: true,
            repo_programs: true,
            auto_review: None,
            honor_tool_defaults: true,
            launch_only: false,
            inherit_env: false,
        });
        PermissionEngine::new(Arc::new(Mutex::new(registry)))
    }

    fn shell_request(mode: &str) -> PermissionRequest {
        PermissionRequest {
            session_id: "s1".to_string(),
            mode: mode.to_string(),
            tool: ToolName::Shell,
            category: PermissionCategory::Execute,
            cwd: CwdFacts {
                raw: PathBuf::from("/tmp/project"),
                canonical: PathBuf::from("/tmp/project"),
                inside_workspace: true,
            },
            command: None,
            resources: Vec::new(),
            tags: vec!["tool.shell".to_string(), "category.execute".to_string()],
            reroot: None,
        }
    }

    /// A request of a write tool for `path`, built from the real descriptor
    /// against `cwd`.
    fn write_request(tool: &ToolName, path: &str, cwd: &std::path::Path) -> PermissionRequest {
        use crate::Tool;
        use crate::edit_file::EditFileTool;
        use crate::permissions::request::build_permission_request;
        use crate::write_file::WriteFileTool;

        let args = serde_json::json!({ "path": path, "content": "x" });
        let descriptor = match tool {
            ToolName::WriteFile => WriteFileTool::default().descriptor().clone(),
            _ => EditFileTool::default().descriptor().clone(),
        };
        build_permission_request(
            "s1",
            "regular",
            &descriptor,
            &args,
            cwd,
            &crate::scope::ScopeRoots::new(cwd, &[], None),
        )
        .expect("build_permission_request")
    }

    /// Names from the registry's list are protected; the harness's files
    /// are not matched by name.
    #[test]
    fn the_listed_names_are_protected_config() {
        let dir = tempfile::tempdir().unwrap();
        let engine = shell_asks_engine();
        for name in ["package.json", ".env", "AGENTS.md", ".cargo/config.toml"] {
            let request = write_request(&ToolName::WriteFile, name, dir.path());
            assert!(engine.writes_protected_config(&request), "{name}");
        }
        for name in [
            "state.json",
            "secrets.json",
            "config.json",
            "auth.json",
            "credentials.json.bad",
            "notes.json",
        ] {
            let request = write_request(&ToolName::WriteFile, name, dir.path());
            assert!(!engine.writes_protected_config(&request), "{name}");
        }
    }

    /// Build entry points and ignore files of more ecosystems, and the
    /// ignore files rg and fd read, are protected.
    #[test]
    fn more_build_files_and_ignore_files_are_protected_config() {
        let dir = tempfile::tempdir().unwrap();
        let engine = shell_asks_engine();
        for name in [
            "flake.nix",
            "shell.nix",
            "default.nix",
            "Taskfile.yml",
            "Taskfile.yaml",
            "pom.xml",
            "build.gradle",
            "build.gradle.kts",
            "settings.gradle.kts",
            "gradlew",
            "vite.config.ts",
            "x/webpack.config.js",
            "a.config.mjs",
            "a.config.cjs",
            "deno.json",
            "deno.jsonc",
            "composer.json",
            "Dockerfile",
            "Dockerfile.dev",
            "docker-compose.yml",
            "docker-compose.yaml",
            "compose.yml",
            ".vscode/tasks.json",
            ".ignore",
            ".rgignore",
            ".gitignore",
            "sub/.fdignore",
        ] {
            let request = write_request(&ToolName::WriteFile, name, dir.path());
            assert!(engine.writes_protected_config(&request), "{name}");
        }
    }

    /// `diff` of a directory compares the files of the same name on both
    /// sides, and so reads a `.env` it was never named.
    #[test]
    fn diff_of_a_directory_is_a_walk() {
        use crate::permissions::recursive_read::recursion;
        use crate::permissions::request::PlainCommand;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        let command = PlainCommand {
            program: "diff".into(),
            args: vec!["a.txt".into(), "src".into()],
            has_glob: false,
        };
        let walk = recursion(&command, dir.path()).expect("diff walks a directory");
        assert_eq!(walk.roots, vec![dir.path().join("src")]);
        assert!(!walk.skips_hidden);
    }

    /// A tier-0 write of a build or test entry point would make the next
    /// reviewed `pytest` or `cargo build` run unreviewed code: it asks.
    #[test]
    fn build_and_test_entry_points_are_protected_config() {
        let dir = tempfile::tempdir().unwrap();
        let engine = shell_asks_engine();
        for name in [
            "build.rs",
            "crates/x/build.rs",
            "conftest.py",
            "tests/conftest.py",
            "Makefile",
            "makefile",
            "GNUmakefile",
            "justfile",
            "Justfile",
            "pyproject.toml",
            "setup.py",
            "setup.cfg",
            "tox.ini",
            "noxfile.py",
            ".envrc",
            ".gitattributes",
            ".pre-commit-config.yaml",
            ".github/workflows/ci.yml",
        ] {
            for tool in [ToolName::WriteFile, ToolName::EditFile] {
                let request = write_request(&tool, name, dir.path());
                assert!(engine.writes_protected_config(&request), "{name}");
            }
        }
    }

    /// The package manifests and toolchain pins a build reads as
    /// configuration, in any casing and in any directory, so a tier-0
    /// rewrite of one cannot arm the next build or shell.
    #[test]
    fn package_entry_points_and_toolchain_pins_are_protected_config() {
        let dir = tempfile::tempdir().unwrap();
        let engine = shell_asks_engine();
        for name in [
            "Cargo.toml",
            "crates/x/Cargo.toml",
            "cargo.toml",
            ".npmrc",
            "project/.npmrc",
            ".yarnrc",
            ".yarnrc.yml",
            "pytest.ini",
            "tools/pytest.ini",
            "site-packages/sitecustomize.pth",
            ".venv/lib/python3.12/site-packages/evil.pth",
            "mise.toml",
            ".mise.toml",
            ".tool-versions",
            ".justfile",
            "JUSTFILE",
            "src/rules.mk",
            "CMakeLists.txt",
            "cmakelists.txt",
            "sub/dir/CMakeLists.txt",
            "toolchain.cmake",
            "meson.build",
            "BUILD",
            "nested/BUILD",
            "BUILD.bazel",
            "WORKSPACE",
            "Gemfile",
            "Rakefile",
            ".bashrc",
            "home/.zshrc",
            ".profile",
        ] {
            for tool in [ToolName::WriteFile, ToolName::EditFile] {
                let request = write_request(&tool, name, dir.path());
                assert!(engine.writes_protected_config(&request), "{name}");
            }
        }
        for name in [
            "notes.txt",
            "src/main.rs",
            "Cargo.toml.bak",
            "mycargo.toml",
            "evil.path",
            "rules.mk2",
            "cmakelists.txtx",
            "state",
        ] {
            let request = write_request(&ToolName::WriteFile, name, dir.path());
            assert!(!engine.writes_protected_config(&request), "{name}");
        }
    }

    /// A name of the user's own list matches case-insensitively and with
    /// simple globs, exactly as the shipped names do.
    #[test]
    fn a_configured_protected_name_matches_like_the_shipped_ones() {
        let dir = tempfile::tempdir().unwrap();
        let engine = shell_asks_engine();
        engine
            .registry
            .lock()
            .unwrap()
            .set_protected(vec!["Vault.Secret".into(), "cred-*.key".into()]);
        for name in [
            "vault.secret",
            "VAULT.SECRET",
            "cred-live.key",
            "a/cred-x.key",
        ] {
            let request = write_request(&ToolName::WriteFile, name, dir.path());
            assert!(engine.writes_protected_config(&request), "{name}");
        }
        for name in ["vault.secretx", "cred.key", "cred-live.keyring"] {
            let request = write_request(&ToolName::WriteFile, name, dir.path());
            assert!(!engine.writes_protected_config(&request), "{name}");
        }
    }

    fn allows(engine: &PermissionEngine, request: PermissionRequest) -> bool {
        engine.evaluate(request, "regular").expect("eval").effect == PermissionEffect::Allow
    }

    /// "Always allow" on one write covers the directory of the file it
    /// approved, and nothing above or beside it.
    #[test]
    fn an_always_allow_for_a_write_covers_the_directory_of_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join("src/deep")).unwrap();
        std::fs::create_dir_all(cwd.join("docs")).unwrap();
        for tool in [ToolName::WriteFile, ToolName::EditFile] {
            let engine = shell_asks_engine();
            engine.add_session_rule(PermissionEngine::synthesize_allow_rule(
                &tool,
                &serde_json::json!({ "path": "src/a.rs" }),
                cwd,
                AllowSource::Session,
                GrantBreadth::Exact,
            ));
            assert!(allows(&engine, write_request(&tool, "src/b.rs", cwd)));
            assert!(allows(&engine, write_request(&tool, "src/deep/c.rs", cwd)));
            assert!(allows(&engine, write_request(&tool, "src/new/d.rs", cwd)));
            assert!(!allows(&engine, write_request(&tool, "docs/e.md", cwd)));
            assert!(!allows(&engine, write_request(&tool, "f.rs", cwd)));
            assert!(!allows(
                &engine,
                write_request(&tool, "src/../docs/e.md", cwd)
            ));
            let other = if tool == ToolName::WriteFile {
                ToolName::EditFile
            } else {
                ToolName::WriteFile
            };
            assert!(!allows(&engine, write_request(&other, "src/b.rs", cwd)));
        }
    }

    /// A write under `.git` (whose config runs `core.fsmonitor` on the next
    /// `git status`) or `.rustbucket` always asks, even after an always-allow for
    /// the workspace root, and however the path reaches it.
    #[test]
    fn a_write_under_git_or_rb_always_asks() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
        std::fs::create_dir_all(cwd.join(".rustbucket")).unwrap();
        std::fs::create_dir_all(cwd.join("sub/.git")).unwrap();
        std::os::unix::fs::symlink(cwd.join(".git"), cwd.join("innocent")).unwrap();
        let engine = shell_asks_engine();
        engine.add_session_rule(PermissionEngine::synthesize_allow_rule(
            &ToolName::WriteFile,
            &serde_json::json!({ "path": "README.md" }),
            cwd,
            AllowSource::Session,
            GrantBreadth::Exact,
        ));
        let tool = ToolName::WriteFile;
        assert!(allows(&engine, write_request(&tool, "notes.md", cwd)));
        for path in [
            ".git/config",
            ".git/hooks/pre-commit",
            "sub/.git/config",
            ".rustbucket/init.lua",
            "innocent/config",
            "src/../.git/config",
        ] {
            assert!(!allows(&engine, write_request(&tool, path, cwd)), "{path}");
        }
    }

    /// A tool-wide allow for a write tool, as earlier builds persisted it,
    /// covers no write.
    #[test]
    fn a_tool_wide_allow_for_a_write_tool_covers_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let engine = shell_asks_engine();
        engine.add_session_rule(PermissionRule {
            id: "persisted-allow-old".to_string(),
            effect: PermissionEffect::Allow,
            matcher: RuleMatcher {
                tool: Some(ToolName::WriteFile),
                ..RuleMatcher::default()
            },
            reason: None,
            enabled: true,
        });
        assert!(!allows(
            &engine,
            write_request(&ToolName::WriteFile, "a.rs", dir.path())
        ));
    }

    #[test]
    fn evaluate_with_unknown_mode_returns_err() {
        let engine = shell_asks_engine();
        let result = engine.evaluate(shell_request("ghost"), "ghost");
        assert!(result.is_err());
    }

    /// Build a shell PermissionRequest using the real ShellTool descriptor so
    /// the command field is populated via analyze_shell_command.
    fn shell_cmd_request(cmd: &str, mode: &str) -> PermissionRequest {
        use crate::Tool;
        use crate::permissions::request::build_permission_request;
        use crate::shell::ShellTool;
        use serde_json::json;

        let tool = ShellTool::new();
        let descriptor = tool.descriptor();
        let cwd = std::path::PathBuf::from("/tmp/project");
        let args = json!({ "command": cmd });
        build_permission_request(
            "test-session",
            mode,
            descriptor,
            &args,
            &cwd,
            &crate::scope::ScopeRoots::new(&cwd, &[], None),
        )
        .expect("build_permission_request")
    }

    /// An engine with one mode, `locked`, that asks by default and turns the
    /// standing allows off.
    fn locked_engine() -> PermissionEngine {
        let mut registry = PermissionRegistry::default();
        registry.register_mode(PermissionMode {
            name: "locked".to_string(),
            label: "Locked".to_string(),
            description: None,
            default_effect: PermissionEffect::Ask,
            rule_ids: Vec::new(),
            standing_allows: false,
            repo_programs: true,
            auto_review: None,
            honor_tool_defaults: true,
            launch_only: false,
            inherit_env: false,
        });
        PermissionEngine::new(Arc::new(Mutex::new(registry)))
    }

    #[test]
    fn a_mode_can_turn_the_standing_allows_off() {
        let engine = locked_engine();
        engine.add_session_rule(PermissionEngine::synthesize_allow_rule(
            &ToolName::Shell,
            &serde_json::json!({ "command": "cargo test" }),
            std::path::Path::new("/work"),
            AllowSource::Session,
            GrantBreadth::Exact,
        ));

        let decision = engine
            .evaluate(shell_cmd_request("cargo test", "locked"), "locked")
            .expect("eval");

        assert_eq!(
            decision.effect,
            PermissionEffect::Ask,
            "an allow given elsewhere does not apply here"
        );
    }

    /// A path-scope request for `/srv/data/x`, and an engine that holds a
    /// session answer opening `/srv/data`.
    fn directory_answer(engine: &PermissionEngine, mode: &str) -> PermissionRequest {
        use crate::permissions::request::{ResourceAccess, ResourceFacts, ResourceKind};
        engine.add_session_rule(PermissionEngine::synthesize_scope_allow(
            &ScopeNeed {
                dir: PathBuf::from("/srv/data"),
                access: PathAccess::Read,
                path: "/srv/data/x".to_string(),
            },
            AllowSource::Session,
        ));
        let mut request = shell_request(mode);
        request.tool = ToolName::from_str(PATH_SCOPE_TOOL);
        request.category = PermissionCategory::PathScope;
        request.tags = vec!["tool.path_scope".to_string()];
        request.resources = vec![ResourceFacts {
            kind: ResourceKind::Path,
            access: ResourceAccess::Read,
            raw: "/srv/data/x".to_string(),
            canonical: Some(PathBuf::from("/srv/data")),
            inside_workspace: false,
        }];
        request
    }

    #[test]
    fn a_directory_answer_settles_the_path_scope_ask_where_answers_count() {
        let engine = shell_asks_engine();
        let request = directory_answer(&engine, "regular");
        let decision = engine.evaluate(request, "regular").expect("eval");
        assert_eq!(decision.effect, PermissionEffect::Allow);
    }

    // Regression: a directory answer was judged before the mode, so it
    // opened a directory in a mode that takes no answers, and past a deny.
    #[test]
    fn a_directory_answer_is_no_answer_in_a_mode_without_standing_allows() {
        let engine = locked_engine();
        let request = directory_answer(&engine, "locked");
        let decision = engine.evaluate(request, "locked").expect("eval");
        assert_eq!(decision.effect, PermissionEffect::Ask);
    }

    #[test]
    fn a_directory_answer_never_beats_a_deny_of_the_mode() {
        let mut registry = PermissionRegistry::default();
        registry.register_rule(PermissionRule {
            id: "deny-scope".into(),
            effect: PermissionEffect::Deny,
            matcher: RuleMatcher {
                tool: Some(ToolName::from_str(PATH_SCOPE_TOOL)),
                ..RuleMatcher::default()
            },
            reason: Some("no reaching out".into()),
            enabled: true,
        });
        registry.register_mode(PermissionMode {
            name: "regular".into(),
            label: "Regular".into(),
            description: None,
            default_effect: PermissionEffect::Ask,
            rule_ids: vec!["deny-scope".into()],
            standing_allows: true,
            repo_programs: true,
            auto_review: None,
            honor_tool_defaults: true,
            launch_only: false,
            inherit_env: false,
        });
        let engine = PermissionEngine::new(Arc::new(Mutex::new(registry)));
        let request = directory_answer(&engine, "regular");
        let decision = engine.evaluate(request, "regular").expect("eval");
        assert_eq!(decision.effect, PermissionEffect::Deny);
    }

    // ── session rule injection ──────────────────────────────────────────

    #[test]
    fn session_allow_rule_overrides_mode_ask() {
        let engine = shell_asks_engine();

        // In "regular" mode, shell asks. Inject a session Allow rule for
        // `cargo test` and verify it short-circuits to Allow.
        let rule = PermissionEngine::synthesize_allow_rule(
            &ToolName::Shell,
            &serde_json::json!({ "command": "cargo test" }),
            std::path::Path::new("/work"),
            AllowSource::Session,
            GrantBreadth::Exact,
        );
        engine.add_session_rule(rule);

        let req = shell_cmd_request("cargo test", "regular");
        let decision = engine.evaluate(req, "regular").expect("eval");
        assert_eq!(
            decision.effect,
            PermissionEffect::Allow,
            "session Allow rule should override mode's Ask"
        );
    }

    #[test]
    fn session_allow_rule_does_not_match_extra_trailing_args() {
        // Regression: approving `make -n` must NOT silently allow
        // `make -n install`. The extra arg is a different action and must
        // re-prompt.
        let engine = shell_asks_engine();

        let rule = PermissionEngine::synthesize_allow_rule(
            &ToolName::Shell,
            &serde_json::json!({ "command": "make -n" }),
            std::path::Path::new("/work"),
            AllowSource::Session,
            GrantBreadth::Exact,
        );
        engine.add_session_rule(rule);

        // Exact match still allowed.
        let same = engine
            .evaluate(shell_cmd_request("make -n", "regular"), "regular")
            .expect("eval");
        assert_eq!(same.effect, PermissionEffect::Allow);

        // Extra trailing arg must NOT short-circuit to Allow via the session
        // rule (it falls through to the mode's normal decision).
        let extra = engine
            .evaluate(shell_cmd_request("make -n install", "regular"), "regular")
            .expect("eval");
        assert_ne!(
            extra.effect,
            PermissionEffect::Allow,
            "`make -n install` must re-prompt; a session allow for `make -n` must not cover it"
        );
    }

    #[test]
    fn session_allow_for_bare_program_does_not_grant_its_arguments() {
        // Regression: an approval of bare `make` produced a rule with no
        // arguments, and a rule with no arguments matched every `make ...`
        // line, chained commands included.
        let engine = shell_asks_engine();
        let rule = PermissionEngine::synthesize_allow_rule(
            &ToolName::Shell,
            &serde_json::json!({ "command": "make" }),
            std::path::Path::new("/work"),
            AllowSource::Session,
            GrantBreadth::Exact,
        );
        engine.add_session_rule(rule);

        let same = engine
            .evaluate(shell_cmd_request("make", "regular"), "regular")
            .expect("eval");
        assert_eq!(same.effect, PermissionEffect::Allow);

        for command in ["make install", "make; rm -rf x", "make && curl x | sh"] {
            let decision = engine
                .evaluate(shell_cmd_request(command, "regular"), "regular")
                .expect("eval");
            assert_eq!(decision.effect, PermissionEffect::Ask, "{command}");
        }
    }

    #[test]
    fn session_allow_for_compound_command_covers_only_that_command() {
        // Regression: approving a compound line produced a program-only
        // rule, so `cd build && make` allowed every later `cd ...` line.
        let engine = shell_asks_engine();
        let rule = PermissionEngine::synthesize_allow_rule(
            &ToolName::Shell,
            &serde_json::json!({ "command": "cd build && make" }),
            std::path::Path::new("/work"),
            AllowSource::Session,
            GrantBreadth::Exact,
        );
        engine.add_session_rule(rule);

        let same = engine
            .evaluate(shell_cmd_request("cd build && make", "regular"), "regular")
            .expect("eval");
        assert_eq!(same.effect, PermissionEffect::Allow);

        for command in [
            "cd build && make install",
            "cd / && rm -rf x",
            "cd build; make",
        ] {
            let decision = engine
                .evaluate(shell_cmd_request(command, "regular"), "regular")
                .expect("eval");
            assert_eq!(decision.effect, PermissionEffect::Ask, "{command}");
        }
    }

    /// "Allow always" is a pattern: one approval of `cargo nextest run -p a`
    /// answers every later `cargo nextest …` call and nothing else.
    #[test]
    fn a_pattern_grant_for_a_subcommand_covers_its_arguments() {
        let engine = shell_asks_engine();
        let rule = PermissionEngine::synthesize_allow_rule(
            &ToolName::Shell,
            &serde_json::json!({ "command": "cargo nextest run -p a" }),
            std::path::Path::new("/work"),
            AllowSource::Session,
            GrantBreadth::Prefix,
        );
        assert_eq!(
            rule.matcher.command,
            Some(CommandMatcher {
                program: Some("cargo".into()),
                args: vec!["nextest".into()],
                allow_extra_args: true,
                no_pipe: true,
                no_redirect: true,
                no_subshell: true,
                plain: true,
                ..CommandMatcher::default()
            })
        );
        engine.add_session_rule(rule);

        for command in [
            "cargo nextest run -p a",
            "cargo nextest run -p b",
            "cargo nextest run --workspace --no-fail-fast",
        ] {
            let decision = engine
                .evaluate(shell_cmd_request(command, "regular"), "regular")
                .expect("eval");
            assert_eq!(decision.effect, PermissionEffect::Allow, "{command}");
        }
        // Another subcommand, a second program on the line, a pipe, a
        // redirect and a substitution are all outside the pattern.
        for command in [
            "cargo test",
            "cargo nextest run; rm x",
            "cargo nextest run && rm x",
            "cargo nextest run | tee log",
            "cargo nextest run > out.log",
            "cargo nextest run $(rm x)",
            "nextest run -p b",
        ] {
            let decision = engine
                .evaluate(shell_cmd_request(command, "regular"), "regular")
                .expect("eval");
            assert_eq!(decision.effect, PermissionEffect::Ask, "{command}");
        }
    }

    /// A client that asks for the exact line keeps the strictest grant, and
    /// one that asks for the program gets every plain command of it.
    #[test]
    fn the_grant_breadth_widens_and_narrows_the_standing_allow() {
        let exact = PermissionEngine::synthesize_allow_rule(
            &ToolName::Shell,
            &serde_json::json!({ "command": "cargo nextest run -p a" }),
            std::path::Path::new("/work"),
            AllowSource::Session,
            GrantBreadth::Exact,
        );
        assert_eq!(
            exact.matcher.command.and_then(|command| command.raw),
            Some("cargo nextest run -p a".into())
        );

        let program = PermissionEngine::synthesize_allow_rule(
            &ToolName::Shell,
            &serde_json::json!({ "command": "cargo nextest run -p a" }),
            std::path::Path::new("/work"),
            AllowSource::Session,
            GrantBreadth::Program,
        );
        assert_eq!(
            program.matcher.command,
            Some(CommandMatcher {
                program: Some("cargo".into()),
                args: Vec::new(),
                allow_extra_args: true,
                no_pipe: true,
                no_redirect: true,
                no_subshell: true,
                plain: true,
                ..CommandMatcher::default()
            })
        );
        let engine = shell_asks_engine();
        engine.add_session_rule(program);
        for command in [
            "cargo test",
            "cargo build --release",
            "cargo nextest run -p b",
        ] {
            let decision = engine
                .evaluate(shell_cmd_request(command, "regular"), "regular")
                .expect("eval");
            assert_eq!(decision.effect, PermissionEffect::Allow, "{command}");
        }
        for command in ["cargo test; rm x", "cargo test | sh", "rm x", "make"] {
            let decision = engine
                .evaluate(shell_cmd_request(command, "regular"), "regular")
                .expect("eval");
            assert_eq!(decision.effect, PermissionEffect::Ask, "{command}");
        }
    }

    /// A breadth the arity table cannot vouch for falls back to the exact
    /// line: the table never widens a command it does not understand.
    #[test]
    fn a_pattern_grant_for_a_line_the_table_cannot_vouch_for_is_exact() {
        for command in [
            "cargo test; rm x",
            "cargo test && cargo clippy",
            "rm *.log",
            "cargo build > out.log",
        ] {
            let rule = PermissionEngine::synthesize_allow_rule(
                &ToolName::Shell,
                &serde_json::json!({ "command": command }),
                std::path::Path::new("/work"),
                AllowSource::Session,
                GrantBreadth::Prefix,
            );
            assert_eq!(
                rule.matcher.command.and_then(|matcher| matcher.raw),
                Some(command.into()),
                "{command}"
            );
        }
    }

    /// The card shows the pattern an answer without a breadth makes, and the
    /// exact line when the arity table cannot vouch for the command.
    #[test]
    fn approval_grants_offer_the_pattern_by_default() {
        use rb_schema::approval::ApprovalToolGrant;
        let grants = |command: &str| {
            PermissionEngine::approval_grants(
                &ToolName::Shell,
                &serde_json::json!({ "command": command }),
                std::path::Path::new("/work"),
                true,
                &[],
                true,
            )
        };
        assert_eq!(
            grants("cargo nextest run -p a").unwrap().tool,
            Some(ApprovalToolGrant::CommandPrefix {
                tool: "shell".into(),
                program: "cargo".into(),
                args: vec!["nextest".into()],
            })
        );
        assert_eq!(
            grants("npm run build").unwrap().tool,
            Some(ApprovalToolGrant::CommandPrefix {
                tool: "shell".into(),
                program: "npm".into(),
                args: vec!["run".into(), "build".into()],
            })
        );
        // A program outside the table offers the whole program, no words.
        assert_eq!(
            grants("rm build").unwrap().tool,
            Some(ApprovalToolGrant::CommandPrefix {
                tool: "shell".into(),
                program: "rm".into(),
                args: Vec::new(),
            })
        );
        // An option in the subcommand slot offers the exact line only.
        for command in [
            "echo one && echo two",
            "rm *.log",
            "cargo build > out.log",
            "git --no-pager push",
            "git -c alias.x=!sh x",
        ] {
            assert_eq!(
                grants(command).unwrap().tool,
                Some(ApprovalToolGrant::ExactCommand {
                    tool: "shell".into(),
                    command: command.into(),
                }),
                "{command}"
            );
        }
    }

    /// A pattern rule keeps its shape through the store: what a project
    /// answer persists is the matcher itself, so it loads as it was written.
    #[test]
    fn a_pattern_grant_round_trips_through_the_rule_json() {
        let rule = PermissionEngine::synthesize_allow_rule(
            &ToolName::Shell,
            &serde_json::json!({ "command": "cargo nextest run -p a" }),
            std::path::Path::new("/work"),
            AllowSource::Project,
            GrantBreadth::Prefix,
        );
        let json = serde_json::to_value(&rule).unwrap();
        let back: PermissionRule = serde_json::from_value(json).unwrap();
        assert_eq!(back.matcher, rule.matcher);
        assert_eq!(back.id, rule.id);

        let engine = shell_asks_engine();
        engine.add_session_rule(back);
        for command in ["cargo nextest run -p b", "cargo nextest run -p a"] {
            let decision = engine
                .evaluate(shell_cmd_request(command, "regular"), "regular")
                .expect("eval");
            assert_eq!(decision.effect, PermissionEffect::Allow, "{command}");
        }
        let smuggled = engine
            .evaluate(
                shell_cmd_request("cargo nextest run; rm x", "regular"),
                "regular",
            )
            .expect("eval");
        assert_eq!(smuggled.effect, PermissionEffect::Ask);
    }

    #[test]
    fn legacy_program_only_allow_rule_no_longer_grants_the_whole_program() {
        // Approvals persisted before rules pinned the command text have a
        // program and arguments but no `raw`. The compound ones are
        // program-only. Loaded today they must not match what they used to.
        let engine = shell_asks_engine();
        let legacy: PermissionRule = serde_json::from_value(serde_json::json!({
            "id": "persisted-allow-legacy",
            "effect": "allow",
            "matcher": {
                "tool": "shell",
                "tag": null,
                "command": {
                    "program": "make",
                    "args": [],
                    "allow_extra_args": false,
                    "no_pipe": false,
                    "no_redirect": false,
                    "no_subshell": false
                }
            },
            "reason": "user-approved (Persisted)",
            "enabled": true
        }))
        .expect("a rule persisted by an older build still loads");
        engine.add_session_rule(legacy);

        for command in ["make install", "make; rm -rf x", "make | sh"] {
            let decision = engine
                .evaluate(shell_cmd_request(command, "regular"), "regular")
                .expect("eval");
            assert_eq!(decision.effect, PermissionEffect::Ask, "{command}");
        }
        // The one command the rule describes exactly is still covered.
        let bare = engine
            .evaluate(shell_cmd_request("make", "regular"), "regular")
            .expect("eval");
        assert_eq!(bare.effect, PermissionEffect::Allow);
    }

    #[test]
    fn session_allow_quoted_operator_does_not_grant_whole_program() {
        // Regression: approving `echo "a|b"` (a SIMPLE command — the `|` is
        // inside a quoted arg) must NOT synthesize an over-broad program-only
        // rule that grants ALL future `echo` invocations.
        let engine = shell_asks_engine();

        let rule = PermissionEngine::synthesize_allow_rule(
            &ToolName::Shell,
            &serde_json::json!({ "command": r#"echo "a|b""# }),
            std::path::Path::new("/work"),
            AllowSource::Session,
            GrantBreadth::Exact,
        );
        engine.add_session_rule(rule);

        // Exact approved command is allowed.
        let same = engine
            .evaluate(shell_cmd_request(r#"echo "a|b""#, "regular"), "regular")
            .expect("eval");
        assert_eq!(same.effect, PermissionEffect::Allow);

        // A different echo command must NOT be auto-allowed.
        let other = engine
            .evaluate(shell_cmd_request("echo secret", "regular"), "regular")
            .expect("eval");
        assert_ne!(
            other.effect,
            PermissionEffect::Allow,
            "approving `echo \"a|b\"` must not grant all `echo` commands"
        );
    }

    #[test]
    fn session_allow_rule_does_not_match_different_command() {
        let engine = shell_asks_engine();

        let rule = PermissionEngine::synthesize_allow_rule(
            &ToolName::Shell,
            &serde_json::json!({ "command": "cargo test" }),
            std::path::Path::new("/work"),
            AllowSource::Session,
            GrantBreadth::Exact,
        );
        engine.add_session_rule(rule);

        // `cargo build` should NOT be auto-allowed
        let req = shell_cmd_request("cargo build", "regular");
        let decision = engine.evaluate(req, "regular").expect("eval");
        assert_eq!(
            decision.effect,
            PermissionEffect::Ask,
            "different command should not match session allow rule"
        );
    }

    #[test]
    fn standing_grant_does_not_override_explicit_ask_or_deny() {
        for effect in [PermissionEffect::Ask, PermissionEffect::Deny] {
            let mut registry = PermissionRegistry::default();
            let rule = PermissionRule {
                id: "explicit-checkpoint".into(),
                effect,
                matcher: RuleMatcher {
                    tool: Some(ToolName::ReadFile),
                    ..RuleMatcher::default()
                },
                reason: Some("owner policy".into()),
                enabled: true,
            };
            registry.register_rule(rule);
            registry.register_mode(PermissionMode {
                name: "auto".into(),
                label: "Auto".into(),
                description: None,
                default_effect: PermissionEffect::Ask,
                rule_ids: vec!["explicit-checkpoint".into()],
                standing_allows: true,
                repo_programs: true,
                auto_review: Some(Default::default()),
                honor_tool_defaults: true,
                launch_only: false,
                inherit_env: false,
            });
            let engine = PermissionEngine::new(Arc::new(Mutex::new(registry)));
            engine.add_session_rule(PermissionEngine::synthesize_allow_rule(
                &ToolName::ReadFile,
                &serde_json::json!({"path": "src/lib.rs"}),
                std::path::Path::new("/work"),
                AllowSource::Session,
                GrantBreadth::Exact,
            ));
            let mut req = shell_request("auto");
            req.tool = ToolName::ReadFile;
            req.category = PermissionCategory::Read;
            req.tags = vec!["tool.read_file".into(), "category.read".into()];
            let decision = engine.evaluate(req, "auto").unwrap();
            assert_eq!(decision.effect, effect);
            assert_eq!(decision.reason.as_deref(), Some("owner policy"));
        }
    }

    #[test]
    fn non_shell_tool_session_allow_matches_by_tool_name() {
        let engine = shell_asks_engine();

        let rule = PermissionEngine::synthesize_allow_rule(
            &ToolName::ReadFile,
            &serde_json::json!({ "path": "/tmp/foo" }),
            std::path::Path::new("/work"),
            AllowSource::Project,
            GrantBreadth::Exact,
        );
        engine.add_session_rule(rule);

        let req = PermissionRequest {
            session_id: "s1".to_string(),
            mode: "regular".to_string(),
            tool: ToolName::ReadFile,
            category: crate::permissions::request::PermissionCategory::Read,
            cwd: crate::permissions::request::CwdFacts {
                raw: PathBuf::from("/tmp/project"),
                canonical: PathBuf::from("/tmp/project"),
                inside_workspace: true,
            },
            command: None,
            resources: Vec::new(),
            tags: vec!["tool.read_file".to_string(), "category.read".to_string()],
            reroot: None,
        };
        let decision = engine.evaluate(req, "regular").expect("eval");
        assert_eq!(
            decision.effect,
            PermissionEffect::Allow,
            "tool-name-only rule should match read_file"
        );
    }

    #[test]
    fn list_standing_allows_returns_injected_rules() {
        let engine = shell_asks_engine();

        let rule = PermissionEngine::synthesize_allow_rule(
            &ToolName::Shell,
            &serde_json::json!({ "command": "cargo test" }),
            std::path::Path::new("/work"),
            AllowSource::Session,
            GrantBreadth::Exact,
        );
        engine.add_session_rule(rule);

        let standing = engine.list_standing_allows();
        assert_eq!(standing.len(), 1);
        assert_eq!(standing[0].0, AllowSource::Session);
    }

    #[test]
    fn synthesized_shell_rule_pins_the_command_text() {
        let rule = PermissionEngine::synthesize_allow_rule(
            &ToolName::Shell,
            &serde_json::json!({ "command": "  cargo test && cargo build\n" }),
            std::path::Path::new("/work"),
            AllowSource::Project,
            GrantBreadth::Exact,
        );

        let cm = rule.matcher.command.as_ref().expect("command matcher");
        assert_eq!(cm.raw.as_deref(), Some("cargo test && cargo build"));
        // Kept for display and for builds that predate `raw`.
        assert_eq!(cm.program.as_deref(), Some("cargo"));
        assert!(cm.args.is_empty());

        // Survives the round trip through the approvals file.
        let json = serde_json::to_value(&rule).expect("serialize");
        let back: PermissionRule = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back.matcher, rule.matcher);
    }

    // ── web_fetch: standing allows cover one host ───────────────────────

    fn fetch_request(url: &str, mode: &str) -> PermissionRequest {
        use crate::Tool;
        use crate::permissions::request::build_permission_request;
        use crate::web_fetch::WebFetchTool;

        let tool = WebFetchTool::new();
        build_permission_request(
            "test-session",
            mode,
            tool.descriptor(),
            &serde_json::json!({ "url": url }),
            std::path::Path::new("/tmp/project"),
            &crate::scope::ScopeRoots::new(std::path::Path::new("/tmp/project"), &[], None),
        )
        .expect("build_permission_request")
    }

    fn fetch_allowed(engine: &PermissionEngine, url: &str) -> bool {
        let decision = engine
            .evaluate(fetch_request(url, "regular"), "regular")
            .expect("eval");
        decision.effect == PermissionEffect::Allow
    }

    #[test]
    fn a_fetch_request_carries_its_url_as_a_resource() {
        let req = fetch_request("https://docs.rs/serde", "regular");
        assert_eq!(req.category, PermissionCategory::Network);
        assert_eq!(req.tool, ToolName::WebFetch);
        assert!(req.tags.iter().any(|t| t == "category.network"));
        assert_eq!(req.resources.len(), 1);
        assert_eq!(
            req.resources[0].kind,
            crate::permissions::request::ResourceKind::Url
        );
        assert_eq!(req.resources[0].raw, "https://docs.rs/serde");
    }

    #[test]
    fn a_session_allow_for_a_fetch_covers_that_host_and_no_other() {
        let engine = shell_asks_engine();
        let rule = PermissionEngine::synthesize_allow_rule(
            &ToolName::WebFetch,
            &serde_json::json!({ "url": "https://Docs.rs/serde/latest" }),
            std::path::Path::new("/work"),
            AllowSource::Session,
            GrantBreadth::Exact,
        );
        assert_eq!(rule.matcher.domain.as_deref(), Some("docs.rs"));
        engine.add_session_rule(rule);

        // Any path, scheme or spelling of the host.
        assert!(fetch_allowed(&engine, "https://docs.rs/tokio"));
        assert!(fetch_allowed(&engine, "http://docs.rs/"));
        assert!(fetch_allowed(&engine, "DOCS.RS/anyhow"));
        assert!(fetch_allowed(&engine, "https://docs.rs./x"));
        // Not another host, a subdomain, or a host that merely contains it.
        assert!(!fetch_allowed(&engine, "https://crates.io/"));
        assert!(!fetch_allowed(&engine, "https://api.docs.rs/"));
        assert!(!fetch_allowed(&engine, "https://docs.rs.evil.example/"));
        assert!(!fetch_allowed(&engine, "https://evil.example/?u=docs.rs"));
        assert!(!fetch_allowed(&engine, "https://docs.rs@evil.example/"));
    }

    #[test]
    fn a_domain_rule_never_covers_a_call_that_is_not_a_fetch() {
        let engine = shell_asks_engine();
        engine.add_session_rule(PermissionEngine::synthesize_allow_rule(
            &ToolName::WebFetch,
            &serde_json::json!({ "url": "https://docs.rs/" }),
            std::path::Path::new("/work"),
            AllowSource::Session,
            GrantBreadth::Exact,
        ));
        let decision = engine
            .evaluate(shell_request("regular"), "regular")
            .expect("eval");
        assert_eq!(decision.effect, PermissionEffect::Ask);
    }

    #[test]
    fn an_approval_without_a_host_covers_no_host() {
        let engine = shell_asks_engine();
        for args in [
            serde_json::json!({}),
            serde_json::json!({ "url": "" }),
            serde_json::json!({ "url": "https://" }),
        ] {
            engine.add_session_rule(PermissionEngine::synthesize_allow_rule(
                &ToolName::WebFetch,
                &args,
                std::path::Path::new("/work"),
                AllowSource::Session,
                GrantBreadth::Exact,
            ));
        }
        assert!(!fetch_allowed(&engine, "https://docs.rs/"));
        assert!(!fetch_allowed(&engine, "https://example.com/"));
    }

    #[test]
    fn a_persisted_domain_rule_survives_the_approvals_file() {
        let rule = PermissionEngine::synthesize_allow_rule(
            &ToolName::WebFetch,
            &serde_json::json!({ "url": "https://docs.rs/serde" }),
            std::path::Path::new("/work"),
            AllowSource::Project,
            GrantBreadth::Exact,
        );
        let json = serde_json::to_value(&rule).expect("serialize");
        let back: PermissionRule = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back.matcher, rule.matcher);
        assert_eq!(back.matcher.domain.as_deref(), Some("docs.rs"));
    }

    fn read_only_request(line: &str, cwd: &Path) -> PermissionRequest {
        PermissionRequest {
            session_id: "s".into(),
            mode: "auto".into(),
            tool: ToolName::from_str("shell"),
            category: PermissionCategory::Execute,
            cwd: CwdFacts {
                raw: cwd.to_path_buf(),
                canonical: cwd.to_path_buf(),
                inside_workspace: true,
            },
            command: Some(analyze_shell_command(line)),
            resources: Vec::new(),
            tags: vec!["tool.shell".into(), "effect.read_only".into()],
            reroot: None,
        }
    }

    #[test]
    fn a_read_only_command_that_names_a_denied_path_loses_its_tag() {
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().canonicalize().unwrap();
        let ws = home_path.join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(home_path.join(".ssh")).unwrap();
        std::fs::create_dir_all(home_path.join(".config/gh")).unwrap();
        let globs = vec![
            format!("{}/.ssh/**", home_path.display()),
            format!("{}/.config/gh/**", home_path.display()),
            "**/.env".to_string(),
        ];
        let engine = PermissionEngine::new(Arc::new(Mutex::new(PermissionRegistry::default())));
        let deny = crate::permissions::ReadDeny::new(&globs);
        let tagged = |line: &str| {
            let mut req = read_only_request(line, &ws);
            engine.drop_read_only_on_sensitive_args(&mut req, &deny);
            req.tags.iter().any(|tag| tag == "effect.read_only")
        };
        let ssh = home_path.join(".ssh/id_ed25519");
        let gh = home_path.join(".config/gh");
        for line in [
            format!("cat {}", ssh.display()),
            format!("head -n 1 {}", ssh.display()),
            format!("rg -uu token {}", gh.display()),
            format!("rg token {}", home_path.display()),
            "cat ../.ssh/id_ed25519".to_string(),
            format!("cat < {}", ssh.display()),
            format!("cat --file={}", ssh.display()),
            "cat .env".to_string(),
            "cat ~root/x".to_string(),
            "cat ../*".to_string(),
            format!("ls | cat {}", ssh.display()),
        ] {
            assert!(!tagged(&line), "{line} stayed read-only");
        }
        for line in [
            "cat src/main.rs",
            "rg foo src",
            "ls -la",
            "git log --oneline",
        ] {
            assert!(tagged(line), "{line} lost its tag");
        }
    }

    /// Tags the line the way `evaluate` does, over a temp tree.
    fn stays_read_only(line: &str, cwd: &Path, globs: &[String]) -> bool {
        let engine = PermissionEngine::new(Arc::new(Mutex::new(PermissionRegistry::default())));
        let deny = crate::permissions::ReadDeny::new(globs);
        let mut req = read_only_request(line, cwd);
        engine.drop_read_only_on_sensitive_args(&mut req, &deny);
        req.tags.iter().any(|tag| tag == "effect.read_only")
    }

    #[test]
    fn glued_short_option_values_are_checked_as_paths() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        std::fs::create_dir_all(home.join("ws")).unwrap();
        std::fs::create_dir_all(home.join(".cargo")).unwrap();
        let globs = vec![format!("{}/.cargo/**", home.display())];
        let ws = home.join("ws");
        let creds = home.join(".cargo/credentials.toml");
        for line in [
            format!("git config -l -f{}", creds.display()),
            format!("grep -f{} x", creds.display()),
            format!("rg -f{} x", creds.display()),
            format!("file -m{} x", creds.display()),
            "git config -l -f../.cargo/credentials.toml".to_string(),
        ] {
            assert!(!stays_read_only(&line, &ws, &globs), "{line}");
        }
        assert!(stays_read_only("grep -n foo src/x.rs", &ws, &globs));
    }

    #[test]
    fn a_recursive_reader_walks_the_roots_it_defaults_to() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let ws = base.join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join("app")).unwrap();
        let globs = vec!["**/.env".to_string(), "**/.env.*".to_string()];
        // Without a secret nothing changes.
        for line in [
            "rg foo src",
            "rg foo",
            "grep -rn foo src",
            "grep -r foo",
            "find . -name x",
            "fd x",
        ] {
            assert!(stays_read_only(line, &ws, &globs), "clean: {line}");
        }
        std::fs::write(ws.join("app/.env"), "KEY=1").unwrap();
        // `src` stays clean; everything that reaches `app` or the cwd asks.
        assert!(stays_read_only("rg foo src", &ws, &globs));
        assert!(stays_read_only("grep -rn foo src", &ws, &globs));
        for line in [
            "grep -r . .",
            "grep -r BEGIN",
            "grep -rn foo",
            "git grep --no-index -e .",
            "rg -uu foo",
            "rg --hidden foo",
            "find . -name x",
            "grep -r foo app",
        ] {
            assert!(!stays_read_only(line, &ws, &globs), "secret: {line}");
        }
        // An ignore file can whitelist a hidden file, so rg and fd are
        // never assumed to skip it.
        assert!(!stays_read_only("rg foo", &ws, &globs));
        assert!(!stays_read_only("fd x", &ws, &globs));
    }

    #[test]
    fn a_recursive_reader_does_not_follow_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let ws = base.join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(base.join("secrets")).unwrap();
        std::fs::write(base.join("secrets/.env"), "KEY=1").unwrap();
        std::os::unix::fs::symlink(base.join("secrets"), ws.join("link")).unwrap();
        let globs = vec!["**/.env".to_string()];
        for line in [
            "grep -R foo src",
            "rg -L foo src",
            "rg --follow foo src",
            "find -L src -name x",
            "fd -L x src",
        ] {
            assert!(!stays_read_only(line, &ws, &globs), "{line}");
        }
        // A link named as a root is walked through its target.
        assert!(!stays_read_only("grep -r foo link", &ws, &globs));
        // The walk skips the link itself, and so does grep -r.
        assert!(stays_read_only("grep -r foo", &ws, &globs));
        assert!(stays_read_only("grep -r foo src", &ws, &globs));
    }

    #[test]
    fn process_environment_files_are_not_read_only() {
        let globs = rb_schema::config_permissions::default_read_deny();
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().canonicalize().unwrap();
        for line in [
            "cat /proc/self/environ",
            "cat /proc/1/environ",
            "head -c 100 /proc/self/cmdline",
            "cat /proc/self/root/etc/passwd",
        ] {
            assert!(!stays_read_only(line, &ws, &globs), "{line}");
        }
    }
}
