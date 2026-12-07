use crate::permissions::decision::{PermissionEffect, RuleDecision};
use crate::permissions::matcher::{CommandMatcher, RuleMatcher};
use crate::permissions::request::{
    CommandFacts, PermissionRequest, SHELL_CD_INSIDE_TAG, SHELL_WORKDIR_TAG,
};
use anyhow::{Result, anyhow};
use rb_schema::auto_review::AutoReviewConfig;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PermissionRule {
    pub id: String,
    pub effect: PermissionEffect,
    pub matcher: RuleMatcher,
    pub reason: Option<String>,
    pub enabled: bool,
}

#[derive(Clone, Debug)]
pub struct PermissionMode {
    pub name: String,
    pub label: String,
    pub description: Option<String>,
    pub default_effect: PermissionEffect,
    pub rule_ids: Vec<String>,
    /// Whether the allows a user granted for the session or the project
    /// apply in this mode. A mode whose limits an earlier answer must not
    /// loosen, such as `plan`, sets this to false.
    pub standing_allows: bool,
    /// Whether git may run the programs a repository's own config names
    /// (fsmonitor, external diff, textconv, filters) in this mode's shell
    /// calls. A mode whose shell calls run with no person approving them,
    /// such as `plan`, sets this to false; see [`crate::git_guard`].
    pub repo_programs: bool,
    pub auto_review: Option<AutoReviewConfig>,
    /// Whether a tool's declared default effect decides a call no rule
    /// matched. The fallback mode asks before every action, so it does not.
    pub honor_tool_defaults: bool,
    /// Whether only a launch can start a session in this mode. A session's
    /// registry keeps a launch-only mode only when the session is unlocked
    /// (see [`PermissionRegistry::remove_launch_only_modes`]), so a session
    /// that is not has no such mode: it is not listed, cannot be switched to
    /// and a child cannot ask for it.
    pub launch_only: bool,
    /// Whether a process started in this mode inherits the daemon's whole
    /// environment, minus the names that look like secrets. A mode without
    /// it gets the strict allowlist, so a custom mode fails closed.
    pub inherit_env: bool,
}

/// The name of the mode a session opens in when no mode is registered.
pub const FALLBACK_MODE: &str = "ask";

/// The name of the shipped launch-only mode: it allows by default, and a
/// launch flag or the user's own `default_mode` unlocks it.
pub const DANGEROUS_MODE: &str = "dangerous";

impl PermissionMode {
    /// The built-in mode of a session that has no other: it asks before
    /// every action, honors no standing allow and lets git run no program a
    /// repository names. The permissions runtime component, when it loads,
    /// registers the real modes.
    pub fn fallback() -> Self {
        Self {
            name: FALLBACK_MODE.to_string(),
            label: "Ask".to_string(),
            description: Some(
                "No permission mode is registered: every action asks first".to_string(),
            ),
            default_effect: crate::permissions::PermissionEffect::Ask,
            rule_ids: Vec::new(),
            standing_allows: false,
            repo_programs: false,
            auto_review: None,
            honor_tool_defaults: false,
            launch_only: false,
            inherit_env: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct CommandClassifier {
    pub id: String,
    pub matcher: RuleMatcher,
    pub tags: Vec<String>,
    pub enabled: bool,
}

/// The config file a rule of the overlay came from, lowest first. The
/// overlay is what `rb.permissions.allow`, `ask` and `deny` write: rules that
/// hold in every mode.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum RuleLayer {
    /// `<config>/init.lua` and what it requires.
    User,
    /// A trusted project's `.rustbucket/init.lua`.
    Project,
    /// A trusted project's `.rustbucket/init.local.lua`.
    ProjectLocal,
}

impl RuleLayer {
    /// `user`, `project` or `project-local`, as rule ids spell it.
    pub fn key(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
            Self::ProjectLocal => "project-local",
        }
    }
}

/// A rule of the overlay, with the file and line that wrote it.
#[derive(Clone, Debug)]
pub struct ConfigRule {
    pub rule: PermissionRule,
    pub layer: RuleLayer,
    /// `file:line` of the call, as the VM saw it.
    pub source: String,
}

/// The three kinds of entry the registry holds, for [`PermissionRegistry::owner`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EntryKind {
    Rule,
    Classifier,
    Mode,
}

/// The owner of an entry nobody claimed: Rust, or Lua the host runs as
/// itself.
pub const HOST_OWNER: &str = "host";

/// The owner key of the runtime's `permissions` component, which registers
/// the default modes and rules.
pub const RUNTIME_POLICY_OWNER: &str = "plugin:permissions";

