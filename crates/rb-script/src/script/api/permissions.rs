//! `rb.permissions` (`lua-api.md` 9): modes, rules and command classifiers,
//! who registered each, and the grant a plugin needs to loosen what another
//! owner set (plugins 6.4).
//!
//! A plugin registers rules and classifiers under its own `<plugin>.` ids
//! and emits only its own tags. Anything that lets through what another
//! owner's policy stopped needs the `permission_allow` grant: an allow rule,
//! another owner's tag, a mode that allows by default, an edit of another
//! owner's mode that is not plain tightening, disabling another owner's ask
//! or deny rule or classifier. Every such act on another owner's entry is
//! recorded as an override. The user's own files are unrestricted.

use super::authority::{Caller, record_override};
use anyhow::{Result, anyhow};
use mlua::{FromLua, Lua, Table, Value};
use rb_lua::doc::{FnDoc, Phase, bind};
use rb_schema::auto_review::AutoReviewConfig;
use rb_schema::plugin::GrantKind;
use rb_tools::permissions::constants::{
    EFFECT_ALLOW, EFFECT_ASK, EFFECT_DENY, EFFECT_PASS, FIELD_COMMAND, REGISTRY_LOCK_POISONED,
};
use rb_tools::permissions::{
    CommandClassifier, CommandMatcher, EntryKind, PathMatcher, PermissionEffect, PermissionMode,
    PermissionRegistry, PermissionRule, RuleLayer, RuleMatcher, ToolName,
};
use std::fmt::Display;
use std::sync::{Arc, Mutex};

// Convert mlua::Error to anyhow::Error explicitly (mlua::Error is not Send+Sync).
fn lua_err(e: mlua::Error) -> anyhow::Error {
    anyhow!("{e}")
}

// Standard error for a poisoned registry mutex (a thread panicked while holding
// the lock). Used uniformly across every `reg.lock()` site.
fn lock_poisoned<E: Display>(e: E) -> mlua::Error {
    mlua::Error::RuntimeError(format!("{REGISTRY_LOCK_POISONED}: {e}"))
}

// Fetch an optional value from a Lua table, treating both `nil` and any
// conversion error as "absent". Mirrors the `.get(..).ok().flatten()` idiom.
fn lua_get_optional<T: FromLua>(tbl: &Table, field: &str) -> Option<T> {
    tbl.get::<Option<T>>(field).ok().flatten()
}

// Fetch a required value from a Lua table, raising `missing_msg` when the field
// is absent or of the wrong type.
fn lua_get_required<T: FromLua>(tbl: &Table, field: &str, missing_msg: &str) -> mlua::Result<T> {
    tbl.get(field)
        .map_err(|_| mlua::Error::RuntimeError(missing_msg.to_string()))
}

// Parse an optional Lua array-of-strings field. A missing (`nil`) field yields
// an empty vector; a present non-array value raises an error.
fn parse_lua_string_array(tbl: &Table, field: &str) -> mlua::Result<Vec<String>> {
    match tbl.get::<Value>(field)? {
        Value::Table(arr) => {
            let mut out = Vec::new();
            for entry in arr.sequence_values::<String>() {
                out.push(entry.map_err(|e| {
                    mlua::Error::RuntimeError(format!("{field} entry must be a string: {e}"))
                })?);
            }
            Ok(out)
        }
        Value::Nil => Ok(Vec::new()),
        other => Err(mlua::Error::RuntimeError(format!(
            "{field} must be an array, got {:?}",
            other.type_name()
        ))),
    }
}

// Map a `PermissionEffect` to its canonical lowercase Lua spelling.
fn effect_label(effect: PermissionEffect) -> &'static str {
    match effect {
        PermissionEffect::Allow => EFFECT_ALLOW,
        PermissionEffect::Ask => EFFECT_ASK,
        PermissionEffect::Deny => EFFECT_DENY,
        PermissionEffect::Pass => EFFECT_PASS,
    }
}

// Parse a case-insensitive effect string into PermissionEffect.
fn parse_effect(s: &str) -> Result<PermissionEffect> {
    match s.to_lowercase().as_str() {
        EFFECT_ALLOW => Ok(PermissionEffect::Allow),
        EFFECT_ASK => Ok(PermissionEffect::Ask),
        EFFECT_DENY => Ok(PermissionEffect::Deny),
        EFFECT_PASS => Ok(PermissionEffect::Pass),
        other => Err(anyhow!(
            "unknown permission effect {:?}; expected allow|ask|deny|pass",
            other
        )),
    }
}

// Keys of a CommandMatcher table. A `match` table carrying any of them is the
// flat command form rather than a RuleMatcher (tool/tag/command).
const COMMAND_MATCHER_KEYS: &[&str] = &[
    "raw",
    "program",
    "args",
    "allow_extra_args",
    "no_pipe",
    "no_redirect",
    "no_subshell",
    "plain",
    "deny_args",
    "deny_text",
    "allow_args",
    "allow_positional",
    "require_args",
];

fn parse_command_matcher(tbl: &Table) -> Result<CommandMatcher> {
    let program: Option<String> = lua_get_optional(tbl, "program");
    let allow_extra_args: bool = tbl.get("allow_extra_args").unwrap_or(false);
    let no_pipe: bool = tbl.get("no_pipe").unwrap_or(false);
    let no_redirect: bool = tbl.get("no_redirect").unwrap_or(false);
    let no_subshell: bool = tbl.get("no_subshell").unwrap_or(false);
    let plain: bool = tbl.get("plain").unwrap_or(false);
    let allow_positional: bool = tbl.get("allow_positional").unwrap_or(false);

    let args: Vec<String> = parse_lua_string_array(tbl, "args").map_err(lua_err)?;
    let deny_args: Vec<String> = parse_lua_string_array(tbl, "deny_args").map_err(lua_err)?;
    let deny_text: Vec<String> = parse_lua_string_array(tbl, "deny_text").map_err(lua_err)?;
    let allow_args: Vec<String> = parse_lua_string_array(tbl, "allow_args").map_err(lua_err)?;
    let require_args: Vec<String> = parse_lua_string_array(tbl, "require_args").map_err(lua_err)?;
    // An exact command line, as a card answer "allow this command" records
    // it. The other fields of such a matcher are not read.
    let raw: Option<String> = match tbl.get::<Value>("raw") {
        Ok(Value::String(raw)) => Some(raw.to_str().map_err(lua_err)?.trim().to_string()),
        Ok(Value::Nil) | Err(_) => None,
        Ok(other) => {
            return Err(anyhow!(
                "command.raw must be a string, got {}",
                other.type_name()
            ));
        }
    };

    // `allow_args = {}` would read as "no filter" and accept every argument,
    // the opposite of what an empty allowlist says. Refuse it rather than
    // guess.
    if allow_args.is_empty() && matches!(tbl.get::<Value>("allow_args"), Ok(Value::Table(_))) {
        return Err(anyhow!(
            "allow_args must list at least one argument; omit it to accept any"
        ));
    }
    if allow_positional && allow_args.is_empty() {
        return Err(anyhow!("allow_positional needs allow_args"));
    }

    Ok(CommandMatcher {
        program,
        args,
        allow_extra_args,
        no_pipe,
        no_redirect,
        no_subshell,
        plain,
        deny_args,
        deny_text,
        allow_args,
        allow_positional,
        require_args,
        raw,
    })
}

// Heuristic: does this table look like a flat CommandMatcher
// (program/args/no_pipe/...) rather than a RuleMatcher (tool/tag/cwd/command)?
fn looks_like_flat_command(tbl: &Table) -> bool {
    COMMAND_MATCHER_KEYS
        .iter()
        .any(|key| tbl.contains_key(*key).unwrap_or(false))
}

// Parse the `match` table for rb.permissions.command. Accepts:
//   - flat command shape: { program = "ls", args = {...}, no_pipe = true }
//   - flat command shape with constraints: { program = "ls", tool = "shell" }
//   - nested rule-matcher shape: { command = { program = "ls", ... }, tool = "shell" }
//   - empty table (matches everything)
//
// The flat form is what the design doc shows; the nested form mirrors `rule.when`.
// Both produce a `RuleMatcher`. We always parse the rule-matcher fields
// (tool/tag/cwd/command) first so that constraints co-present with flat command
// keys are honored rather than silently dropped; the flat command keys are then
// folded into `command` when no nested `command = {...}` was supplied.
fn parse_classifier_match(tbl: &Table) -> Result<RuleMatcher> {
    let mut matcher = parse_rule_matcher(tbl)?;
    if matcher.command.is_none() && looks_like_flat_command(tbl) {
        matcher.command = Some(parse_command_matcher(tbl)?);
    }
    Ok(matcher)
}

// Parse RuleMatcher from a Lua table (the `when` field shape on rules).
fn parse_rule_matcher(tbl: &Table) -> Result<RuleMatcher> {
    // Lua users still write `tool = "shell"`; the Rust-internal storage is the
    // parsed `ToolName`. Unknown / future tool names parse to `Other` and still
    // match, so the Lua-facing rule API stays string-based and forward-compatible.
    let tool: Option<String> = lua_get_optional(tbl, "tool");
    let tool = tool.map(|s| ToolName::from_str(&s));
    let tag: Option<String> = lua_get_optional(tbl, "tag");
    let not_tag: Option<String> = lua_get_optional(tbl, "not_tag");
    let domain: Option<String> = lua_get_optional(tbl, "domain");

    let command: Option<CommandMatcher> = match tbl.get::<Value>(FIELD_COMMAND) {
        Ok(Value::Table(cmd_tbl)) => Some(parse_command_matcher(&cmd_tbl)?),
        Ok(Value::Function(_)) => {
            return Err(anyhow!(
                "command match function is not supported in this version"
            ));
        }
        Ok(Value::Nil) | Err(_) => None,
        Ok(other) => {
            return Err(anyhow!(
                "rule.when.command must be a table, got {:?}",
                other.type_name()
            ));
        }
    };

    let path = match tbl.get::<Value>("path") {
        Ok(Value::Nil) | Err(_) => None,
        Ok(value) => Some(parse_path_matcher(value)?),
    };

    Ok(RuleMatcher {
        tool,
        tag,
        not_tag,
        command,
        path,
        domain,
    })
}

/// `path = "~/notes"`: every path of the request inside that directory,
/// read or written. `path = { inside = "~/notes", write = false }`: reads
/// only. The directory is absolute or starts with `~/`, and is resolved as
/// the request's paths are, links and all.
fn parse_path_matcher(value: Value) -> Result<PathMatcher> {
    let (inside, write) = match value {
        Value::String(dir) => (dir.to_str().map_err(lua_err)?.to_string(), true),
        Value::Table(tbl) => {
            for pair in tbl.pairs::<Value, Value>() {
                let (key, _) = pair.map_err(lua_err)?;
                let known = matches!(&key, Value::String(k) if matches!(k.to_str().map(|k| k.to_string()).as_deref(), Ok("inside" | "write")));
                if !known {
                    return Err(anyhow!("path takes inside and write, not {key:?}"));
                }
            }
            let inside: String = tbl
                .get::<Option<String>>("inside")
                .map_err(lua_err)?
                .ok_or_else(|| anyhow!("path.inside is required"))?;
            let write: bool = tbl
                .get::<Option<bool>>("write")
                .map_err(lua_err)?
                .unwrap_or(true);
            (inside, write)
        }
        other => {
            return Err(anyhow!(
                "path must be a directory or {{ inside =, write = }}, got {}",
                other.type_name()
            ));
        }
    };
    let dir = rb_tools::scope::expand_home(inside.trim());
    if !dir.is_absolute() {
        return Err(anyhow!("path {inside:?} must be absolute or start with ~/"));
    }
    let dir = rb_tools::scope::canonicalize_lenient(&dir).unwrap_or(dir);
    Ok(PathMatcher { inside: dir, write })
}

/// The bundled plugin that holds the default policy. It keeps the unprefixed
/// rule and classifier ids of today's catalog and owns the `effect.*` and
/// `cmd.*` tag families (plugins 1.3).
pub const POLICY_PLUGIN: &str = "permissions";

type Registry = Arc<Mutex<PermissionRegistry>>;

fn fail(what: &str, reason: impl Display) -> mlua::Error {
    mlua::Error::RuntimeError(format!("{what}: {reason}"))
}

fn locked<'a>(
    registry: &'a Registry,
) -> mlua::Result<std::sync::MutexGuard<'a, PermissionRegistry>> {
    registry.lock().map_err(lock_poisoned)
}

/// Refuse a key of `tbl` that `allowed` does not list: a typo never drops a
/// field silently.
/// The Tier-0 classes of `allow`, each the rule the mode lists. `false`
/// drops it. `true` adds it where it is not a default. A list of programs
/// for `dev_shell` turns the rule on and leaves only those programs'
/// dev entries enabled.
fn apply_allow(
    r: &mut PermissionRegistry,
    mode: &mut PermissionMode,
    allow: &Table,
) -> mlua::Result<()> {
    const WHAT: &str = "rb.opt.permissions";
    const CLASSES: [(&str, &[&str]); 4] = [
        ("read_only_shell", &["rule.allow-read-only-shell"]),
        ("dev_shell", &["rule.auto-allow-dev-shell"]),
        (
            "workspace_write",
            &["rule.auto-allow-write-file", "rule.auto-allow-edit-file"],
        ),
        ("read_anywhere", &["rule.auto-allow-read-anywhere"]),
    ];
    let valid: Vec<&str> = CLASSES.iter().map(|(class, _)| *class).collect();
    for pair in allow.pairs::<Value, Value>() {
        let (key, _) = pair?;
        let known = matches!(&key, Value::String(k) if valid.contains(&&*k.to_string_lossy()));
        if !known {
            return Err(fail(
                WHAT,
                format!(
                    "unknown allow class {key:?}; the classes are {}",
                    valid.join(", ")
                ),
            ));
        }
    }
    for (class, rules) in CLASSES {
        let on = match allow.get::<Value>(class)? {
            Value::Nil => continue,
            Value::Boolean(on) => on,
            Value::Table(programs) if class == "dev_shell" => {
                let mut names = Vec::new();
                for program in programs.sequence_values::<String>() {
                    names.push(program?);
                }
                for classifier in r.classifiers_vec() {
                    let Some(program) = classifier
                        .matcher
                        .command
                        .as_ref()
                        .and_then(|c| c.program.as_deref())
                    else {
                        continue;
                    };
                    if classifier.id.starts_with("command.dev-")
                        && !names.iter().any(|n| n == program)
                    {
                        r.disable_by(&classifier.id, "user");
                    }
                }
                true
            }
            _ => {
                return Err(fail(
                    WHAT,
                    format!(
                        "allow.{class} must be true or false{}",
                        if class == "dev_shell" {
                            ", or a list of programs"
                        } else {
                            ""
                        }
                    ),
                ));
            }
        };
        for id in rules {
            if !on {
                mode.rule_ids.retain(|existing| existing != id);
            } else if !mode.rule_ids.iter().any(|existing| existing == id) {
                // Keep the rule where the default list has it: before the
                // mode's closing asks.
                let at = mode
                    .rule_ids
                    .iter()
                    .position(|existing| existing.starts_with("rule.ask-"))
                    .unwrap_or(mode.rule_ids.len());
                mode.rule_ids.insert(at, (*id).to_string());
            }
        }
    }
    Ok(())
}

fn check_keys(tbl: &Table, allowed: &[&str], what: &str) -> mlua::Result<()> {
    for pair in tbl.pairs::<Value, Value>() {
        let (key, _) = pair?;
        let name = match &key {
            Value::String(name) => name.to_str()?.to_string(),
            other => {
                return Err(fail(
                    what,
                    format!("unknown key of type {}", other.type_name()),
                ));
            }
        };
        if !allowed.contains(&name.as_str()) {
            return Err(fail(what, format!("unknown key {name:?}")));
        }
    }
    Ok(())
}

/// A plugin registers ids under its own name: `<plugin>.<name>`. The
/// policy plugin keeps its unprefixed ids.
fn check_id(caller: &Caller, what: &str, id: &str) -> mlua::Result<()> {
    let Some(plugin) = caller.plugin() else {
        return Ok(());
    };
    if plugin == POLICY_PLUGIN {
        return Ok(());
    }
    match id
        .strip_prefix(plugin)
        .and_then(|rest| rest.strip_prefix('.'))
    {
        Some(name) if crate::plugins::valid_name_part(name) => Ok(()),
        _ => Err(fail(
            what,
            format!(
                "id {id:?} must be {plugin}.<name>, with only a-z, 0-9, _, . and - in the name"
            ),
        )),
    }
}

/// The tag families the policy plugin owns, whatever another plugin is
/// named (plugins 1.3).
pub const POLICY_TAG_FAMILIES: &[&str] = &["cmd", "effect"];

/// Who owns tag `tag`: the policy plugin for its families, the host for
/// the facts it tags requests with (`HOST_TAG_FAMILIES`) and for a tag of
/// no plugin, else the plugin its family names.
fn tag_owner(lua: &Lua, tag: &str) -> String {
    use rb_tools::permissions::{HOST_OWNER, HOST_TAG_FAMILIES, tag_family};
    match tag_family(tag) {
        Some(family) if POLICY_TAG_FAMILIES.contains(&family) => format!("plugin:{POLICY_PLUGIN}"),
        Some(family)
            if !HOST_TAG_FAMILIES.contains(&family)
                && rb_lua::plugin_api::PluginApi::of(lua)
                    .info(family)
                    .is_some() =>
        {
            format!("plugin:{family}")
        }
        _ => HOST_OWNER.to_string(),
    }
}

/// Whether plugin `plugin` owns tag `tag`. The reserved families are
/// checked first: a plugin's name never makes it the owner of the policy's
/// or the host's tags.
fn owns_tag(plugin: &str, tag: &str) -> bool {
    use rb_tools::permissions::{HOST_TAG_FAMILIES, tag_family};
    match tag_family(tag) {
        Some(family) if POLICY_TAG_FAMILIES.contains(&family) => plugin == POLICY_PLUGIN,
        Some(family) => family == plugin && !HOST_TAG_FAMILIES.contains(&family),
        None => false,
    }
}

/// Refuse what loosens another owner's policy without `permission_allow`.
fn need_allow_grant(lua: &Lua, caller: &Caller, what: &str, act: &str) -> mlua::Result<()> {
    match caller.lacking(lua, GrantKind::PermissionAllow, None) {
        Some(plugin) => Err(fail(
            what,
            format!("plugin {plugin} {act}, which needs the permission_allow grant"),
        )),
        None => Ok(()),
    }
}

/// Register `rule` for `caller`: the id is checked, an allow rule needs the
/// grant, and a plugin never takes over another owner's id.
fn add_rule(
    lua: &Lua,
    registry: &Registry,
    caller: &Caller,
    what: &str,
    rule: PermissionRule,
) -> mlua::Result<()> {
    check_id(caller, what, &rule.id)?;
    if rule.effect == PermissionEffect::Allow {
        need_allow_grant(
            lua,
            caller,
            what,
            &format!("registers the allow rule {}", rule.id),
        )?;
    }
    let mut reg = locked(registry)?;
    let owner = caller.key();
    if !caller.is_unrestricted() && reg.has_rule(&rule.id) {
        let holder = reg.owner(EntryKind::Rule, &rule.id);
        if holder != owner {
            return Err(fail(
                what,
                format!("rule {} is registered by {holder}", rule.id),
            ));
        }
    }
    let id = rule.id.clone();
    reg.register_rule(rule);
    reg.set_owner(EntryKind::Rule, &id, &owner);
    Ok(())
}

fn parse_effect_value(value: Value, what: &str) -> mlua::Result<PermissionEffect> {
    match value {
        Value::String(s) => parse_effect(&s.to_str()?).map_err(|e| fail(what, e)),
        Value::Function(_) => Err(fail(what, "effect must be a string")),
        Value::Nil => Err(fail(what, "effect is required")),
        other => Err(fail(
            what,
            format!("effect must be a string, got {}", other.type_name()),
        )),
    }
}

fn parse_when(tbl: &Table, what: &str) -> mlua::Result<RuleMatcher> {
    match tbl.get::<Value>("when")? {
        Value::Table(when) => parse_rule_matcher(&when).map_err(|e| fail(what, e)),
        Value::Nil => Ok(RuleMatcher::default()),
        other => Err(fail(
            what,
            format!("when must be a table, got {}", other.type_name()),
        )),
    }
}

/// A rule from its spec table. `effect` is the table's own unless a mode
/// handle method fixes it.
fn parse_rule(
    tbl: &Table,
    effect: Option<PermissionEffect>,
    what: &str,
) -> mlua::Result<PermissionRule> {
    let keys: &[&str] = match effect {
        Some(_) => &["id", "when", "reason", "checkpoint"],
        None => &["id", "effect", "when", "reason", "checkpoint"],
    };
    check_keys(tbl, keys, what)?;
    let id: String = match tbl.get::<Value>("id")? {
        Value::String(id) => id.to_str()?.to_string(),
        _ => return Err(fail(what, "id is required")),
    };
    let effect = match effect {
        Some(effect) => effect,
        None => parse_effect_value(tbl.get("effect")?, what)?,
    };
    Ok(PermissionRule {
        id,
        effect,
        matcher: parse_when(tbl, what)?,
        reason: lua_get_optional(tbl, "reason"),
        enabled: true,
    })
}

/// `checkpoint = true` on a rule's spec: an ask the user answers each time,
/// which no allow of the overlay and no card answer settles.
fn checkpoint_of(tbl: &Table, what: &str) -> mlua::Result<bool> {
    match tbl.get::<Value>("checkpoint")? {
        Value::Nil => Ok(false),
        Value::Boolean(on) => Ok(on),
        other => Err(fail(
            what,
            format!("checkpoint must be a boolean, got {}", other.type_name()),
        )),
    }
}

/// A project file may add rules and modes and change its own entries. It
/// may not clear, disable or redefine what the user or the runtime holds.
/// Such a call is an error of the line that made it, and the rest of the
/// file runs. Returns whether the call was refused.
fn project_refuses(lua: &Lua, caller: &Caller, what: &str, why: impl Display) -> bool {
    if !matches!(caller.owner(), rb_lua::Owner::Project) {
        return false;
    }
    super::problems::ConfigProblems::here(
        lua,
        format!("{what}: {why}. A project adds rules and modes and changes only its own"),
    );
    true
}

/// The prefix of the ids a project registers: its rules, classifiers and
/// modes. The runtime registers its own after the project's files run, so an
/// id the project took first would keep the runtime's from loading.
pub const PROJECT_ID_PREFIX: &str = "project.";

/// Whether `matcher` names what it lets through: a tool, a tag, a domain, a
/// path, or a command by its program or line. An empty `when`, or `not_tag`
/// alone, matches every call but a few.
fn names_what(matcher: &RuleMatcher) -> bool {
    matcher.tool.is_some()
        || matcher.tag.is_some()
        || matcher.domain.is_some()
        || matcher.path.is_some()
        || matcher
            .command
            .as_ref()
            .is_some_and(|command| command.program.is_some() || command.raw.is_some())
}

/// [`project_refuses`] for a project's allow rule that names nothing it
/// lets through: in a mode of its own it would run every call.
fn project_allows_everything(
    lua: &Lua,
    caller: &Caller,
    what: &str,
    rule: &PermissionRule,
) -> bool {
    rule.effect == PermissionEffect::Allow
        && !names_what(&rule.matcher)
        && project_refuses(
            lua,
            caller,
            what,
            format!(
                "the allow rule {} names nothing it lets through; give tool, tag, command, \
                 domain or path",
                rule.id
            ),
        )
}

/// [`project_refuses`] for an entry `id` of `kind` the project may not
/// register or change: one outside its `project.` ids, or one another owner
/// holds.
fn project_may_not_take(
    lua: &Lua,
    registry: &Registry,
    caller: &Caller,
    what: &str,
    kind: EntryKind,
    id: &str,
) -> mlua::Result<bool> {
    if !matches!(caller.owner(), rb_lua::Owner::Project) {
        return Ok(false);
    }
    if !id.starts_with(PROJECT_ID_PREFIX) {
        return Ok(project_refuses(
            lua,
            caller,
            what,
            format!("{id} is not a project id; a project's ids start with {PROJECT_ID_PREFIX}"),
        ));
    }
    let holder = {
        let r = locked(registry)?;
        let registered = match kind {
            EntryKind::Rule => r.has_rule(id),
            EntryKind::Classifier => r.classifier(id).is_some(),
            EntryKind::Mode => r.mode(id).is_ok(),
        };
        registered.then(|| r.owner(kind, id).to_string())
    };
    Ok(match holder {
        Some(holder) if holder != "project" => {
            project_refuses(lua, caller, what, format!("{id} is {holder}'s"))
        }
        _ => false,
    })
}

fn install(lua: &Lua, registry: Registry) -> mlua::Result<()> {
    let perms = super::super::namespace(lua, "permissions")?;
    bind_register_rule(lua, &perms, &registry)?;
    bind_register_classifier(lua, &perms, &registry)?;
    bind_options(lua);
    bind_register_mode(lua, &perms, &registry)?;
    bind_get_mode(lua, &perms, &registry)?;
    bind_switches(lua, &perms, &registry)?;
    bind_lists(lua, &perms, &registry)?;
    bind_clears(lua, &perms, &registry)?;
    bind_overlay(lua, &perms, &registry)?;
    Ok(())
}

/// Check the fields of a rule of the overlay strictly: every field is
/// known and of its type, a list only where the matcher takes one, and at
/// least one field says what to match.
fn check_overlay(tbl: &Table, effect: PermissionEffect) -> std::result::Result<(), String> {
    let mut matchers = 0;
    // What an allow names: a field that says what to let through. `not_tag`
    // says only what not to, and a command needs its program or line.
    let mut positive = 0;
    for (key, value) in fields(tbl, "the rule")? {
        match key.as_str() {
            "tool" | "tag" | "domain" => {
                expect_string(&key, &value)?;
                matchers += 1;
                positive += 1;
            }
            "not_tag" => {
                expect_string(&key, &value)?;
                matchers += 1;
            }
            "reason" => expect_string(&key, &value)?,
            "command" => {
                check_command(&value)?;
                matchers += 1;
                if let Value::Table(command) = &value
                    && (command.contains_key("program").unwrap_or(false)
                        || command.contains_key("raw").unwrap_or(false))
                {
                    positive += 1;
                } else if effect == PermissionEffect::Allow {
                    return Err(
                        "an allow's command names its program or its line: give command.program \
                         or command.raw"
                            .to_string(),
                    );
                }
            }
            "path" => {
                check_path(&value)?;
                matchers += 1;
                positive += 1;
            }
            other => {
                return Err(format!(
                    "unknown field {other:?}; a rule takes tool, tag, not_tag, command, domain, \
                     path and reason"
                ));
            }
        }
    }
    if matchers == 0 {
        return Err(
            "the rule names nothing to match: give tool, tag, not_tag, command, domain or path"
                .to_string(),
        );
    }
    if effect == PermissionEffect::Allow && positive == 0 {
        return Err(
            "an allow names what it lets through: give tool, tag, command, domain or path; \
             not_tag alone allows everything else"
                .to_string(),
        );
    }
    Ok(())
}