/// How a rule of the overlay reads `req`: its effect and reason when it
/// matches, `None` when it does not.
///
/// A shell line is read command by command. An allow covers a line only
/// when the line is plain (`CommandFacts::commands`: literal words, no
/// substitution, no file redirect) and every command of it matches, with
/// the matcher read as `plain`: allowing `make` never lets `make x && curl
/// evil | sh` through. An exact line (`raw`) matches only itself. A deny or
/// an ask matches when the whole line or any one of its plain commands
/// matches, so `true && git push` is a `git push`. A line that is not plain
/// cannot be read that way: when it names the program a deny or an ask
/// covers as a word, it asks.
pub fn config_effect(
    rule: &PermissionRule,
    req: &PermissionRequest,
) -> Option<(PermissionEffect, Option<String>)> {
    let Some(command_matcher) = &rule.matcher.command else {
        return rule
            .matcher
            .matches(req)
            .then(|| (rule.effect, rule.reason.clone()));
    };
    let rest = RuleMatcher {
        command: None,
        ..rule.matcher.clone()
    };
    if !rest.matches(req) {
        return None;
    }
    let facts = req.command.as_ref()?;
    let hit = Some((rule.effect, rule.reason.clone()));
    if command_matcher.raw.is_some() {
        if command_matcher.matches(facts) {
            return hit;
        }
        if rule.effect == PermissionEffect::Allow {
            return None;
        }
    }
    let parts = || facts.commands.iter().cloned().map(CommandFacts::for_plain);
    if rule.effect == PermissionEffect::Allow {
        if facts.commands.is_empty()
            || (command_matcher.no_pipe && (facts.has_pipe || facts.has_list))
            || (command_matcher.no_redirect && facts.has_redirect)
            || (command_matcher.no_subshell && facts.has_subshell)
        {
            return None;
        }
        let plain = CommandMatcher {
            plain: true,
            ..command_matcher.clone()
        };
        return parts()
            .all(|part| plain.matches(&part))
            .then_some(())
            .and(hit);
    }
    let kind = match rule.effect {
        PermissionEffect::Deny => "deny",
        _ => "ask",
    };
    match covered_line(command_matcher, facts, 0) {
        Covered::Yes => hit,
        Covered::Wrapped => Some((
            PermissionEffect::Ask,
            Some(format!(
                "this line runs {} through another program, which a {kind} rule of your config \
                 covers, so it asks",
                command_matcher.program.as_deref().unwrap_or("a command")
            )),
        )),
        Covered::Unreadable => Some((
            PermissionEffect::Ask,
            Some(format!(
                "this line is not a plain command and it names {}, which a {kind} rule of your \
                 config covers, so it asks",
                command_matcher.program.as_deref().unwrap_or("a program")
            )),
        )),
        Covered::No => None,
    }
}

/// How a deny's or an ask's command matcher covers a shell line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Covered {
    /// The whole line or one of its plain commands matches, or the line a
    /// `sh -c` runs does.
    Yes,
    /// A plain command runs the matched command through another program:
    /// `env git push`, `timeout 9 git push`, `xargs git push`.
    Wrapped,
    /// The line is not plain and names the matcher's program as a word.
    Unreadable,
    No,
}

/// Shells whose `-c` argument is a line of its own.
const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh"];

/// How deep `sh -c "sh -c ..."` is followed.
const MAX_SHELL_DEPTH: usize = 3;

fn covered_line(matcher: &CommandMatcher, facts: &CommandFacts, depth: usize) -> Covered {
    let parts: Vec<CommandFacts> = facts
        .commands
        .iter()
        .cloned()
        .map(CommandFacts::for_plain)
        .collect();
    if matcher.matches(facts) || parts.iter().any(|part| matcher.matches(part)) {
        return Covered::Yes;
    }
    let program = matcher.program.as_deref().or_else(|| {
        matcher
            .raw
            .as_deref()
            .and_then(|raw| raw.split_whitespace().next())
    });
    let mut found = Covered::No;
    for part in &facts.commands {
        // `sh -c 'git push'`, `bash -lc ...`, `sh -ec ...`: the line the
        // shell runs, read the same way. Past the depth limit, or for a
        // shell call whose line cannot be found, a line that names the
        // program asks.
        let shell = std::path::Path::new(&part.program)
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| SHELLS.contains(&name));
        if shell {
            let follows = part
                .args
                .iter()
                .position(|arg| is_command_flag(arg))
                .map(|at| part.args[at + 1..].iter().find(|arg| !arg.starts_with('-')));
            match follows {
                Some(Some(line)) if depth < MAX_SHELL_DEPTH => {
                    let inner = crate::permissions::shell::analyze_shell_command(line);
                    match covered_line(matcher, &inner, depth + 1) {
                        Covered::Yes => return Covered::Yes,
                        Covered::No => {}
                        other => found = other,
                    }
                }
                // Not followed: the depth limit, a `-c` with no line, or a
                // shell that runs a script or reads the line from its input
                // (`echo 'git push' | sh`).
                _ => {
                    if program.is_some_and(|program| names_word(&facts.raw, program)) {
                        found = Covered::Unreadable;
                    }
                }
            }
        }
        // `env git push`: the matched command as the tail of another's
        // arguments. Options between the program and its arguments
        // (`git -C . push`) are not seen through.
        let Some(program) = program else {
            continue;
        };
        for (at, arg) in part.args.iter().enumerate() {
            if !is_program(arg, program) {
                continue;
            }
            // Named by its program, so a path such as `/usr/bin/git` is read
            // as the program it runs.
            let tail = CommandFacts::for_plain(crate::permissions::request::PlainCommand {
                program: program.to_string(),
                args: part.args[at + 1..].to_vec(),
                has_glob: part.has_glob,
            });
            let tail_matches = matcher.matches(&tail);
            if tail_matches {
                found = Covered::Wrapped;
            }
        }
    }
    if found != Covered::No {
        return found;
    }
    if facts.commands.is_empty() && program.is_some_and(|program| names_word(&facts.raw, program)) {
        return Covered::Unreadable;
    }
    Covered::No
}

/// Whether `arg` is a shell's command flag: one dash and a `c` among its
/// letters (`-c`, `-lc`, `-ec`).
fn is_command_flag(arg: &str) -> bool {
    arg.strip_prefix('-')
        .is_some_and(|flags| !flags.starts_with('-') && flags.contains('c'))
}

/// Whether the word `arg` runs `program`: the name itself, or a path that
/// ends in it.
fn is_program(arg: &str, program: &str) -> bool {
    arg == program
        || std::path::Path::new(arg)
            .file_name()
            .is_some_and(|name| name == program)
}

/// Whether `line` has `program` as a word: the word itself, or a path that
/// ends in it.
fn names_word(line: &str, program: &str) -> bool {
    line.split(|c: char| !(c.is_alphanumeric() || "_./+-".contains(c)))
        .any(|word| is_program(word, program))
}

/// What a mode's `decide` function answers for a call no rule settled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decided {
    Allow,
    /// Let the mode go on: the reviewer judges the call.
    Review,
    /// The owner is asked; the reviewer never sees the call.
    Ask,
    Deny,
}

/// A script's `decide` function for a mode. `Err` is a function that raised
/// or timed out; the gate fails closed to an owner card.
#[async_trait::async_trait]
pub trait ModeDecider: Send + Sync + std::fmt::Debug {
    async fn decide(&self, request: &PermissionRequest) -> Result<Option<Decided>, String>;
}

#[derive(Clone, Debug, Default)]
pub struct PermissionRegistry {
    deciders: HashMap<String, std::sync::Arc<dyn ModeDecider>>,
    modes: HashMap<String, PermissionMode>,
    rules: HashMap<String, PermissionRule>,
    commands: HashMap<String, CommandClassifier>,
    disabled: HashSet<String>,
    /// Who registered each entry, as an owner key (`user`, `plugin:<name>`).
    /// An entry with none is the host's.
    owners: HashMap<(EntryKind, String), String>,
    /// Who disabled each disabled id.
    disabled_by: HashMap<String, String>,
    /// The owners other than a mode's own that changed it, by mode, in the
    /// order they first did.
    patched_by: HashMap<String, Vec<String>>,
    /// Ids of the rules that are checkpoints: an ask the user must answer
    /// each time, which no allow of the overlay and no card answer settles
    /// (`exit_plan`, an MCP tool that needs the user).
    checkpoints: HashSet<String>,
    /// The overlay: rules the config files wrote with
    /// `rb.permissions.allow`, `ask` and `deny`, in the order they ran. They
    /// hold in every mode and no mode lists them.
    config_rules: Vec<ConfigRule>,
    /// `rb.opt.permissions.protected` as the runtime default or the user set
    /// it; `None` is [`rb_schema::config_permissions::DEFAULT_PROTECTED`].
    protected_base: Option<Vec<String>>,
    /// Names a project or plugin added to it. They only add: no assignment
    /// of theirs removes a name of the base, and the user's own assignment
    /// replaces the base but not these.
    protected_added: Vec<String>,
    /// `rb.opt.permissions.read_deny` as the runtime default or the user set
    /// it; `None` is [`rb_schema::config_permissions::DEFAULT_READ_DENY`].
    read_deny_base: Option<Vec<String>>,
    /// Globs a project or plugin added to it, with the same layering as the
    /// protected names: they only add.
    read_deny_added: Vec<String>,
    /// The two lists compiled; rebuilt after a change.
    read_deny_compiled: std::sync::OnceLock<Arc<crate::permissions::ReadDeny>>,
}