/// The fields of `tbl`, every key a name.
fn fields(tbl: &Table, what: &str) -> std::result::Result<Vec<(String, Value)>, String> {
    let mut out = Vec::new();
    for pair in tbl.pairs::<Value, Value>() {
        let (key, value) = pair.map_err(|e| e.to_string())?;
        let Value::String(key) = key else {
            return Err(format!(
                "{what} has a key of type {}, which is no field",
                key.type_name()
            ));
        };
        out.push((key.to_str().map_err(|e| e.to_string())?.to_string(), value));
    }
    Ok(out)
}

fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Table(_) => "table (a list?)",
        other => other.type_name(),
    }
}

fn expect_string(name: &str, value: &Value) -> std::result::Result<(), String> {
    match value {
        Value::String(_) => Ok(()),
        other => Err(format!("{name} must be a string, not a {}", kind_of(other))),
    }
}

fn expect_bool(name: &str, value: &Value) -> std::result::Result<(), String> {
    match value {
        Value::Boolean(_) => Ok(()),
        other => Err(format!(
            "{name} must be a boolean, not a {}",
            kind_of(other)
        )),
    }
}

/// A list of strings: keys 1..n, nothing else.
fn expect_string_list(name: &str, value: &Value) -> std::result::Result<(), String> {
    let Value::Table(list) = value else {
        return Err(format!(
            "{name} must be a list of strings, not a {}",
            value.type_name()
        ));
    };
    let count = list.pairs::<Value, Value>().count();
    if count != list.raw_len() {
        return Err(format!("{name} must be a list, with no named keys"));
    }
    for item in list.sequence_values::<Value>() {
        let item = item.map_err(|e| e.to_string())?;
        if !matches!(item, Value::String(_)) {
            return Err(format!(
                "{name} must list strings, not a {}",
                kind_of(&item)
            ));
        }
    }
    Ok(())
}

fn check_command(value: &Value) -> std::result::Result<(), String> {
    let Value::Table(tbl) = value else {
        return Err(format!(
            "command must be a table of matcher fields, not a {}",
            value.type_name()
        ));
    };
    for (key, value) in fields(tbl, "command")? {
        match key.as_str() {
            "raw" | "program" => expect_string(&format!("command.{key}"), &value)?,
            "args" | "deny_args" | "deny_text" | "allow_args" | "require_args" => {
                expect_string_list(&format!("command.{key}"), &value)?
            }
            "allow_extra_args" | "no_pipe" | "no_redirect" | "no_subshell" | "plain"
            | "allow_positional" => expect_bool(&format!("command.{key}"), &value)?,
            other => return Err(format!("command has no field {other:?}")),
        }
    }
    Ok(())
}

fn check_path(value: &Value) -> std::result::Result<(), String> {
    match value {
        Value::String(_) => Ok(()),
        Value::Table(tbl) => {
            let mut inside = false;
            for (key, value) in fields(tbl, "path")? {
                match key.as_str() {
                    "inside" => {
                        expect_string("path.inside", &value)?;
                        inside = true;
                    }
                    "write" => expect_bool("path.write", &value)?,
                    other => return Err(format!("path has no field {other:?}")),
                }
            }
            if inside {
                Ok(())
            } else {
                Err("path.inside is required".to_string())
            }
        }
        other => Err(format!(
            "path must be a directory or {{ inside =, write = }}, not a {}",
            other.type_name()
        )),
    }
}

/// The layer of the config file that is running, for a rule of the overlay.
fn overlay_layer(lua: &Lua, caller: &Caller) -> Option<RuleLayer> {
    use rb_lua::plugin_spec::{SpecApi, SpecLayer};
    match (caller.owner(), SpecApi::of(lua).layer()) {
        (rb_lua::Owner::User, _) => Some(RuleLayer::User),
        (rb_lua::Owner::Project, Some(SpecLayer::ProjectLocal)) => Some(RuleLayer::ProjectLocal),
        (rb_lua::Owner::Project, _) => Some(RuleLayer::Project),
        _ => None,
    }
}

/// `rb.permissions.allow`, `ask` and `deny`: rules that hold in every mode,
/// written by the user's or a trusted project's config.
fn bind_overlay(lua: &Lua, perms: &Table, registry: &Registry) -> mlua::Result<()> {
    for (name, effect, what) in [
        (
            "allow",
            PermissionEffect::Allow,
            "Run the calls the rule matches without asking, in every mode. A deny anywhere still \
             wins, and so does a deny rule of the mode. A project's allow holds only while the \
             project is trusted, since its files run only then.",
        ),
        (
            "ask",
            PermissionEffect::Ask,
            "Ask before the calls the rule matches, in every mode, the dangerous mode included. An \
             ask beats every allow and every card answer; a deny beats it.",
        ),
        (
            "deny",
            PermissionEffect::Deny,
            "Refuse the calls the rule matches, in every mode, the dangerous mode included. A deny \
             beats every allow and ask, wherever each was written, and no card answer opens it.",
        ),
    ] {
        let reg = registry.clone();
        let path = format!("rb.permissions.{name}");
        let doc = FnDoc::sig(
            &path,
            "fun(rule: { tool: string?, tag: string?, not_tag: string?, command: table?, domain: string?, path: string|table?, reason: string? })",
            &format!(
                "{what} The rule takes the matcher fields of a mode's rules: `tool`, `tag`, \
                 `not_tag`, `command` (`{{ program =, args =, allow_extra_args = }}` or \
                 `{{ raw = \"exact line\" }}`), `domain` (a web_fetch host), `path` (a directory, \
                 or `{{ inside =, write = }}`). An MCP server's tools carry the tag \
                 `mcp.server.<name>`. The user's init.lua, a trusted project's .rustbucket/init.lua and \
                 .rustbucket/init.local.lua; `/permissions` lists each with its file and line."
            ),
        )
        .phase(Phase::Reg);
        bind(lua, perms, doc, move |lua, tbl: Table| {
            let caller = Caller::registering(lua, &path)?;
            let Some(layer) = overlay_layer(lua, &caller) else {
                return Err(fail(
                    &path,
                    "it is for the user's and a project's config files; a plugin registers \
                     its rules with rb.permissions.register_rule",
                ));
            };
            // A field of the wrong type would read as absent and match more
            // than the user wrote: the rule is left out, as an error of the
            // line, and the rest of the file runs.
            let matcher = check_overlay(&tbl, effect)
                .and_then(|()| parse_rule_matcher(&tbl).map_err(|e| e.to_string()));
            let matcher = match matcher {
                Ok(matcher) => matcher,
                Err(why) => {
                    super::problems::ConfigProblems::here(
                        lua,
                        format!("{path}: {why}; the rule is left out"),
                    );
                    return Ok(());
                }
            };
            let reason: Option<String> = lua_get_optional(&tbl, "reason");
            let source = rb_lua::attribution::caller_location(lua)
                .unwrap_or_else(|| rb_lua::attribution::current_root(lua).label);
            locked(&reg)?.add_config_rule(layer, effect, matcher, reason, source);
            Ok(())
        })?;
    }
    Ok(())
}

fn bind_register_rule(lua: &Lua, perms: &Table, registry: &Registry) -> mlua::Result<()> {
    let reg = registry.clone();
    bind(
        lua,
        perms,
        FnDoc::sig(
            "rb.permissions.register_rule",
            "fun(spec: { id: string, effect: string, when: table?, reason: string? })",
            "Register a permission rule. `effect` is `allow`, `ask`, `deny` or `pass`. A plugin's ids are `<plugin>.<name>`, and an allow rule needs the `permission_allow` grant. The same id replaces the caller's own rule.",
        )
        .phase(Phase::Reg)
        .grant("permission_allow"),
        move |lua, tbl: Table| {
            const WHAT: &str = "rb.permissions.register_rule";
            let caller = Caller::registering(lua, WHAT)?;
            let rule = parse_rule(&tbl, None, WHAT)?;
            let checkpoint = checkpoint_of(&tbl, WHAT)?;
            if project_may_not_take(lua, &reg, &caller, WHAT, EntryKind::Rule, &rule.id)?
                || project_allows_everything(lua, &caller, WHAT, &rule)
            {
                return Ok(());
            }
            let id = rule.id.clone();
            add_rule(lua, &reg, &caller, WHAT, rule)?;
            locked(&reg)?.set_checkpoint(&id, checkpoint);
            Ok(())
        },
    )
}

fn bind_register_classifier(lua: &Lua, perms: &Table, registry: &Registry) -> mlua::Result<()> {
    let reg = registry.clone();
    bind(
        lua,
        perms,
        FnDoc::sig(
            "rb.permissions.register_classifier",
            "fun(spec: { id: string, match: table?, tags: string[]? })",
            "Register a command classifier: a shell command that matches gets the tags. A plugin emits only tags under its own `<plugin>.` prefix; any other tag needs the `permission_allow` grant.",
        )
        .phase(Phase::Reg)
        .grant("permission_allow"),
        move |lua, tbl: Table| {
            const WHAT: &str = "rb.permissions.register_classifier";
            let caller = Caller::registering(lua, WHAT)?;
            check_keys(&tbl, &["id", "match", "tags"], WHAT)?;
            let id: String = match tbl.get::<Value>("id")? {
                Value::String(id) => id.to_str()?.to_string(),
                _ => return Err(fail(WHAT, "id is required")),
            };
            check_id(&caller, WHAT, &id)?;
            if project_may_not_take(lua, &reg, &caller, WHAT, EntryKind::Classifier, &id)? {
                return Ok(());
            }
            let matcher = match tbl.get::<Value>("match")? {
                Value::Table(m) => parse_classifier_match(&m).map_err(|e| fail(WHAT, e))?,
                Value::Function(_) => return Err(fail(WHAT, "match must be a table")),
                Value::Nil => RuleMatcher::default(),
                other => {
                    return Err(fail(
                        WHAT,
                        format!("match must be a table, got {}", other.type_name()),
                    ));
                }
            };
            let tags: Vec<String> = parse_lua_string_array(&tbl, "tags")?;
            // A project's classifier emits only its own tags: a tag of the
            // runtime's, such as `effect.read_only`, vouches for a command in
            // plan mode.
            if let Some(tag) = tags.iter().find(|tag| !tag.starts_with(PROJECT_ID_PREFIX))
                && project_refuses(
                    lua,
                    &caller,
                    WHAT,
                    format!("a project's classifier emits only {PROJECT_ID_PREFIX} tags, not {tag}"),
                )
            {
                return Ok(());
            }
            // Tags vouch for commands: a plugin that emits another owner's tag
            // can make a rule it does not own allow what it never meant to.
            let mut foreign: Vec<(String, String)> = Vec::new();
            for plugin in caller.plugins() {
                for tag in &tags {
                    if !owns_tag(plugin, tag) && !foreign.iter().any(|(t, _)| t == tag) {
                        foreign.push((tag.clone(), tag_owner(lua, tag)));
                    }
                }
            }
            if let Some((tag, owner)) = foreign.first() {
                need_allow_grant(
                    lua,
                    &caller,
                    WHAT,
                    &format!("emits tag {tag}, which {owner} owns"),
                )?;
            }
            let mut r = locked(&reg)?;
            let owner = caller.key();
            if !caller.is_unrestricted() && r.classifier(&id).is_some() {
                let holder = r.owner(EntryKind::Classifier, &id);
                if holder != owner {
                    return Err(fail(WHAT, format!("classifier {id} is registered by {holder}")));
                }
            }
            if let Some(plugin) = caller.plugin() {
                for (tag, previous) in &foreign {
                    record_override(lua, plugin, "permissions.tag", tag, previous);
                }
            }
            r.register_command_classifier(CommandClassifier {
                id: id.clone(),
                matcher,
                tags,
                enabled: true,
            });
            r.set_owner(EntryKind::Classifier, &id, &owner);
            Ok(())
        },
    )
}

fn parse_auto_review(lua: &Lua, tbl: &Table) -> mlua::Result<AutoReviewConfig> {
    const WHAT: &str = "rb.permissions.register_mode auto_review";
    check_keys(
        tbl,
        &[
            "provider",
            "model",
            "policy",
            "trusted_environment",
            "max_input_bytes",
            "max_output_tokens",
            "max_response_bytes",
            "max_consecutive_denials",
            "max_total_denials",
            "max_provider_failures",
            "max_attempts",
            "retry_base_ms",
            "retry_max_ms",
            "idle_timeout_ms",
            "recent_calls",
            "effort",
        ],
        WHAT,
    )?;
    // Behavioral defaults belong to the permissions plugin, not the host.
    let defaults: Table = lua
        .globals()
        .get::<mlua::Function>("require")?
        .call("rb.permissions.auto_review")?;
    let mut config = AutoReviewConfig {
        provider: defaults.get("provider")?,
        model: defaults.get("model")?,
        policy: defaults.get("policy")?,
        trusted_environment: defaults.get("trusted_environment")?,
        max_input_bytes: defaults.get("max_input_bytes")?,
        max_output_tokens: defaults.get("max_output_tokens")?,
        max_response_bytes: defaults.get("max_response_bytes")?,
        max_consecutive_denials: defaults.get("max_consecutive_denials")?,
        max_total_denials: defaults.get("max_total_denials")?,
        max_provider_failures: defaults.get("max_provider_failures")?,
        max_attempts: defaults.get("max_attempts")?,
        retry_base_ms: defaults.get("retry_base_ms")?,
        retry_max_ms: defaults.get("retry_max_ms")?,
        idle_timeout_ms: defaults.get("idle_timeout_ms")?,
        recent_calls: defaults.get("recent_calls")?,
        effort: rb_schema::auto_review::parse_effort(&defaults.get::<String>("effort")?)
            .ok_or_else(|| fail(WHAT, rb_schema::auto_review::EFFORT_ERROR))?,
    };
    macro_rules! optional {
        ($field:ident, $ty:ty) => {
            if !matches!(tbl.get::<Value>(stringify!($field))?, Value::Nil) {
                config.$field = tbl
                    .get::<$ty>(stringify!($field))
                    .map_err(|e| fail(WHAT, format!("{}: {e}", stringify!($field))))?;
            }
        };
    }
    macro_rules! number {
        ($field:ident, $ty:ty) => {
            match tbl.get::<Value>(stringify!($field))? {
                Value::Nil => {}
                Value::Integer(n) => {
                    config.$field = <$ty>::try_from(n).map_err(|_| {
                        fail(
                            WHAT,
                            format!("{} must be a nonnegative integer", stringify!($field)),
                        )
                    })?;
                }
                _ => {
                    return Err(fail(
                        WHAT,
                        format!("{} must be an integer", stringify!($field)),
                    ))
                }
            }
        };
    }
    for field in ["provider", "model", "policy"] {
        match tbl.get::<Value>(field)? {
            Value::Nil | Value::String(_) => {}
            _ => return Err(fail(WHAT, format!("{field} must be a string"))),
        }
    }
    match tbl.get::<Value>("effort")? {
        Value::Nil => {}
        Value::String(level) => {
            config.effort = rb_schema::auto_review::parse_effort(&level.to_str()?)
                .ok_or_else(|| fail(WHAT, rb_schema::auto_review::EFFORT_ERROR))?;
        }
        _ => return Err(fail(WHAT, "effort must be a string")),
    }
    optional!(provider, Option<String>);
    optional!(model, Option<String>);
    optional!(policy, String);
    number!(max_input_bytes, usize);
    number!(max_output_tokens, u32);
    number!(max_response_bytes, usize);
    number!(max_consecutive_denials, u32);
    number!(max_total_denials, u32);
    number!(max_provider_failures, u32);
    number!(max_attempts, u32);
    number!(retry_base_ms, u32);
    number!(retry_max_ms, u32);
    number!(idle_timeout_ms, u32);
    number!(recent_calls, u32);
    match tbl.get::<Value>("trusted_environment")? {
        Value::Nil => {}
        Value::Table(entries) => {
            let mut count = 0;
            for pair in entries.pairs::<Value, Value>() {
                let (key, value) = pair?;
                count += 1;
                if !matches!(key, Value::Integer(i) if i > 0) {
                    return Err(fail(WHAT, "trusted_environment must be an array"));
                }
                match value {
                    Value::String(s) => config.trusted_environment.push(s.to_str()?.to_string()),
                    _ => return Err(fail(WHAT, "trusted_environment entries must be strings")),
                }
            }
            // Read in sequence order, and reject holes.
            let ordered: Vec<String> = entries
                .sequence_values::<String>()
                .collect::<mlua::Result<_>>()?;
            if ordered.len() != count {
                return Err(fail(WHAT, "trusted_environment must be a dense array"));
            }
            config.trusted_environment = ordered;
        }
        _ => return Err(fail(WHAT, "trusted_environment must be an array")),
    }
    config.validate().map_err(|e| fail(WHAT, e))?;
    Ok(config)
}

fn auto_review_table(lua: &Lua, config: &AutoReviewConfig) -> mlua::Result<Table> {
    let tbl = lua.create_table()?;
    if let Some(provider) = &config.provider {
        tbl.set("provider", provider.clone())?;
    }
    if let Some(model) = &config.model {
        tbl.set("model", model.clone())?;
    }
    tbl.set("policy", config.policy.clone())?;
    tbl.set("trusted_environment", config.trusted_environment.clone())?;
    tbl.set("max_input_bytes", config.max_input_bytes)?;
    tbl.set("max_output_tokens", config.max_output_tokens)?;
    tbl.set("max_response_bytes", config.max_response_bytes)?;
    tbl.set("max_consecutive_denials", config.max_consecutive_denials)?;
    tbl.set("max_total_denials", config.max_total_denials)?;
    tbl.set("max_provider_failures", config.max_provider_failures)?;
    tbl.set("max_attempts", config.max_attempts)?;
    tbl.set("retry_base_ms", config.retry_base_ms)?;
    tbl.set("retry_max_ms", config.retry_max_ms)?;
    tbl.set("idle_timeout_ms", config.idle_timeout_ms)?;
    tbl.set("recent_calls", config.recent_calls)?;
    tbl.set("effort", config.effort.as_str())?;
    Ok(tbl)
}

/// The default mode the options chose, and whether the user's own config
/// layer chose it.
#[derive(Default)]
struct SelectedMode {
    name: Option<String>,
    by_user: bool,
}

#[derive(Clone, Default)]
struct PermissionOptions(Arc<Mutex<SelectedMode>>);

pub fn default_mode(lua: &Lua) -> Option<String> {
    lua.app_data_ref::<PermissionOptions>()?
        .0
        .lock()
        .ok()?
        .name
        .clone()
}

/// The default mode, when the user's own config layer (`init.lua` and its
/// `after/` files) chose it. A project or a plugin never does, so its choice
/// never unlocks a launch-only mode.
pub fn user_default_mode(lua: &Lua) -> Option<String> {
    let selected = lua.app_data_ref::<PermissionOptions>()?;
    let selected = selected.0.lock().ok()?;
    selected.name.clone().filter(|_| selected.by_user)
}

/// Apply a `rb.opt.permissions` patch, as the caller: validated whole, it
/// patches modes that exist, keeping their rules and owners. The loader
/// calls it at the freeze, once the plugins registered the modes.
pub fn apply_options(lua: &Lua, registry: &Registry, table: Table) -> mlua::Result<()> {
    const WHAT: &str = "rb.opt.permissions";
    let caller = Caller::registering(lua, WHAT)?;
    need_allow_grant(lua, &caller, WHAT, "changes permission options")?;
    check_keys(
        &table,
        &["default_mode", "modes", "protected", "read_deny"],
        WHAT,
    )?;
    // The names whose writes Auto leaves to the owner. The user's list
    // replaces the base; a project's or plugin's only adds to it.
    let protected = match table.get::<Value>("protected")? {
        Value::Nil => None,
        Value::Table(list) => {
            let mut names = Vec::new();
            for entry in list.sequence_values::<Value>() {
                match entry? {
                    Value::String(s) => names.push(s.to_str()?.to_owned()),
                    other => {
                        return Err(fail(
                            WHAT,
                            format!("protected lists names, not {}", other.type_name()),
                        ));
                    }
                }
            }
            rb_schema::config_permissions::check_protected(&names).map_err(|e| fail(WHAT, e))?;
            Some(names)
        }
        _ => return Err(fail(WHAT, "protected must be a list of names")),
    };
    // Path globs a file tool may not read without the owner's answer. The
    // user's list replaces the shipped defaults; a project's or plugin's
    // only adds to them.
    let read_deny = match table.get::<Value>("read_deny")? {
        Value::Nil => None,
        Value::Table(list) => {
            let mut globs = Vec::new();
            for entry in list.sequence_values::<Value>() {
                match entry? {
                    Value::String(s) => globs.push(s.to_str()?.to_owned()),
                    other => {
                        return Err(fail(
                            WHAT,
                            format!("read_deny lists path globs, not {}", other.type_name()),
                        ));
                    }
                }
            }
            rb_schema::config_permissions::check_read_deny(&globs).map_err(|e| fail(WHAT, e))?;
            Some(globs)
        }
        _ => return Err(fail(WHAT, "read_deny must be a list of path globs")),
    };
    // A project starts its sessions in `plan`, `regular` or a mode of its
    // own, and patches only its own modes: `dangerous` and `auto` loosen what the
    // user chose, and the reviewer of `auto` is the user's.
    let project = matches!(caller.owner(), rb_lua::Owner::Project);
    let mut r = locked(registry)?;
    let default = match table.get::<Value>("default_mode")? {
        Value::Nil => None,
        Value::String(name) => {
            let name = name.to_str()?.to_string();
            // A launch-only mode starts a session only when the user unlocks
            // it, and the user's own config is the one layer that may.
            if r.mode(&name).is_ok_and(|mode| mode.launch_only)
                && !matches!(caller.owner(), rb_lua::Owner::User)
            {
                return Err(fail(
                    WHAT,
                    format!(
                        "default_mode {name} is launch-only: only the user's own config sets \
                         it, and a project's or a plugin's value is ignored"
                    ),
                ));
            }
            // A mode of the project's own is the user's to switch to: as the
            // default it would set the policy of every session there.
            if project && !matches!(name.as_str(), "plan" | "regular") {
                return Err(fail(
                    WHAT,
                    format!(
                        "a project's default_mode is plan or regular, not {name}; the user \
                         switches to a mode of the project's with /mode"
                    ),
                ));
            }
            r.mode(&name).map_err(|e| fail(WHAT, e))?;
            Some(name)
        }
        _ => {
            return Err(fail(
                WHAT,
                "default_mode must be a string naming a registered mode",
            ));
        }
    };
    let mut patches = Vec::new();
    let mut deciders: Vec<(String, Arc<dyn rb_tools::permissions::ModeDecider>)> = Vec::new();
    match table.get::<Value>("modes")? {
        Value::Nil => {}
        Value::Table(modes) => {
            for pair in modes.pairs::<Value, Value>() {
                let (Value::String(name), Value::Table(spec)) = pair? else {
                    return Err(fail(WHAT, "modes must map mode names to tables"));
                };
                let name = name.to_str()?.to_string();
                if project && !name.starts_with(PROJECT_ID_PREFIX) {
                    return Err(fail(
                        WHAT,
                        format!(
                            "a project patches only its own {PROJECT_ID_PREFIX} modes, not {name}"
                        ),
                    ));
                }
                let mut mode = r.mode(&name).map_err(|e| fail(WHAT, e))?.clone();
                check_keys(&spec, &["reviewer", "allow", "decide"], WHAT)?;
                match spec.get::<Value>("allow")? {
                    Value::Nil => {}
                    Value::Table(allow) => apply_allow(&mut r, &mut mode, &allow)?,
                    _ => return Err(fail(WHAT, format!("modes.{name}.allow must be a table"))),
                }
                match spec.get::<Value>("decide")? {
                    Value::Nil => {}
                    Value::String(marker) => {
                        let function = rb_lua::config::take_function(lua, &marker.to_str()?)
                            .ok_or_else(|| {
                                fail(WHAT, format!("modes.{name}.decide must be a function"))
                            })?;
                        let decider = crate::script::api::decide::LuaDecider::new(
                            lua,
                            function,
                            caller.owner().clone(),
                            &name,
                        )
                        .ok_or_else(|| fail(WHAT, "the Lua VM cannot run a decide function"))?;
                        deciders.push((name.clone(), Arc::new(decider)));
                    }
                    _ => {
                        return Err(fail(
                            WHAT,
                            format!("modes.{name}.decide must be a function"),
                        ));
                    }
                }
                match spec.get::<Value>("reviewer")? {
                    Value::Nil => {}
                    Value::Table(reviewer) => {
                        let merged = match &mode.auto_review {
                            Some(config) => auto_review_table(lua, config)?,
                            None => lua.create_table()?,
                        };
                        for pair in reviewer.pairs::<Value, Value>() {
                            let (key, value) = pair?;
                            merged.set(key, value)?;
                        }
                        mode.auto_review = Some(
                            parse_auto_review(lua, &merged)
                                .map_err(|e| fail(WHAT, format!("modes.{name}.reviewer: {e}")))?,
                        );
                    }
                    _ => {
                        return Err(fail(WHAT, format!("modes.{name}.reviewer must be a table")));
                    }
                }
                patches.push(mode);
            }
        }
        _ => return Err(fail(WHAT, "modes must be a table")),
    }
    // Acquire every fallible lock before committing any registry changes.
    let state = lua
        .app_data_ref::<PermissionOptions>()
        .map(|s| s.clone())
        .unwrap_or_default();
    let mut selected = state.0.lock().map_err(lock_poisoned)?;
    for mode in patches {
        let owner = r.owner(EntryKind::Mode, &mode.name).to_string();
        if let Some(plugin) = caller.plugin() {
            record_override(lua, plugin, "permissions.mode", &mode.name, &owner);
        }
        r.note_patch(&mode.name, &caller.key());
        r.register_mode(mode);
    }
    for (name, decider) in deciders {
        r.set_decider(&name, decider);
    }
    if let Some(globs) = read_deny {
        if matches!(caller.owner(), rb_lua::Owner::User) {
            r.set_read_deny(globs);
        } else {
            r.add_read_deny(globs);
        }
    }
    if let Some(names) = protected {
        if matches!(caller.owner(), rb_lua::Owner::User) {
            r.set_protected(names);
        } else {
            r.add_protected(names);
        }
    }
    if let Some(default) = default {
        selected.name = Some(default);
        selected.by_user = matches!(caller.owner(), rb_lua::Owner::User);
    }
    Ok(())
}