impl PermissionRegistry {
    /// The names a write protects: the base list and what projects added.
    pub fn protected_names(&self) -> Vec<String> {
        let mut names = self
            .protected_base
            .clone()
            .unwrap_or_else(rb_schema::config_permissions::default_protected);
        for name in &self.protected_added {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        names
    }

    /// The user's list replaces the base.
    pub fn set_protected(&mut self, names: Vec<String>) {
        self.protected_base = Some(names);
    }

    /// A project's or plugin's names join the list; none leaves it.
    pub fn add_protected(&mut self, names: Vec<String>) {
        for name in names {
            if !self.protected_added.contains(&name) {
                self.protected_added.push(name);
            }
        }
    }

    /// The path globs a read of the file tools may not open on a rule's say
    /// so: the base list and what projects and plugins added. See
    /// `rb.opt.permissions.read_deny` and [`crate::permissions::read_deny`].
    pub fn read_deny_globs(&self) -> Vec<String> {
        let mut globs = self
            .read_deny_base
            .clone()
            .unwrap_or_else(rb_schema::config_permissions::default_read_deny);
        for glob in &self.read_deny_added {
            if !globs.contains(glob) {
                globs.push(glob.clone());
            }
        }
        globs
    }

    /// The list compiled, once per change to it. Matching goes through this,
    /// never through the strings.
    pub fn read_deny(&self) -> Arc<crate::permissions::ReadDeny> {
        self.read_deny_compiled
            .get_or_init(|| Arc::new(crate::permissions::ReadDeny::new(&self.read_deny_globs())))
            .clone()
    }

    /// The user's list replaces the base.
    pub fn set_read_deny(&mut self, globs: Vec<String>) {
        self.read_deny_compiled = Default::default();
        self.read_deny_base = Some(globs);
    }

    /// A project's or plugin's globs join the list; none leaves it.
    pub fn add_read_deny(&mut self, globs: Vec<String>) {
        self.read_deny_compiled = Default::default();
        for glob in globs {
            if !self.read_deny_added.contains(&glob) {
                self.read_deny_added.push(glob);
            }
        }
    }

    /// Who registered entry `id` of `kind`: an owner key, or [`HOST_OWNER`].
    pub fn owner(&self, kind: EntryKind, id: &str) -> &str {
        self.owners
            .get(&(kind, id.to_string()))
            .map_or(HOST_OWNER, String::as_str)
    }

    /// Record `owner` as the one who registered entry `id` of `kind`.
    pub fn set_owner(&mut self, kind: EntryKind, id: &str, owner: &str) {
        self.owners
            .insert((kind, id.to_string()), owner.to_string());
    }

    /// Whether a rule or classifier of that id is registered.
    pub fn has_rule(&self, id: &str) -> bool {
        self.rules.contains_key(id)
    }

    pub fn classifier(&self, id: &str) -> Option<&CommandClassifier> {
        self.commands.get(id)
    }

    /// Who disabled `id`, while it is disabled.
    pub fn disabled_by(&self, id: &str) -> Option<&str> {
        if !self.disabled.contains(id) {
            return None;
        }
        Some(self.disabled_by.get(id).map_or(HOST_OWNER, String::as_str))
    }

    /// Whether `id` is disabled.
    pub fn is_disabled(&self, id: &str) -> bool {
        self.disabled.contains(id)
    }

    /// Disable `id`, recording `owner` as who did.
    pub fn disable_by(&mut self, id: &str, owner: &str) {
        self.disabled.insert(id.to_string());
        self.disabled_by.insert(id.to_string(), owner.to_string());
    }

    /// Switch `id` back on.
    pub fn enable(&mut self, id: &str) {
        self.disabled.remove(id);
        self.disabled_by.remove(id);
    }

    /// Record that `owner`, not the mode's own owner, changed mode `name`.
    pub fn note_patch(&mut self, name: &str, owner: &str) {
        let owners = self.patched_by.entry(name.to_string()).or_default();
        if !owners.iter().any(|o| o == owner) {
            owners.push(owner.to_string());
        }
    }

    /// The owners other than its own that changed mode `name`.
    pub fn patched_by(&self, name: &str) -> &[String] {
        self.patched_by.get(name).map_or(&[], Vec::as_slice)
    }

    /// Every rule, sorted by id.
    pub fn rules_vec(&self) -> Vec<PermissionRule> {
        let mut rules: Vec<PermissionRule> = self.rules.values().cloned().collect();
        rules.sort_by(|a, b| a.id.cmp(&b.id));
        rules
    }

    /// Every classifier, sorted by id.
    pub fn classifiers_vec(&self) -> Vec<CommandClassifier> {
        let mut classifiers: Vec<CommandClassifier> = self.commands.values().cloned().collect();
        classifiers.sort_by(|a, b| a.id.cmp(&b.id));
        classifiers
    }

    /// The rule ids that modes list and no rule has, as `(mode, id)`, sorted.
    pub fn dangling_rule_ids(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = self
            .modes
            .values()
            .flat_map(|mode| {
                mode.rule_ids
                    .iter()
                    .filter(|id| !self.rules.contains_key(*id))
                    .map(|id| (mode.name.clone(), id.clone()))
            })
            .collect();
        out.sort();
        out
    }

    /// Add a rule of the overlay. Its id is `config.<layer>.<n>`, `n`
    /// counting the layer's rules from 1. Returns the id.
    pub fn add_config_rule(
        &mut self,
        layer: RuleLayer,
        effect: PermissionEffect,
        matcher: RuleMatcher,
        reason: Option<String>,
        source: String,
    ) -> String {
        let n = self
            .config_rules
            .iter()
            .filter(|rule| rule.layer == layer)
            .count()
            + 1;
        let id = format!("config.{}.{n}", layer.key());
        self.config_rules.push(ConfigRule {
            rule: PermissionRule {
                id: id.clone(),
                effect,
                matcher,
                reason,
                enabled: true,
            },
            layer,
            source,
        });
        id
    }

    /// The overlay, in the order the files wrote it.
    pub fn config_rules(&self) -> &[ConfigRule] {
        &self.config_rules
    }

    /// The decisions of every overlay rule that matches `req`, read as
    /// [`config_effect`] says for a shell line.
    pub fn evaluate_config(&self, req: &PermissionRequest) -> Vec<RuleDecision> {
        self.config_rules
            .iter()
            .filter_map(|config| {
                let (effect, reason) = config_effect(&config.rule, req)?;
                Some(RuleDecision {
                    rule_id: config.rule.id.clone(),
                    effect,
                    reason,
                })
            })
            .collect()
    }

    /// Mark rule `id` as a checkpoint, or not.
    pub fn set_checkpoint(&mut self, id: &str, checkpoint: bool) {
        if checkpoint {
            self.checkpoints.insert(id.to_string());
        } else {
            self.checkpoints.remove(id);
        }
    }

    /// Whether rule `id` is a checkpoint.
    pub fn is_checkpoint(&self, id: &str) -> bool {
        self.checkpoints.contains(id)
    }

    /// Whether an ask of a mode, decided by `matched` (no ids: the mode's
    /// default), is soft: the default, or only rules the runtime owns that are
    /// no checkpoint. An allow of the overlay settles only a soft ask. An ask
    /// the user, a project or a plugin added, and every checkpoint, stands.
    pub fn is_soft_ask(&self, matched: &[String]) -> bool {
        matched.iter().all(|id| {
            !self.is_checkpoint(id)
                && matches!(
                    self.owner(EntryKind::Rule, id),
                    HOST_OWNER | RUNTIME_POLICY_OWNER
                )
        })
    }

    pub fn register_rule(&mut self, rule: PermissionRule) {
        self.rules.insert(rule.id.clone(), rule);
    }

    pub fn register_mode(&mut self, mode: PermissionMode) {
        self.modes.insert(mode.name.clone(), mode);
    }

    pub fn register_command_classifier(&mut self, classifier: CommandClassifier) {
        self.commands.insert(classifier.id.clone(), classifier);
    }

    /// The ids of the registered rules, sorted.
    pub fn rule_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.rules.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// The ids of the registered command classifiers, sorted.
    pub fn classifier_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.commands.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Run the command classifiers and add the tags they assign.
    ///
    /// A classifier describes one command. A line of several plain commands
    /// (`git log | head`) is described command by command: it gets
    /// the tags every one of its commands gets. That is the right reading
    /// for tags that vouch for something, such as `effect.read_only`: a list
    /// is read-only exactly when each command in it is.
    ///
    /// A call tagged [`SHELL_WORKDIR_TAG`] is not classified: the catalogs
    /// describe commands run in the working directory, and the same words in
    /// another repository run that repository's own configuration. The one
    /// exception is a call also tagged [`SHELL_CD_INSIDE_TAG`], whose
    /// [`PermissionRequest::reroot`] says where it runs: that command is
    /// judged as the re-rooted facts read it (`cd crates/x && git log` is a
    /// `git log` of the workspace), and only that view is judged, so a `cd`
    /// the re-rooting did not take away still vouches for nothing.
    pub fn classify(&self, req: &mut PermissionRequest) {
        let workdir = req.tags.iter().any(|tag| tag == SHELL_WORKDIR_TAG);
        let cd_inside = req.tags.iter().any(|tag| tag == SHELL_CD_INSIDE_TAG);
        if workdir && !cd_inside {
            return;
        }
        if let Some(reroot) = req.reroot.clone() {
            let mut view = req.clone();
            view.command = Some(reroot.facts);
            view.reroot = None;
            self.classify_line(&mut view);
            let classified = view
                .command
                .as_ref()
                .is_some_and(|command| command.classified);
            for tag in view.tags {
                if !req.tags.contains(&tag) {
                    req.tags.push(tag);
                }
            }
            if classified && let Some(command) = req.command.as_mut() {
                command.classified = true;
            }
            return;
        }
        self.classify_line(req);
    }

    /// [`Self::classify`] on a request that runs where its `command` says.
    fn classify_line(&self, req: &mut PermissionRequest) {
        let whole = self.classifier_tags(req);
        let mut classified = whole.is_some();
        let mut tags = whole.unwrap_or_default();

        let parts = match &req.command {
            Some(command) if command.commands.len() > 1 => command.commands.clone(),
            _ => Vec::new(),
        };
        let mut shared: Option<Vec<String>> = None;
        for part in parts {
            let mut single = req.clone();
            single.command = Some(CommandFacts::for_plain(part));
            let Some(part_tags) = self.classifier_tags(&single) else {
                shared = None;
                break;
            };
            shared = Some(match shared {
                None => part_tags,
                Some(tags) => tags
                    .into_iter()
                    .filter(|tag| part_tags.contains(tag))
                    .collect(),
            });
        }
        if let Some(shared) = shared {
            classified = true;
            tags.extend(shared);
        }

        for tag in tags {
            if !req.tags.contains(&tag) {
                req.tags.push(tag);
            }
        }
        if classified && let Some(command) = req.command.as_mut() {
            command.classified = true;
        }
    }

    /// Tags of every enabled classifier that matches `req` as it stands, or
    /// `None` when no classifier matches.
    fn classifier_tags(&self, req: &PermissionRequest) -> Option<Vec<String>> {
        let mut tags: Option<Vec<String>> = None;
        for classifier in self.commands.values() {
            if !classifier.enabled || self.disabled.contains(&classifier.id) {
                continue;
            }
            if classifier.matcher.matches(req) {
                let tags = tags.get_or_insert_with(Vec::new);
                for tag in &classifier.tags {
                    if !tags.contains(tag) {
                        tags.push(tag.clone());
                    }
                }
            }
        }
        tags
    }

    pub fn disable(&mut self, id: impl Into<String>) {
        let id = id.into();
        self.disabled_by.remove(&id);
        self.disabled.insert(id);
    }

    pub fn rule(&self, id: &str) -> Result<&PermissionRule> {
        self.rules
            .get(id)
            .ok_or_else(|| anyhow!("unknown rule: {id}"))
    }

    pub fn set_decider(&mut self, mode: &str, decider: std::sync::Arc<dyn ModeDecider>) {
        self.deciders.insert(mode.to_string(), decider);
    }

    pub fn decider(&self, mode: &str) -> Option<std::sync::Arc<dyn ModeDecider>> {
        self.deciders.get(mode).cloned()
    }

    pub fn mode_mut(&mut self, name: &str) -> Result<&mut PermissionMode> {
        self.modes
            .get_mut(name)
            .ok_or_else(|| anyhow!("unknown permission mode: {name}"))
    }

    /// Drop every launch-only mode, with its decider, owner and patch
    /// record. A session calls it once its config and plugins have loaded,
    /// unless the session is unlocked. Returns the names dropped, sorted.
    pub fn remove_launch_only_modes(&mut self) -> Vec<String> {
        let mut names: Vec<String> = self
            .modes
            .values()
            .filter(|mode| mode.launch_only)
            .map(|mode| mode.name.clone())
            .collect();
        names.sort();
        for name in &names {
            self.modes.remove(name);
            self.deciders.remove(name);
            self.owners.remove(&(EntryKind::Mode, name.clone()));
            self.patched_by.remove(name);
        }
        names
    }

    pub fn clear_modes(&mut self) {
        self.modes.clear();
        self.deciders.clear();
        self.owners.retain(|(kind, _), _| *kind != EntryKind::Mode);
        self.patched_by.clear();
    }

    pub fn clear_rules(&mut self) {
        self.rules.clear();
        self.checkpoints.clear();
        self.owners.retain(|(kind, _), _| *kind != EntryKind::Rule);
    }

    pub fn clear_commands(&mut self) {
        self.commands.clear();
        self.owners
            .retain(|(kind, _), _| *kind != EntryKind::Classifier);
    }

    /// Every mode, rule and classifier. The overlay stays: a project that
    /// clears the policy must not drop a deny the user wrote.
    pub fn clear_all(&mut self) {
        self.modes.clear();
        self.deciders.clear();
        self.rules.clear();
        self.checkpoints.clear();
        self.commands.clear();
        self.disabled.clear();
        self.disabled_by.clear();
        self.owners.clear();
        self.patched_by.clear();
    }

    pub fn mode(&self, name: &str) -> Result<&PermissionMode> {
        self.modes
            .get(name)
            .ok_or_else(|| anyhow!("unknown permission mode: {name}"))
    }

    /// Snapshot of all registered modes. Useful for callers that need
    /// to enumerate modes without holding the registry lock.
    pub fn modes_vec(&self) -> Vec<PermissionMode> {
        self.modes.values().cloned().collect()
    }

    pub fn evaluate_rules(
        &self,
        req: &PermissionRequest,
        mode_name: &str,
    ) -> Result<(PermissionEffect, Vec<RuleDecision>)> {
        let mode = self.mode(mode_name)?;
        let mut decisions = Vec::new();

        for rule_id in &mode.rule_ids {
            if self.disabled.contains(rule_id) {
                continue;
            }

            let rule = self
                .rules
                .get(rule_id)
                .ok_or_else(|| anyhow!("mode {mode_name} references unknown rule: {rule_id}"))?;

            if rule.enabled && rule.matcher.matches(req) {
                decisions.push(RuleDecision {
                    rule_id: rule.id.clone(),
                    effect: rule.effect,
                    reason: rule.reason.clone(),
                });
            }
        }

        Ok((mode.default_effect, decisions))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::decision::{PermissionEffect, combine_rule_decisions};
    use crate::permissions::request::{CwdFacts, PermissionCategory, PermissionRequest};
    use crate::permissions::tool_name::ToolName;
    use std::path::PathBuf;

    fn request() -> PermissionRequest {
        PermissionRequest {
            session_id: "s1".to_string(),
            mode: "dangerous".to_string(),
            tool: ToolName::Shell,
            category: PermissionCategory::Execute,
            cwd: CwdFacts {
                raw: PathBuf::from("/tmp/project"),
                canonical: PathBuf::from("/tmp/project"),
                inside_workspace: true,
            },
            command: None,
            resources: Vec::new(),
            tags: vec!["tool.shell".to_string()],
            reroot: None,
        }
    }

    #[test]
    fn registry_evaluates_every_rule_in_mode() {
        let mut registry = PermissionRegistry::default();
        registry.register_rule(PermissionRule {
            id: "allow-shell".to_string(),
            effect: PermissionEffect::Allow,
            matcher: RuleMatcher {
                tool: Some(ToolName::Shell),
                ..RuleMatcher::default()
            },
            reason: None,
            enabled: true,
        });
        registry.register_rule(PermissionRule {
            id: "deny-shell".to_string(),
            effect: PermissionEffect::Deny,
            matcher: RuleMatcher {
                tag: Some("tool.shell".to_string()),
                ..RuleMatcher::default()
            },
            reason: Some("shell blocked".to_string()),
            enabled: true,
        });
        registry.register_mode(PermissionMode {
            name: "allow".to_string(),
            label: "Allow".to_string(),
            description: None,
            default_effect: PermissionEffect::Allow,
            rule_ids: vec!["allow-shell".to_string(), "deny-shell".to_string()],
            standing_allows: true,
            repo_programs: true,
            auto_review: None,
            honor_tool_defaults: true,
            launch_only: false,
            inherit_env: false,
        });

        let (default_effect, rule_decisions) = registry
            .evaluate_rules(&request(), "allow")
            .expect("rules evaluate");
        let combined = combine_rule_decisions(&rule_decisions, default_effect);

        assert_eq!(combined.effect, PermissionEffect::Deny);
        assert_eq!(combined.matched_rules, vec!["deny-shell"]);
    }

    #[test]
    fn command_classifier_adds_tags_without_deciding() {
        let mut registry = PermissionRegistry::default();
        registry.register_command_classifier(CommandClassifier {
            id: "command.shell".to_string(),
            matcher: RuleMatcher {
                tool: Some(ToolName::Shell),
                ..RuleMatcher::default()
            },
            tags: vec!["shell.known".to_string()],
            enabled: true,
        });

        let mut req = request();
        registry.classify(&mut req);

        assert!(req.tags.iter().any(|tag| tag == "shell.known"));
    }

    fn make_rule(id: &str, effect: PermissionEffect) -> PermissionRule {
        PermissionRule {
            id: id.to_string(),
            effect,
            matcher: RuleMatcher::default(),
            reason: None,
            enabled: true,
        }
    }

    fn make_mode(name: &str, rule_ids: Vec<String>) -> PermissionMode {
        PermissionMode {
            name: name.to_string(),
            label: name.to_string(),
            description: None,
            default_effect: PermissionEffect::Allow,
            rule_ids,
            standing_allows: true,
            repo_programs: true,
            auto_review: None,
            honor_tool_defaults: true,
            launch_only: false,
            inherit_env: false,
        }
    }

    #[test]
    fn disabled_rule_is_skipped_in_evaluate_rules() {
        let mut registry = PermissionRegistry::default();
        registry.register_rule(make_rule("deny-all", PermissionEffect::Deny));
        registry.register_mode(make_mode("test", vec!["deny-all".to_string()]));
        registry.disable("deny-all");

        let (default, decisions) = registry.evaluate_rules(&request(), "test").expect("eval");
        assert!(decisions.is_empty());
        // default effect returned unaffected
        assert_eq!(default, PermissionEffect::Allow);
    }

    #[test]
    fn disabled_classifier_is_skipped_in_classify() {
        let mut registry = PermissionRegistry::default();
        registry.register_command_classifier(CommandClassifier {
            id: "cls.1".to_string(),
            matcher: RuleMatcher::default(),
            tags: vec!["added-tag".to_string()],
            enabled: true,
        });
        registry.disable("cls.1");

        let mut req = request();
        registry.classify(&mut req);

        assert!(!req.tags.iter().any(|t| t == "added-tag"));
    }

    #[test]
    fn unknown_rule_referenced_by_mode_produces_error() {
        let mut registry = PermissionRegistry::default();
        registry.register_mode(make_mode("m", vec!["no-such-rule".to_string()]));

        let result = registry.evaluate_rules(&request(), "m");
        assert!(result.is_err());
    }

    #[test]
    fn clear_rules_empties_rules_but_preserves_modes() {
        let mut registry = PermissionRegistry::default();
        registry.register_rule(make_rule("r1", PermissionEffect::Allow));
        registry.register_mode(make_mode("m", vec!["r1".to_string()]));
        registry.clear_rules();

        assert!(registry.rule("r1").is_err());
        assert!(registry.mode("m").is_ok());
    }

    #[test]
    fn clear_modes_empties_modes_but_preserves_rules() {
        let mut registry = PermissionRegistry::default();
        registry.register_rule(make_rule("r1", PermissionEffect::Allow));
        registry.register_mode(make_mode("m", vec!["r1".to_string()]));
        registry.clear_modes();

        assert!(registry.mode("m").is_err());
        assert!(registry.rule("r1").is_ok());
    }

    #[test]
    fn clear_commands_empties_classifiers_independently() {
        let mut registry = PermissionRegistry::default();
        registry.register_command_classifier(CommandClassifier {
            id: "cls.1".to_string(),
            matcher: RuleMatcher::default(),
            tags: vec!["x".to_string()],
            enabled: true,
        });
        registry.register_rule(make_rule("r1", PermissionEffect::Allow));
        registry.clear_commands();

        let mut req = request();
        registry.classify(&mut req);
        assert!(!req.tags.iter().any(|t| t == "x"));
        // Rule unaffected
        assert!(registry.rule("r1").is_ok());
    }

    #[test]
    fn clear_all_empties_everything() {
        let mut registry = PermissionRegistry::default();
        registry.register_rule(make_rule("r1", PermissionEffect::Allow));
        registry.register_mode(make_mode("m", vec!["r1".to_string()]));
        registry.register_command_classifier(CommandClassifier {
            id: "cls.1".to_string(),
            matcher: RuleMatcher::default(),
            tags: vec!["x".to_string()],
            enabled: true,
        });
        registry.clear_all();

        assert!(registry.rule("r1").is_err());
        assert!(registry.mode("m").is_err());
    }

    #[test]
    fn modes_vec_returns_all_registered_modes() {
        let mut registry = PermissionRegistry::default();
        registry.register_mode(make_mode("alpha", vec![]));
        registry.register_mode(make_mode("beta", vec![]));

        let mut names: Vec<String> = registry.modes_vec().into_iter().map(|m| m.name).collect();
        names.sort();
        assert_eq!(names, vec!["alpha", "beta"]);
    }

    #[test]
    fn removing_the_launch_only_modes_leaves_the_others_and_their_records() {
        let mut registry = PermissionRegistry::default();
        registry.register_mode(make_mode("regular", vec![]));
        registry.register_mode(PermissionMode {
            launch_only: true,
            ..make_mode("yolo", vec![])
        });
        registry.set_owner(EntryKind::Mode, "yolo", "user");
        registry.note_patch("yolo", "plugin:p");

        assert_eq!(registry.remove_launch_only_modes(), vec!["yolo"]);
        assert!(registry.mode("yolo").is_err());
        assert!(registry.mode("regular").is_ok());
        assert_eq!(registry.owner(EntryKind::Mode, "yolo"), HOST_OWNER);
        assert!(registry.patched_by("yolo").is_empty());
        assert!(registry.remove_launch_only_modes().is_empty());
    }

    #[test]
    fn mode_returns_err_for_unknown_name_containing_name_in_message() {
        let registry = PermissionRegistry::default();
        let err = registry.mode("ghost-mode").unwrap_err();
        assert!(err.to_string().contains("ghost-mode"));
    }

    #[test]
    fn register_rule_overwrites_existing_rule_with_same_id() {
        let mut registry = PermissionRegistry::default();
        registry.register_rule(make_rule("r1", PermissionEffect::Allow));
        registry.register_rule(make_rule("r1", PermissionEffect::Deny));

        let rule = registry.rule("r1").expect("rule exists");
        assert_eq!(rule.effect, PermissionEffect::Deny);
    }
    // ── Re-rooted classification ─────────────────────────────────────────────

    fn shell_request(
        command: &str,
        tags: &[&str],
        reroot: Option<crate::permissions::request::ShellReroot>,
    ) -> PermissionRequest {
        PermissionRequest {
            command: Some(crate::permissions::shell::analyze_shell_command(command)),
            tags: tags.iter().map(|tag| tag.to_string()).collect(),
            reroot,
            ..request()
        }
    }

    /// A classifier of `git log`, as the read-only catalog registers one.
    fn read_only_git_log(mut registry: PermissionRegistry) -> PermissionRegistry {
        registry.register_command_classifier(CommandClassifier {
            id: "command.ro-git-log".to_string(),
            matcher: RuleMatcher {
                command: Some(CommandMatcher {
                    program: Some("git".to_string()),
                    args: vec!["log".to_string()],
                    plain: true,
                    allow_extra_args: true,
                    ..CommandMatcher::default()
                }),
                ..RuleMatcher::default()
            },
            tags: vec!["effect.read_only".to_string()],
            enabled: true,
        });
        registry
    }

    #[test]
    fn a_re_rooted_call_is_classified_by_what_runs_where_it_runs() {
        let registry = read_only_git_log(PermissionRegistry::default());

        // `cd crates/x && git log`: the re-rooted tail is a `git log`.
        let mut req = shell_request(
            "cd crates/x && git log",
            &["tool.shell", SHELL_CD_INSIDE_TAG],
            Some(crate::permissions::request::ShellReroot {
                dir: PathBuf::from("/ws/crates/x"),
                facts: crate::permissions::shell::analyze_shell_command("git log"),
            }),
        );
        registry.classify(&mut req);
        assert!(
            req.tags.iter().any(|tag| tag == "effect.read_only"),
            "{:?}",
            req.tags
        );
        assert!(req.command.as_ref().expect("command").classified);

        // The same words with no re-root — the line as typed — vouch for
        // nothing: `cd` matches no classifier.
        let mut whole = shell_request("cd crates/x && git log", &["tool.shell"], None);
        registry.classify(&mut whole);
        assert!(
            !whole.tags.iter().any(|tag| tag == "effect.read_only"),
            "{:?}",
            whole.tags
        );

        // A workdir inside the roots re-roots the whole line, and a leading
        // `cd` in it still vouches for nothing.
        let mut with_cd = shell_request(
            "cd .. && git log",
            &["tool.shell", SHELL_WORKDIR_TAG, SHELL_CD_INSIDE_TAG],
            Some(crate::permissions::request::ShellReroot {
                dir: PathBuf::from("/ws/crates/x"),
                facts: crate::permissions::shell::analyze_shell_command("cd .. && git log"),
            }),
        );
        registry.classify(&mut with_cd);
        assert!(
            !with_cd.tags.iter().any(|tag| tag == "effect.read_only"),
            "{:?}",
            with_cd.tags
        );
    }

    #[test]
    fn a_workdir_call_without_a_re_root_stays_unclassified() {
        let registry = read_only_git_log(PermissionRegistry::default());
        let mut req = shell_request("git log", &["tool.shell", SHELL_WORKDIR_TAG], None);
        registry.classify(&mut req);
        assert!(
            !req.tags.iter().any(|tag| tag == "effect.read_only"),
            "{:?}",
            req.tags
        );
    }

    // ── The read deny list ───────────────────────────────────────────────────

    #[test]
    fn the_read_deny_list_defaults_layers_and_never_shrinks_from_below() {
        let registry = PermissionRegistry::default();
        assert_eq!(
            registry.read_deny_globs(),
            rb_schema::config_permissions::default_read_deny()
        );

        // The user's list replaces the base.
        let mut registry = PermissionRegistry::default();
        registry.set_read_deny(vec!["~/mine/**".to_string()]);
        assert_eq!(registry.read_deny_globs(), vec!["~/mine/**".to_string()]);

        // A project's or plugin's only adds, even over the user's list.
        registry.add_read_deny(vec!["/srv/keys/**".to_string()]);
        assert_eq!(
            registry.read_deny_globs(),
            vec!["~/mine/**".to_string(), "/srv/keys/**".to_string()]
        );
        registry.add_read_deny(vec!["~/mine/**".to_string()]);
        assert_eq!(registry.read_deny_globs().len(), 2, "no duplicates");
    }
}