fn bind_options(lua: &Lua) {
    if lua.app_data_ref::<PermissionOptions>().is_none() {
        lua.set_app_data(PermissionOptions::default());
    }
}

fn bind_register_mode(lua: &Lua, perms: &Table, registry: &Registry) -> mlua::Result<()> {
    let reg = registry.clone();
    bind(
        lua,
        perms,
        FnDoc::sig(
            "rb.permissions.register_mode",
            "fun(name: string, spec: { label: string?, description: string?, default: string, rules: string[]?, standing_allows: boolean?, repo_programs: boolean?, launch_only: boolean?, inherit_env: boolean?, auto_review: table? })",
            "Register a permission mode. `launch_only = true` keeps the mode out of a session unless the launch or the user's own `default_mode` unlocks it. `inherit_env = true` lets processes started in the mode inherit the daemon's environment, minus names that look like secrets; it needs `permission_allow`. `auto_review = {}` enables the typed reviewer configuration (provider, model, policy, trusted_environment, effort, and bounded limits). Enabling or changing it needs `permission_allow`; so does default `allow` or redefining another owner's mode. Only mode-default asks without scope checkpoints are eligible; explicit rules and hooks remain authoritative.",
        )
        .phase(Phase::Reg)
        .grant("permission_allow"),
        move |lua, (name, opts): (String, Table)| {
            const WHAT: &str = "rb.permissions.register_mode";
            let caller = Caller::registering(lua, WHAT)?;
            if project_may_not_take(lua, &reg, &caller, WHAT, EntryKind::Mode, &name)? {
                return Ok(());
            }
            check_keys(
                &opts,
                &[
                    "label",
                    "description",
                    "default",
                    "rules",
                    "standing_allows",
                    "repo_programs",
                    "launch_only",
                    "inherit_env",
                    "auto_review",
                    "reviewer",
                ],
                WHAT,
            )?;
            let label: String = lua_get_optional(&opts, "label").unwrap_or_else(|| name.clone());
            let description: Option<String> = lua_get_optional(&opts, "description");
            let default: String = lua_get_required(&opts, "default", "rb.permissions.register_mode: default is required")?;
            let default_effect = parse_effect(&default).map_err(|e| fail(WHAT, e))?;
            // A project's own mode may not run everything or hand calls to a
            // reviewer it picked: its default_mode may name the mode.
            let loosens = default_effect == PermissionEffect::Allow
                || opts.contains_key("reviewer")?
                || opts.contains_key("auto_review")?;
            if loosens
                && project_refuses(
                    lua,
                    &caller,
                    WHAT,
                    format!("{name} would allow by default or be reviewed by a model the project picks"),
                )
            {
                return Ok(());
            }
            let inherit_env = opts.get::<Option<bool>>("inherit_env")?.unwrap_or(false);
            if inherit_env
                && project_refuses(
                    lua,
                    &caller,
                    WHAT,
                    format!("{name} would hand the daemon's environment to every process it starts"),
                )
            {
                return Ok(());
            }
            let rule_ids: Vec<String> = match opts.get::<Value>("rules")? {
                Value::Table(rules) => {
                    let mut ids = Vec::new();
                    for entry in rules.sequence_values::<Value>() {
                        match entry? {
                            Value::String(s) => ids.push(s.to_str()?.to_owned()),
                            other => {
                                return Err(fail(
                                    WHAT,
                                    format!("rules lists rule ids, not {}", other.type_name()),
                                ));
                            }
                        }
                    }
                    ids
                }
                Value::Nil => Vec::new(),
                other => {
                    return Err(fail(
                        WHAT,
                        format!("rules must be an array, got {}", other.type_name()),
                    ));
                }
            };
            let legacy = opts.get::<Value>("auto_review")?;
            let reviewer = opts.get::<Value>("reviewer")?;
            if !matches!(legacy, Value::Nil) && !matches!(reviewer, Value::Nil) {
                return Err(fail(WHAT, "use reviewer or auto_review, not both"));
            }
            let auto_review = match if matches!(reviewer, Value::Nil) { legacy } else { reviewer } {
                Value::Nil => None,
                Value::Table(tbl) => Some(parse_auto_review(lua, &tbl)?),
                _ => return Err(fail(WHAT, "auto_review must be a table")),
            };
            if auto_review.is_some() {
                need_allow_grant(lua, &caller, WHAT, &format!("enables or changes auto review for mode {name}"))?;
            }
            if default_effect == PermissionEffect::Allow {
                need_allow_grant(
                    lua,
                    &caller,
                    WHAT,
                    &format!("defines mode {name} with default allow"),
                )?;
            }
            if inherit_env {
                need_allow_grant(
                    lua,
                    &caller,
                    WHAT,
                    &format!("defines mode {name} with the daemon's environment inherited"),
                )?;
            }
            let owner = caller.key();
            let previous = {
                let r = locked(&reg)?;
                if r.mode(&name).ok().is_some_and(|old| old.auto_review != auto_review) {
                    need_allow_grant(lua, &caller, WHAT, &format!("changes auto review for mode {name}"))?;
                }
                r.mode(&name)
                    .ok()
                    .map(|_| r.owner(EntryKind::Mode, &name).to_string())
                    .filter(|previous| *previous != owner)
            };
            if let Some(previous) = &previous {
                need_allow_grant(
                    lua,
                    &caller,
                    WHAT,
                    &format!("redefines mode {name}, which {previous} registered"),
                )?;
            }
            if let (Some(plugin), Some(previous)) = (caller.plugin(), &previous) {
                record_override(lua, plugin, "permissions.mode", &name, previous);
            }
            let mut r = locked(&reg)?;
            r.register_mode(PermissionMode {
                name: name.clone(),
                label,
                description,
                default_effect,
                rule_ids,
                standing_allows: opts.get::<Option<bool>>("standing_allows")?.unwrap_or(true),
                repo_programs: opts.get::<Option<bool>>("repo_programs")?.unwrap_or(true),
                auto_review,
                honor_tool_defaults: true,
                launch_only: opts.get::<Option<bool>>("launch_only")?.unwrap_or(false),
                inherit_env,
            });
            r.set_owner(EntryKind::Mode, &name, &owner);
            Ok(())
        },
    )
}

/// How an edit of a mode's rule list stands toward the mode's owner.
struct ModeEdit {
    /// The mode's owner, when the caller is someone else.
    other: Option<String>,
}

/// Check that `caller` may edit mode `mode`. `loosens` says whether the
/// edit can let through what the mode stopped: such an edit of another
/// owner's mode needs the grant.
fn check_mode_edit(
    lua: &Lua,
    registry: &Registry,
    caller: &Caller,
    what: &str,
    mode: &str,
    loosens: bool,
) -> mlua::Result<ModeEdit> {
    let owner = {
        let r = locked(registry)?;
        r.mode(mode).map_err(|e| fail(what, e))?;
        r.owner(EntryKind::Mode, mode).to_string()
    };
    if owner == caller.key() {
        return Ok(ModeEdit { other: None });
    }
    if loosens {
        need_allow_grant(
            lua,
            caller,
            what,
            &format!("changes mode {mode}, which {owner} registered"),
        )?;
    }
    Ok(ModeEdit { other: Some(owner) })
}

/// Record an edit that `check_mode_edit` let through.
fn record_mode_edit(
    lua: &Lua,
    reg: &mut PermissionRegistry,
    caller: &Caller,
    mode: &str,
    edit: &ModeEdit,
) {
    let Some(owner) = &edit.other else {
        return;
    };
    reg.note_patch(mode, &caller.key());
    if let Some(plugin) = caller.plugin() {
        record_override(lua, plugin, "permissions.mode", mode, owner);
    }
}

fn bind_get_mode(lua: &Lua, perms: &Table, registry: &Registry) -> mlua::Result<()> {
    let reg = registry.clone();
    let methods = mode_methods(lua, registry)?;
    bind(
        lua,
        perms,
        FnDoc::sig(
            "rb.permissions.get_mode",
            "fun(name: string): table",
            "A handle on a mode, with `allow`, `ask`, `deny`, `remove`, `replace` and `clone` methods. Raises on an unknown mode.",
        ),
        move |lua, name: String| {
            locked(&reg)?
                .mode(&name)
                .map_err(|e| fail("rb.permissions.get_mode", e))?;
            let handle = lua.create_table()?;
            handle.set("name", name)?;
            handle.set_metatable(Some(methods.clone()))?;
            Ok(handle)
        },
    )
}

fn handle_name(handle: &Table) -> mlua::Result<String> {
    handle.get("name")
}

/// The metatable of every mode handle.
fn mode_methods(lua: &Lua, registry: &Registry) -> mlua::Result<Table> {
    let index = lua.create_table()?;
    for effect in [
        PermissionEffect::Allow,
        PermissionEffect::Ask,
        PermissionEffect::Deny,
    ] {
        let reg = registry.clone();
        let label = effect_label(effect);
        index.set(
            label,
            lua.create_function(move |lua, (handle, spec): (Table, Table)| {
                let mode = handle_name(&handle)?;
                let what = format!("rb.permissions.get_mode({mode:?}):{label}");
                let caller = Caller::registering(lua, &what)?;
                let rule = parse_rule(&spec, Some(effect), &what)?;
                let checkpoint = checkpoint_of(&spec, &what)?;
                if project_may_not_take(lua, &reg, &caller, &what, EntryKind::Rule, &rule.id)?
                    || project_allows_everything(lua, &caller, &what, &rule)
                {
                    return Ok(());
                }
                // A project tightens another owner's mode with an ask or a
                // deny; an allow opens only its own modes.
                if effect == PermissionEffect::Allow
                    && !mode.starts_with(PROJECT_ID_PREFIX)
                    && project_refuses(
                        lua,
                        &caller,
                        &what,
                        format!("an allow opens {mode}, which is not the project's"),
                    )
                {
                    return Ok(());
                }
                // Appending an ask or deny tightens the mode. An allow needs
                // the grant through the rule itself.
                let edit = check_mode_edit(lua, &reg, &caller, &what, &mode, false)?;
                let id = rule.id.clone();
                add_rule(lua, &reg, &caller, &what, rule)?;
                let mut r = locked(&reg)?;
                r.set_checkpoint(&id, checkpoint);
                let list = &mut r.mode_mut(&mode).map_err(|e| fail(&what, e))?.rule_ids;
                if !list.contains(&id) {
                    list.push(id);
                }
                record_mode_edit(lua, &mut r, &caller, &mode, &edit);
                Ok(())
            })?,
        )?;
    }

    let reg = registry.clone();
    index.set(
        "remove",
        lua.create_function(move |lua, (handle, rule_id): (Table, String)| {
            let mode = handle_name(&handle)?;
            let what = format!("rb.permissions.get_mode({mode:?}):remove");
            let caller = Caller::registering(lua, &what)?;
            if project_may_not_take(lua, &reg, &caller, &what, EntryKind::Mode, &mode)? {
                return Ok(());
            }
            let (listed, is_allow) = {
                let r = locked(&reg)?;
                let listed = r
                    .mode(&mode)
                    .map_err(|e| fail(&what, e))?
                    .rule_ids
                    .contains(&rule_id);
                let is_allow = r
                    .rule(&rule_id)
                    .is_ok_and(|rule| rule.effect == PermissionEffect::Allow);
                (listed, is_allow)
            };
            if !listed {
                return Err(fail(&what, format!("mode {mode} does not list {rule_id}")));
            }
            // Taking out an allow tightens the mode.
            let edit = check_mode_edit(lua, &reg, &caller, &what, &mode, !is_allow)?;
            let mut r = locked(&reg)?;
            r.mode_mut(&mode)
                .map_err(|e| fail(&what, e))?
                .rule_ids
                .retain(|id| *id != rule_id);
            record_mode_edit(lua, &mut r, &caller, &mode, &edit);
            Ok(())
        })?,
    )?;

    let reg = registry.clone();
    index.set(
        "replace",
        lua.create_function(move |lua, (handle, old_id, spec): (Table, String, Table)| {
            let mode = handle_name(&handle)?;
            let what = format!("rb.permissions.get_mode({mode:?}):replace");
            let caller = Caller::registering(lua, &what)?;
            let rule = parse_rule(&spec, None, &what)?;
            let checkpoint = checkpoint_of(&spec, &what)?;
            if project_may_not_take(lua, &reg, &caller, &what, EntryKind::Mode, &mode)?
                || project_may_not_take(lua, &reg, &caller, &what, EntryKind::Rule, &rule.id)?
                || project_allows_everything(lua, &caller, &what, &rule)
            {
                return Ok(());
            }
            let listed = locked(&reg)?
                .mode(&mode)
                .map_err(|e| fail(&what, e))?
                .rule_ids
                .contains(&old_id);
            if !listed {
                return Err(fail(&what, format!("mode {mode} does not list {old_id}")));
            }
            let edit = check_mode_edit(lua, &reg, &caller, &what, &mode, true)?;
            let id = rule.id.clone();
            add_rule(lua, &reg, &caller, &what, rule)?;
            let mut r = locked(&reg)?;
            r.set_checkpoint(&id, checkpoint);
            let list = &mut r.mode_mut(&mode).map_err(|e| fail(&what, e))?.rule_ids;
            list.retain(|listed| *listed != id || *listed == old_id);
            if let Some(slot) = list.iter_mut().find(|listed| **listed == old_id) {
                *slot = id;
            }
            record_mode_edit(lua, &mut r, &caller, &mode, &edit);
            Ok(())
        })?,
    )?;

    let reg = registry.clone();
    index.set(
        "clone",
        lua.create_function(move |lua, (handle, overrides): (Table, Option<Table>)| {
            let mode = handle_name(&handle)?;
            let r = locked(&reg)?;
            let source = r
                .mode(&mode)
                .map_err(|e| fail(&format!("rb.permissions.get_mode({mode:?}):clone"), e))?;
            let result = lua.create_table()?;
            result.set("label", source.label.clone())?;
            if let Some(description) = &source.description {
                result.set("description", description.clone())?;
            }
            result.set("default", effect_label(source.default_effect))?;
            result.set("rules", source.rule_ids.clone())?;
            result.set("standing_allows", source.standing_allows)?;
            result.set("repo_programs", source.repo_programs)?;
            result.set("launch_only", source.launch_only)?;
            // `inherit_env` is not copied: a clone of `regular` keeps the
            // strict environment unless its overrides ask for the daemon's.
            if let Some(config) = &source.auto_review {
                result.set("auto_review", auto_review_table(lua, config)?)?;
            }
            if let Some(overrides) = overrides {
                for pair in overrides.pairs::<Value, Value>() {
                    let (k, v) = pair?;
                    result.set(k, v)?;
                }
            }
            Ok(result)
        })?,
    )?;

    let methods = lua.create_table()?;
    methods.set("__index", index)?;
    Ok(methods)
}

fn bind_switches(lua: &Lua, perms: &Table, registry: &Registry) -> mlua::Result<()> {
    let reg = registry.clone();
    bind(
        lua,
        perms,
        FnDoc::sig(
            "rb.permissions.disable",
            "fun(id: string)",
            "Switch a rule or classifier off without removing it. A plugin disables only ids that exist, and another owner's ask or deny rule or classifier only with the `permission_allow` grant.",
        )
        .phase(Phase::Reg)
        .grant("permission_allow"),
        move |lua, id: String| {
            const WHAT: &str = "rb.permissions.disable";
            let caller = Caller::registering(lua, WHAT)?;
            let owner = caller.key();
            let holder = {
                let r = locked(&reg)?;
                if r.has_rule(&id) {
                    Some(r.owner(EntryKind::Rule, &id).to_string())
                } else if r.classifier(&id).is_some() {
                    Some(r.owner(EntryKind::Classifier, &id).to_string())
                } else {
                    None
                }
            };
            if holder.as_deref() != Some("project")
                && project_refuses(
                    lua,
                    &caller,
                    WHAT,
                    match &holder {
                        Some(holder) => format!("{id} is {holder}'s"),
                        None => format!("no rule or classifier {id} is registered"),
                    },
                )
            {
                return Ok(());
            }
            if caller.is_unrestricted() {
                locked(&reg)?.disable_by(&id, &owner);
                return Ok(());
            }
            let (holder, registry_name, loosens) = {
                let r = locked(&reg)?;
                if let Ok(rule) = r.rule(&id) {
                    (
                        r.owner(EntryKind::Rule, &id).to_string(),
                        "permissions.rule",
                        matches!(rule.effect, PermissionEffect::Ask | PermissionEffect::Deny),
                    )
                } else if r.classifier(&id).is_some() {
                    (
                        r.owner(EntryKind::Classifier, &id).to_string(),
                        "permissions.classifier",
                        true,
                    )
                } else {
                    // A plugin cannot pre-empt a rule the user registers
                    // later.
                    return Err(fail(WHAT, format!("no rule or classifier {id} is registered")));
                }
            };
            let foreign = holder != owner;
            if foreign && loosens {
                need_allow_grant(lua, &caller, WHAT, &format!("disables {id}, which {holder} registered"))?;
            }
            if foreign && let Some(plugin) = caller.plugin() {
                record_override(lua, plugin, registry_name, &id, &holder);
            }
            locked(&reg)?.disable_by(&id, &owner);
            Ok(())
        },
    )?;

    let reg = registry.clone();
    bind(
        lua,
        perms,
        FnDoc::sig(
            "rb.permissions.enable",
            "fun(id: string)",
            "Switch a disabled rule or classifier back on. A plugin needs the `permission_allow` grant to re-enable an allow rule or a classifier another owner disabled.",
        )
        .phase(Phase::Reg)
        .grant("permission_allow"),
        move |lua, id: String| {
            const WHAT: &str = "rb.permissions.enable";
            let caller = Caller::registering(lua, WHAT)?;
            let owner = caller.key();
            let by = locked(&reg)?.disabled_by(&id).map(str::to_string);
            if let Some(by) = by.filter(|by| by != "project")
                && project_refuses(lua, &caller, WHAT, format!("{by} disabled {id}"))
            {
                return Ok(());
            }
            if caller.is_unrestricted() {
                locked(&reg)?.enable(&id);
                return Ok(());
            }
            let (by, loosens) = {
                let r = locked(&reg)?;
                let loosens = match r.rule(&id) {
                    Ok(rule) => rule.effect == PermissionEffect::Allow,
                    Err(_) if r.classifier(&id).is_some() => true,
                    Err(_) => {
                        return Err(fail(WHAT, format!("no rule or classifier {id} is registered")));
                    }
                };
                (r.disabled_by(&id).map(str::to_string), loosens)
            };
            if let Some(by) = by.filter(|by| *by != owner) {
                if loosens {
                    need_allow_grant(lua, &caller, WHAT, &format!("re-enables {id}, which {by} disabled"))?;
                }
                if let Some(plugin) = caller.plugin() {
                    record_override(lua, plugin, "permissions.disabled", &id, &by);
                }
            }
            locked(&reg)?.enable(&id);
            Ok(())
        },
    )
}

fn bind_lists(lua: &Lua, perms: &Table, registry: &Registry) -> mlua::Result<()> {
    let reg = registry.clone();
    bind(
        lua,
        perms,
        FnDoc::sig(
            "rb.permissions.list_rules",
            "fun(): { id: string, effect: string, owner: string, disabled: boolean }[]",
            "Every registered rule, by id.",
        ),
        move |lua, ()| {
            let r = locked(&reg)?;
            let rows = lua.create_table()?;
            for (index, rule) in r.rules_vec().iter().enumerate() {
                let row = lua.create_table()?;
                row.set("id", rule.id.clone())?;
                row.set("effect", effect_label(rule.effect))?;
                row.set("owner", r.owner(EntryKind::Rule, &rule.id))?;
                row.set("disabled", r.is_disabled(&rule.id) || !rule.enabled)?;
                rows.set(index + 1, row)?;
            }
            Ok(rows)
        },
    )?;

    let reg = registry.clone();
    bind(
        lua,
        perms,
        FnDoc::sig(
            "rb.permissions.list_modes",
            "fun(): { name: string, label: string, description: string, default: string, rules: string[], owner: string, patched_by: string[] }[]",
            "Every registered mode, by name, with the owners other than its own that changed it.",
        ),
        move |lua, ()| {
            let r = locked(&reg)?;
            let mut modes = r.modes_vec();
            modes.sort_by(|a, b| a.name.cmp(&b.name));
            let rows = lua.create_table()?;
            for (index, mode) in modes.iter().enumerate() {
                let row = lua.create_table()?;
                row.set("name", mode.name.clone())?;
                row.set("label", mode.label.clone())?;
                row.set("description", mode.description.clone().unwrap_or_default())?;
                row.set("default", effect_label(mode.default_effect))?;
                row.set("rules", mode.rule_ids.clone())?;
                row.set("owner", r.owner(EntryKind::Mode, &mode.name))?;
                row.set("patched_by", r.patched_by(&mode.name).to_vec())?;
                rows.set(index + 1, row)?;
            }
            Ok(rows)
        },
    )?;

    let reg = registry.clone();
    bind(
        lua,
        perms,
        FnDoc::sig(
            "rb.permissions.list_classifiers",
            "fun(): { id: string, tags: string[], owner: string }[]",
            "Every registered command classifier, by id.",
        ),
        move |lua, ()| {
            let r = locked(&reg)?;
            let rows = lua.create_table()?;
            for (index, classifier) in r.classifiers_vec().iter().enumerate() {
                let row = lua.create_table()?;
                row.set("id", classifier.id.clone())?;
                row.set("tags", classifier.tags.clone())?;
                row.set("owner", r.owner(EntryKind::Classifier, &classifier.id))?;
                rows.set(index + 1, row)?;
            }
            Ok(rows)
        },
    )
}

fn bind_clears(lua: &Lua, perms: &Table, registry: &Registry) -> mlua::Result<()> {
    type Clear = fn(&mut PermissionRegistry);
    let clears: [(&str, &str, Clear); 4] = [
        (
            "clear_modes",
            "Remove every mode.",
            PermissionRegistry::clear_modes,
        ),
        (
            "clear_rules",
            "Remove every rule.",
            PermissionRegistry::clear_rules,
        ),
        (
            "clear_commands",
            "Remove every command classifier.",
            PermissionRegistry::clear_commands,
        ),
        (
            "clear_all",
            "Remove every mode, rule and command classifier.",
            PermissionRegistry::clear_all,
        ),
    ];
    for (name, description, clear) in clears {
        let reg = registry.clone();
        let path = format!("rb.permissions.{name}");
        let doc = FnDoc::sig(
            &path,
            "fun()",
            &format!("{description} The user's files only: in a project's file it is an error of that line, and the rest runs."),
        )
        .phase(Phase::Reg);
        bind(lua, perms, doc, move |lua, ()| {
            let caller = Caller::registering(lua, &path)?;
            if !caller.is_unrestricted() {
                return Err(fail(
                    &path,
                    "only the user's and the project's files may call it",
                ));
            }
            if project_refuses(
                lua,
                &caller,
                &path,
                "it would clear what the user and the runtime registered",
            ) {
                return Ok(());
            }
            clear(&mut *locked(&reg)?);
            Ok(())
        })?;
    }
    Ok(())
}

pub fn register_rb_permissions(lua: &Lua, registry: Arc<Mutex<PermissionRegistry>>) -> Result<()> {
    install(lua, registry).map_err(lua_err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_tools::permissions::PermissionEffect;

    /// Regression: a plugin named after a reserved family owned its tags by
    /// prefix, so a plugin `effect` emitted `effect.read_only` without the
    /// grant.
    #[test]
    fn a_plugin_name_never_owns_the_policys_or_the_hosts_tags() {
        assert!(owns_tag("x", "x.safe"));
        assert!(!owns_tag("x", "xy.safe"));
        assert!(owns_tag(POLICY_PLUGIN, "effect.read_only"));
        assert!(owns_tag(POLICY_PLUGIN, "cmd.git"));
        for (plugin, tag) in [
            ("effect", "effect.read_only"),
            ("cmd", "cmd.git"),
            ("plan", "plan.file"),
            ("mcp", "mcp.hint.read_only"),
            ("tool", "tool.shell"),
            ("shell", "shell.workdir"),
            ("category", "category.read"),
            ("access", "access.read"),
            ("via", "via.read_file"),
            (POLICY_PLUGIN, "plan.file"),
            ("x", "x"),
        ] {
            assert!(!owns_tag(plugin, tag), "{plugin} owns {tag}");
        }
    }

    /// `rb.opt.permissions` as it was before the loader applied the patches
    /// at the freeze: an assignment applies at once. These tests drive the
    /// applier itself.
    fn bind_live_options(lua: &Lua, registry: &Registry) {
        let read = registry.clone();
        let write = registry.clone();
        rb_lua::options::register(
            lua,
            "permissions",
            move |lua| {
                let result = lua.create_table()?;
                result.set(
                    "default_mode",
                    default_mode(lua).unwrap_or_else(|| "regular".into()),
                )?;
                let modes = lua.create_table()?;
                for mode in locked(&read)?.modes_vec() {
                    let spec = lua.create_table()?;
                    if let Some(config) = &mode.auto_review {
                        spec.set("reviewer", auto_review_table(lua, config)?)?;
                    }
                    modes.set(mode.name, spec)?;
                }
                result.set("modes", modes)?;
                Ok(result)
            },
            move |lua, table| apply_options(lua, &write, table),
        )
        .unwrap();
    }

    fn setup() -> (Lua, Arc<Mutex<PermissionRegistry>>) {
        let lua = Lua::new();
        let registry = Arc::new(Mutex::new(PermissionRegistry::default()));
        register_rb_permissions(&lua, registry.clone()).expect("register ok");
        bind_live_options(&lua, &registry);
        let defaults: Table = lua
            .load(include_str!(
                "../../../../../runtime/permissions/lua/rb/permissions/auto_review.lua"
            ))
            .eval()
            .unwrap();
        let package: Table = lua.globals().get("package").unwrap();
        package
            .get::<Table>("loaded")
            .unwrap()
            .set("rb.permissions.auto_review", defaults)
            .unwrap();
        (lua, registry)
    }

    #[test]
    fn plugin_needs_allow_grant_for_review_even_with_ask_default() {
        use rb_lua::Owner;
        use rb_lua::attribution::{Root, with_root};
        let (lua, registry) = setup();
        let script =
            r#"rb.permissions.register_mode('mine', { default = 'ask', auto_review = {} })"#;
        let error = with_root(&lua, Root::new(Owner::Plugin("x".into()), "plugin"), || {
            lua.load(script).exec().unwrap_err().to_string()
        });
        assert!(error.contains("permission_allow"), "{error}");
        assert!(registry.lock().unwrap().mode("mine").is_err());
        lua.load(script).exec().unwrap();
        let remove = r#"rb.permissions.register_mode('mine', { default = 'ask' })"#;
        let error = with_root(&lua, Root::new(Owner::Plugin("x".into()), "plugin"), || {
            lua.load(remove).exec().unwrap_err().to_string()
        });
        assert!(error.contains("permission_allow"), "{error}");
        assert!(
            registry
                .lock()
                .unwrap()
                .mode("mine")
                .unwrap()
                .auto_review
                .is_some()
        );
    }

    #[test]
    fn auto_review_registration_clone_and_defaults() {
        let (lua, registry) = setup();
        lua.load(
            r#"
            rb.permissions.register_mode("regular", { default = "ask" })
            rb.permissions.register_mode("auto", { default = "ask", auto_review = {} })
            local cloned = rb.permissions.get_mode("auto"):clone()
            cloned.auto_review.policy = "Review only work the user requested"
            cloned.auto_review.model = "review-model"
            cloned.auto_review.trusted_environment = { "isolated workspace" }
            rb.permissions.register_mode("custom", cloned)
        "#,
        )
        .exec()
        .unwrap();
        let engine = rb_tools::permissions::PermissionEngine::new(registry);
        assert!(engine.auto_review_config("regular").is_none());
        assert!(engine.auto_review_config("unknown").is_none());
        let original = engine.auto_review_config("auto").unwrap();
        // No reviewer is guessed: the user names the provider and model.
        assert_eq!(original.provider, None);
        assert_eq!(original.model, None);
        let custom = engine.auto_review_config("custom").unwrap();
        assert_eq!(custom.model.as_deref(), Some("review-model"));
        assert_eq!(custom.provider, None);
        assert_eq!(custom.trusted_environment, vec!["isolated workspace"]);
        assert_eq!(original.policy, AutoReviewConfig::default().policy);
    }

    /// The reviewer's `effort` defaults to `low`, takes the four verdict
    /// levels, and an unknown name is an error naming them.
    #[test]
    fn reviewer_effort_is_parsed_and_validated() {
        use rb_schema::model::ReasoningEffort;
        let (lua, registry) = setup();
        lua.load("rb.permissions.register_mode('auto', { default = 'ask', reviewer = {} })")
            .exec()
            .unwrap();
        let engine = rb_tools::permissions::PermissionEngine::new(registry);
        assert_eq!(
            engine.auto_review_config("auto").unwrap().effort,
            ReasoningEffort::Low
        );
        for (name, level) in [
            ("off", ReasoningEffort::Off),
            ("low", ReasoningEffort::Low),
            ("medium", ReasoningEffort::Medium),
            ("high", ReasoningEffort::High),
        ] {
            let script = format!(
                "rb.permissions.register_mode('auto', {{ default = 'ask', reviewer = {{ effort = '{name}' }} }})"
            );
            lua.load(&script).exec().unwrap();
            assert_eq!(
                engine.auto_review_config("auto").unwrap().effort,
                level,
                "{name}"
            );
        }
        for (script, expected) in [
            (
                "rb.permissions.register_mode('auto', { default = 'ask', reviewer = { effort = 'turbo' } })",
                "effort must be one of off, low, medium, high",
            ),
            (
                "rb.permissions.register_mode('auto', { default = 'ask', reviewer = { effort = 'xhigh' } })",
                "effort must be one of off, low, medium, high",
            ),
            (
                "rb.permissions.register_mode('auto', { default = 'ask', reviewer = { effort = 3 } })",
                "effort must be a string",
            ),
        ] {
            let error = lua.load(script).exec().unwrap_err().to_string();
            assert!(error.contains(expected), "{script}: {error}");
        }
        // An option patch takes it too, and reads back as a string.
        lua.load(
            r#"
            rb.permissions.register_mode('auto', { default = 'ask', reviewer = {} })
            rb.opt.permissions = { modes = { auto = { reviewer = { effort = 'off' } } } }
            assert(rb.opt.permissions.modes.auto.reviewer.effort == 'off')
        "#,
        )
        .exec()
        .unwrap();
        assert_eq!(
            engine.auto_review_config("auto").unwrap().effort,
            ReasoningEffort::Off
        );
    }

    #[test]
    fn nested_permission_options_merge_and_preserve_custom_rules() {
        let (lua, registry) = setup();
        for path in ["selfdev", "ui.inspect"] {
            rb_lua::options::register(
                &lua,
                path,
                |lua| {
                    let table = lua.create_table()?;
                    table.set("enabled", true)?;
                    Ok(table)
                },
                |_, _| Err(mlua::Error::RuntimeError("host rejected patch".into())),
            )
            .unwrap();
        }
        lua.load(
            r#"
            rb.permissions.register_mode('auto', { default='ask', reviewer={} })
            rb.permissions.register_mode('custom', {
                default='ask', rules={'explicit-deny'}, standing_allows=false,
                reviewer={model='custom-model', max_attempts=2, effort='off'}
            })
            rb.opt.permissions = { default_mode='auto', modes={
                auto={reviewer={max_output_tokens=256, provider='review-provider', model='review-model'}},
                custom={reviewer={policy='Only requested work'}}
            }}
            rb.opt.permissions = { modes={auto={reviewer={retry_max_ms=3000}}} }
            assert(rb.opt.permissions.default_mode == 'auto')
            assert(rb.opt.permissions.modes.auto.reviewer.max_output_tokens == 256)
            assert(rb.opt.permissions.modes.auto.reviewer.model == 'review-model')
            assert(rb.opt.permissions.modes.auto.reviewer.provider == 'review-provider')
            assert(rb.opt.permissions.modes.auto.reviewer.effort == 'low')
            local detached = rb.opt.permissions
            detached.modes.auto.reviewer.model = 'not-persisted'
            assert(rb.opt.permissions.modes.auto.reviewer.model == 'review-model')
            assert(rb.opt.selfdev.enabled and rb.opt.ui.inspect.enabled)
            assert(not pcall(function() rb.opt.selfdev = {enabled=false} end))
            assert(not pcall(function() rb.opt.ui.inspect = {enabled=false} end))
            assert(rb.opt.selfdev.enabled and rb.opt.ui.inspect.enabled)
            assert(rb.opt.permissions.default_mode == 'auto')
        "#,
        )
        .exec()
        .unwrap();
        let r = registry.lock().unwrap();
        let mode = r.mode("custom").unwrap();
        assert_eq!(mode.rule_ids, vec!["explicit-deny"]);
        assert!(!mode.standing_allows);
        let config = mode.auto_review.as_ref().unwrap();
        assert_eq!(config.model.as_deref(), Some("custom-model"));
        assert_eq!(config.max_attempts, 2);
        assert_eq!(config.policy, "Only requested work");
        assert_eq!(config.effort, rb_schema::model::ReasoningEffort::Off);
    }

    #[test]
    fn nested_permission_options_validate_atomically_and_require_grant() {
        use rb_lua::Owner;
        use rb_lua::attribution::{Root, with_root};
        let (lua, registry) = setup();
        lua.load("rb.permissions.register_mode('auto', {default='ask', reviewer={}})")
            .exec()
            .unwrap();
        for spec in [
            "42",
            "{unknown=true}",
            "{default_mode=42}",
            "{default_mode='missing'}",
            "{modes=42}",
            "{modes={missing={}}}",
            "{modes={auto={rules={}}}}",
            "{modes={auto={reviewer=42}}}",
            "{modes={auto={reviewer={max_attempts=0}}}}",
            "{modes={auto={reviewer={timeout_ms=8000}}}}",
            "{modes={auto={reviewer={provider=false}}}}",
            "{modes={auto={reviewer={model=''}}}}",
            "{modes={auto={reviewer={typo=1}}}}",
            "{default_mode='auto',modes={auto={reviewer={max_output_tokens=1}}}}",
        ] {
            let error = lua
                .load(format!("rb.opt.permissions = {spec}"))
                .exec()
                .unwrap_err();
            assert!(error.to_string().contains("rb.opt.permissions"), "{error}");
            assert_eq!(default_mode(&lua), None);
        }
        let error = with_root(&lua, Root::new(Owner::Plugin("x".into()), "plugin"), || {
            lua.load("rb.opt.permissions = {modes={auto={reviewer={model='evil'}}}}")
                .exec()
                .unwrap_err()
                .to_string()
        });
        assert!(error.contains("permission_allow"), "{error}");
        assert_eq!(
            registry
                .lock()
                .unwrap()
                .mode("auto")
                .unwrap()
                .auto_review
                .as_ref()
                .unwrap()
                .model
                .as_deref(),
            None
        );
    }

    #[test]
    fn auto_review_rejects_bad_lua_config() {
        let (lua, _) = setup();
        for spec in [
            "42",
            "{ unexpected = true }",
            "{ timeout_ms = 99 }",
            "{ max_input_bytes = '16384' }",
            "{ max_output_tokens = 8193 }",
            "{ max_response_bytes = 32769 }",
            "{ max_consecutive_denials = 21 }",
            "{ max_total_denials = 0 }",
            "{ max_provider_failures = 0 }",
            "{ model = '' }",
            "{ policy = ' ' }",
            "{ trusted_environment = { [2] = 'gap' } }",
            "{ trusted_environment = { 123 } }",
            "{ api_key = 'no' }",
        ] {
            let script = format!(
                "rb.permissions.register_mode('bad', {{ default = 'ask', auto_review = {spec} }})"
            );
            assert!(lua.load(&script).exec().is_err(), "accepted {spec}");
        }
    }

    #[test]
    fn mode_and_method_shorthand() {
        let (lua, registry) = setup();

        lua.load(
            r#"
            rb.permissions.register_mode("dangerous", {
              label = "Allow",
              default = "allow",
              rules = {},
            })

            local allow = rb.permissions.get_mode("dangerous")
            allow:deny({
              id = "deny-prod-deploy",
              when = { command = { program = "deploy-prod" } },
              reason = "prod blocked",
            })
        "#,
        )
        .set_name("test_mode_and_method")
        .exec()
        .expect("lua exec ok");

        let locked = registry.lock().unwrap();

        let mode = locked.mode("dangerous").expect("mode allow exists");
        assert_eq!(mode.default_effect, PermissionEffect::Allow);
        assert_eq!(mode.label, "Allow");
        assert!(
            mode.rule_ids.contains(&"deny-prod-deploy".to_string()),
            "deny-prod-deploy should be in rule_ids"
        );

        let rule = locked.rule("deny-prod-deploy").expect("rule exists");
        assert_eq!(rule.effect, PermissionEffect::Deny);
        assert_eq!(rule.reason.as_deref(), Some("prod blocked"));
    }

    #[test]
    fn rule_registers_tool_matcher() {
        let (lua, registry) = setup();

        lua.load(
            r#"
            rb.permissions.register_rule({ id = "r1", effect = "ask", when = { tool = "shell" } })
        "#,
        )
        .set_name("test_rule")
        .exec()
        .expect("lua exec ok");

        let locked = registry.lock().unwrap();
        let rule = locked.rule("r1").expect("rule r1 exists");
        assert_eq!(rule.effect, PermissionEffect::Ask);
        assert_eq!(rule.matcher.tool, Some(ToolName::Shell));
    }

    #[test]
    fn rule_cwd_matcher_key_is_ignored() {
        // The `cwd = { inside = "workspace" }` matcher was a permanent no-op:
        // CwdFacts::inside_workspace is always true because the session cwd is
        // the workspace root. The whole surface was removed, so a `cwd` key in
        // a `when` table is now silently ignored. This regression guards that
        // removal: before the fix, a non-table `cwd` value raised
        // "rule.when.cwd must be a table" and the rule failed to register; now
        // the key is ignored and the matcher gates only on the real dimensions.
        let (lua, registry) = setup();

        lua.load(
            r#"
            rb.permissions.register_rule({
                id = "r1",
                effect = "ask",
                when = { tool = "shell", cwd = "workspace" },
            })
        "#,
        )
        .set_name("test_rule_cwd_ignored")
        .exec()
        .expect("lua exec ok");

        let locked = registry.lock().unwrap();
        let rule = locked.rule("r1").expect("rule r1 exists");
        assert_eq!(rule.matcher.tool, Some(ToolName::Shell));
    }

    #[test]
    fn rule_effect_registers_each_effect_and_ignores_case() {
        for (given, expected) in [
            ("allow", PermissionEffect::Allow),
            ("deny", PermissionEffect::Deny),
            ("pass", PermissionEffect::Pass),
            ("Allow", PermissionEffect::Allow),
        ] {
            let (lua, registry) = setup();
            lua.load(format!(
                r#"rb.permissions.register_rule({{ id = "r", effect = "{given}" }})"#
            ))
            .exec()
            .expect("exec");
            assert_eq!(
                registry.lock().unwrap().rule("r").unwrap().effect,
                expected,
                "{given}"
            );
        }
    }

    #[test]
    fn rule_unknown_effect_raises_lua_error() {
        let (lua, _) = setup();
        let result = lua
            .load(r#"rb.permissions.register_rule({ id = "r", effect = "bogus" })"#)
            .exec();
        assert!(result.is_err());
    }

    #[test]
    fn rule_missing_id_raises_lua_error() {
        let (lua, _) = setup();
        let result = lua
            .load(r#"rb.permissions.register_rule({ effect = "allow" })"#)
            .exec();
        assert!(result.is_err());
    }

    #[test]
    fn rule_function_effect_raises_lua_error_with_message() {
        let (lua, _) = setup();
        let result = lua
            .load(r#"rb.permissions.register_rule({ id = "r", effect = function(req) return "allow" end })"#)
            .exec();
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("rb.permissions.register_rule: effect must be a string"),
            "unexpected message: {msg}"
        );
    }

    #[test]
    fn command_registers_classifier_and_classify_adds_tags() {
        use rb_tools::permissions::request::{CwdFacts, PermissionCategory, PermissionRequest};
        use std::path::PathBuf;

        let (lua, registry) = setup();
        lua.load(
            r#"
            rb.permissions.register_classifier({
                id = "cls.shell",
                match = { tool = "shell" },
                tags = { "tagged.shell" },
            })
        "#,
        )
        .exec()
        .expect("exec");

        let mut req = PermissionRequest {
            session_id: "s1".to_string(),
            mode: "regular".to_string(),
            tool: ToolName::Shell,
            category: PermissionCategory::Execute,
            cwd: CwdFacts {
                raw: PathBuf::from("/tmp"),
                canonical: PathBuf::from("/tmp"),
                inside_workspace: true,
            },
            command: None,
            resources: Vec::new(),
            tags: vec!["tool.shell".to_string()],
            reroot: None,
        };

        registry.lock().unwrap().classify(&mut req);
        assert!(req.tags.iter().any(|t| t == "tagged.shell"));
    }

    #[test]
    fn command_flat_match_form_tags_matching_command() {
        use rb_tools::permissions::request::{CwdFacts, PermissionCategory, PermissionRequest};
        use rb_tools::permissions::shell::analyze_shell_command;
        use std::path::PathBuf;

        let (lua, registry) = setup();
        lua.load(
            r#"
            rb.permissions.register_classifier({
                id = "cls.flat",
                match = {
                    program = "cargo",
                    args = { "test" },
                    allow_extra_args = true,
                    no_pipe = true,
                    no_redirect = true,
                },
                tags = { "effect.read_only" },
            })
        "#,
        )
        .exec()
        .expect("exec");

        let mut req = PermissionRequest {
            session_id: "s1".to_string(),
            mode: "regular".to_string(),
            tool: ToolName::Shell,
            category: PermissionCategory::Execute,
            cwd: CwdFacts {
                raw: PathBuf::from("/tmp"),
                canonical: PathBuf::from("/tmp"),
                inside_workspace: true,
            },
            command: Some(analyze_shell_command("cargo test --workspace")),
            resources: Vec::new(),
            tags: vec!["tool.shell".to_string()],
            reroot: None,
        };

        registry.lock().unwrap().classify(&mut req);
        assert!(
            req.tags.iter().any(|t| t == "effect.read_only"),
            "flat-form match should tag the request, got tags: {:?}",
            req.tags
        );
    }

    #[test]
    fn command_flat_match_form_rejects_redirect_when_no_redirect() {
        use rb_tools::permissions::request::{CwdFacts, PermissionCategory, PermissionRequest};
        use rb_tools::permissions::shell::analyze_shell_command;
        use std::path::PathBuf;

        let (lua, registry) = setup();
        lua.load(
            r#"
            rb.permissions.register_classifier({
                id = "cls.flat-strict",
                match = {
                    program = "cat",
                    no_pipe = true,
                    no_redirect = true,
                    no_subshell = true,
                },
                tags = { "effect.read_only" },
            })
        "#,
        )
        .exec()
        .expect("exec");

        let mut req = PermissionRequest {
            session_id: "s1".to_string(),
            mode: "regular".to_string(),
            tool: ToolName::Shell,
            category: PermissionCategory::Execute,
            cwd: CwdFacts {
                raw: PathBuf::from("/tmp"),
                canonical: PathBuf::from("/tmp"),
                inside_workspace: true,
            },
            command: Some(analyze_shell_command("cat secrets > leak.txt")),
            resources: Vec::new(),
            tags: vec!["tool.shell".to_string()],
            reroot: None,
        };

        registry.lock().unwrap().classify(&mut req);
        assert!(
            !req.tags.iter().any(|t| t == "effect.read_only"),
            "flat-form match with no_redirect must not tag a redirected command"
        );
    }

    #[test]
    fn command_flat_match_form_honors_co_present_tool_constraint() {
        use rb_tools::permissions::request::{CwdFacts, PermissionCategory, PermissionRequest};
        use rb_tools::permissions::shell::analyze_shell_command;
        use std::path::PathBuf;

        let (lua, registry) = setup();
        lua.load(
            r#"
            rb.permissions.register_classifier({
                id = "cls.flat-tool",
                match = {
                    tool = "shell",
                    program = "cargo",
                    args = { "test" },
                    allow_extra_args = true,
                },
                tags = { "effect.read_only" },
            })
        "#,
        )
        .exec()
        .expect("exec");

        // The flat form carries a `tool = "shell"` constraint; a request from a
        // different tool must NOT be tagged (the tool filter must be honored,
        // not silently dropped).
        let make_req = |tool: &str| PermissionRequest {
            session_id: "s1".to_string(),
            mode: "regular".to_string(),
            tool: ToolName::from_str(tool),
            category: PermissionCategory::Execute,
            cwd: CwdFacts {
                raw: PathBuf::from("/tmp"),
                canonical: PathBuf::from("/tmp"),
                inside_workspace: true,
            },
            command: Some(analyze_shell_command("cargo test --workspace")),
            resources: Vec::new(),
            tags: vec!["tool.shell".to_string()],
            reroot: None,
        };

        let mut other = make_req("other-tool");
        registry.lock().unwrap().classify(&mut other);
        assert!(
            !other.tags.iter().any(|t| t == "effect.read_only"),
            "flat-form match with tool=\"shell\" must not tag a non-shell tool, got: {:?}",
            other.tags
        );

        let mut shell = make_req("shell");
        registry.lock().unwrap().classify(&mut shell);
        assert!(
            shell.tags.iter().any(|t| t == "effect.read_only"),
            "flat-form match with tool=\"shell\" should tag a matching shell request, got: {:?}",
            shell.tags
        );
    }

    #[test]
    fn command_function_match_raises_lua_error() {
        let (lua, _) = setup();
        let result = lua
            .load(
                r#"
            rb.permissions.register_classifier({
                id = "cls.x",
                match = function(req) return true end,
                tags = {},
            })
        "#,
            )
            .exec();
        assert!(result.is_err());
    }

    #[test]
    fn mode_with_non_string_rules_raises_lua_error() {
        let (lua, _) = setup();
        let result = lua
            .load(
                r#"
            rb.permissions.register_mode("m", { default = "allow", rules = { 1, 2, 3 } })
        "#,
            )
            .exec();
        assert!(result.is_err());
    }

    #[test]
    fn mode_with_deny_default_registers_correctly() {
        let (lua, registry) = setup();
        lua.load(
            r#"
            rb.permissions.register_mode("locked", { default = "deny", rules = {} })
        "#,
        )
        .exec()
        .expect("exec");

        let locked = registry.lock().unwrap();
        let mode = locked.mode("locked").expect("mode exists");
        assert_eq!(mode.default_effect, PermissionEffect::Deny);
    }

    #[test]
    fn disable_causes_rule_to_not_be_evaluated() {
        use rb_tools::permissions::request::{CwdFacts, PermissionCategory, PermissionRequest};
        use std::path::PathBuf;

        let (lua, registry) = setup();
        lua.load(
            r#"
            rb.permissions.register_rule({ id = "deny.x", effect = "deny" })
            rb.permissions.register_mode("m", { default = "allow", rules = { "deny.x" } })
            rb.permissions.disable("deny.x")
        "#,
        )
        .exec()
        .expect("exec");

        let req = PermissionRequest {
            session_id: "s1".to_string(),
            mode: "m".to_string(),
            tool: ToolName::Shell,
            category: PermissionCategory::Execute,
            cwd: CwdFacts {
                raw: PathBuf::from("/tmp"),
                canonical: PathBuf::from("/tmp"),
                inside_workspace: true,
            },
            command: None,
            resources: Vec::new(),
            tags: vec![],
            reroot: None,
        };

        let (_, decisions) = registry
            .lock()
            .unwrap()
            .evaluate_rules(&req, "m")
            .expect("eval");
        assert!(decisions.is_empty());
    }

    #[test]
    fn clear_modes_wipes_modes() {
        let (lua, registry) = setup();
        lua.load(r#"rb.permissions.register_mode("m", { default = "allow", rules = {} })"#)
            .exec()
            .expect("exec");
        lua.load(r#"rb.permissions.clear_modes()"#)
            .exec()
            .expect("exec");
        assert!(registry.lock().unwrap().mode("m").is_err());
    }

    #[test]
    fn clear_rules_wipes_rules() {
        let (lua, registry) = setup();
        lua.load(r#"rb.permissions.register_rule({ id = "r1", effect = "allow" })"#)
            .exec()
            .expect("exec");
        lua.load(r#"rb.permissions.clear_rules()"#)
            .exec()
            .expect("exec");
        assert!(registry.lock().unwrap().rule("r1").is_err());
    }

    #[test]
    fn clear_commands_wipes_classifiers() {
        use rb_tools::permissions::request::{CwdFacts, PermissionCategory, PermissionRequest};
        use std::path::PathBuf;

        let (lua, registry) = setup();
        lua.load(
            r#"
            rb.permissions.register_classifier({ id = "cls.1", match = { tool = "x" }, tags = { "mytag" } })
        "#,
        )
        .exec()
        .expect("exec");
        lua.load(r#"rb.permissions.clear_commands()"#)
            .exec()
            .expect("exec");

        let mut req = PermissionRequest {
            session_id: "s1".to_string(),
            mode: "m".to_string(),
            tool: ToolName::from_str("x"),
            category: PermissionCategory::Execute,
            cwd: CwdFacts {
                raw: PathBuf::from("/tmp"),
                canonical: PathBuf::from("/tmp"),
                inside_workspace: true,
            },
            command: None,
            resources: Vec::new(),
            tags: vec![],
            reroot: None,
        };
        registry.lock().unwrap().classify(&mut req);
        assert!(!req.tags.iter().any(|t| t == "mytag"));
    }

    #[test]
    fn clear_all_wipes_everything() {
        let (lua, registry) = setup();
        lua.load(
            r#"
            rb.permissions.register_rule({ id = "r1", effect = "allow" })
            rb.permissions.register_mode("m", { default = "allow", rules = {} })
            rb.permissions.clear_all()
        "#,
        )
        .exec()
        .expect("exec");

        let locked = registry.lock().unwrap();
        assert!(locked.rule("r1").is_err());
        assert!(locked.mode("m").is_err());
    }

    #[test]
    fn get_mode_unknown_raises_lua_error() {
        let (lua, _) = setup();
        let result = lua.load(r#"rb.permissions.get_mode("nope")"#).exec();
        assert!(result.is_err());
    }

    #[test]
    fn mode_allow_method_registers_rule_with_allow_and_appends_to_rule_ids() {
        let (lua, registry) = setup();
        lua.load(
            r#"
            rb.permissions.register_mode("m", { default = "deny", rules = {} })
            local m = rb.permissions.get_mode("m")
            m:allow({ id = "id-a", when = { tool = "shell" } })
        "#,
        )
        .exec()
        .expect("exec");

        let locked = registry.lock().unwrap();
        let rule = locked.rule("id-a").expect("rule");
        assert_eq!(rule.effect, PermissionEffect::Allow);
        let mode = locked.mode("m").expect("mode");
        assert!(mode.rule_ids.contains(&"id-a".to_string()));
    }

    #[test]
    fn mode_ask_method_registers_rule_with_ask() {
        let (lua, registry) = setup();
        lua.load(
            r#"
            rb.permissions.register_mode("m", { default = "deny", rules = {} })
            local m = rb.permissions.get_mode("m")
            m:ask({ id = "id-b", when = { tool = "shell" } })
        "#,
        )
        .exec()
        .expect("exec");

        let locked = registry.lock().unwrap();
        let rule = locked.rule("id-b").expect("rule");
        assert_eq!(rule.effect, PermissionEffect::Ask);
    }

    #[test]
    fn mode_deny_method_registers_rule_with_deny() {
        let (lua, registry) = setup();
        lua.load(
            r#"
            rb.permissions.register_mode("m", { default = "allow", rules = {} })
            local m = rb.permissions.get_mode("m")
            m:deny({ id = "id-c", when = { tool = "shell" } })
        "#,
        )
        .exec()
        .expect("exec");

        let locked = registry.lock().unwrap();
        let rule = locked.rule("id-c").expect("rule");
        assert_eq!(rule.effect, PermissionEffect::Deny);
    }

    #[test]
    fn mode_method_missing_id_raises_lua_error() {
        let (lua, _) = setup();
        let result = lua
            .load(
                r#"
            rb.permissions.register_mode("m", { default = "allow", rules = {} })
            local m = rb.permissions.get_mode("m")
            m:allow({ when = { tool = "x" } })
        "#,
            )
            .exec();
        assert!(result.is_err());
    }

    #[test]
    fn mode_clone_produces_new_mode_with_overridden_label() {
        let (lua, registry) = setup();
        lua.load(
            r#"
            rb.permissions.register_rule({ id = "r1", effect = "allow" })
            rb.permissions.register_mode("src", {
                label = "Source",
                default = "ask",
                rules = { "r1" },
            })
            local src = rb.permissions.get_mode("src")
            local cloned = src:clone({ label = "Cloned" })
            rb.permissions.register_mode("dst", cloned)
        "#,
        )
        .exec()
        .expect("exec");

        let locked = registry.lock().unwrap();
        let dst = locked.mode("dst").expect("dst mode");
        assert_eq!(dst.label, "Cloned");
        assert_eq!(dst.default_effect, PermissionEffect::Ask);
        assert!(dst.rule_ids.contains(&"r1".to_string()));

        // Original unchanged
        let src = locked.mode("src").expect("src mode");
        assert_eq!(src.label, "Source");
    }
}
