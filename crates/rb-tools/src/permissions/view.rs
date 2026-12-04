//! What `/permissions` shows: every rule in effect for a session, where each
//! came from, which ones another rule makes redundant, and the Lua line that
//! writes one in `init.lua`.
//!
//! The marks are conservative. A rule is marked covered or shadowed only
//! when another rule matches at least every request it matches, as far as
//! the two matchers show; two rules that overlap in a way the matchers do
//! not make plain are left unmarked.

use crate::permissions::engine::AllowSource;
use crate::permissions::matcher::{CommandMatcher, PathMatcher, RuleMatcher};
use crate::permissions::registry::{EntryKind, HOST_OWNER, PermissionRegistry, RuleLayer};
use crate::permissions::{PermissionEffect, PermissionRule};
use serde::Serialize;

/// Where a rule in effect came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleSource {
    /// A rule the session's mode lists.
    Mode,
    /// `rb.permissions.allow`, `ask` or `deny` in the user's `init.lua`.
    User,
    /// The same in a trusted project's `.rustbucket/init.lua`.
    Project,
    /// The same in a trusted project's `.rustbucket/init.local.lua`.
    ProjectLocal,
    /// A card answered "allow for this project", kept in `state.json`.
    State,
    /// A card answered "allow for this session".
    Session,
    /// An answer an earlier build kept in `state.json` under no project
    /// (`projects.default`, where a session without a working directory
    /// saved "always"). No session ever loaded it, and none does now: it is
    /// listed so it can be pruned or written into `init.lua`.
    Legacy,
}

impl RuleSource {
    fn of_layer(layer: RuleLayer) -> Self {
        match layer {
            RuleLayer::User => Self::User,
            RuleLayer::Project => Self::Project,
            RuleLayer::ProjectLocal => Self::ProjectLocal,
        }
    }

    fn of_answer(source: AllowSource) -> Self {
        match source {
            AllowSource::Session => Self::Session,
            AllowSource::Project => Self::State,
        }
    }

    /// Lower decides first among rules of one effect. A rule is covered
    /// only by one of the same or a lower rank.
    fn rank(self) -> u8 {
        match self {
            Self::User | Self::Project | Self::ProjectLocal => 0,
            Self::Mode => 1,
            Self::State | Self::Session | Self::Legacy => 2,
        }
    }

    /// Whether `/permissions` can drop it: what a card answer made. Rules
    /// written in Lua change only when the user edits the file.
    pub fn prunable(self) -> bool {
        matches!(self, Self::State | Self::Session | Self::Legacy)
    }
}

/// One rule in effect, as `/permissions` lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RuleRow {
    pub id: String,
    /// `allow`, `ask` or `deny`.
    pub effect: PermissionEffect,
    pub source: RuleSource,
    /// Where, for a person: `~/.config/rustbucket/init.lua:12`, `mode
    /// regular (runtime)`, `state (project)`, `session`, `state (global,
    /// legacy)`.
    pub origin: String,
    /// What the rule matches, in a line.
    pub summary: String,
    pub reason: Option<String>,
    /// The line to paste into `init.lua` that writes this rule, when Lua
    /// can say it.
    pub lua: Option<String>,
    pub prunable: bool,
    /// The id of a broader rule of the same effect, at the same or a higher
    /// precedence, that makes this one redundant.
    pub covered_by: Option<String>,
    /// The id of a deny (or, for an allow, an ask) that beats this rule
    /// wherever this one matches.
    pub shadowed_by: Option<String>,
}

/// Every rule in effect in `mode`, with the session's card answers
/// `standing`: the overlay first in the order the files wrote it, then the
/// mode's rules, then the answers. A rule switched off is left out. `legacy`
/// are answers kept under no project, listed last; they apply nowhere, so
/// they neither cover nor shadow anything.
pub fn rule_rows(
    registry: &PermissionRegistry,
    mode: &str,
    standing: &[(AllowSource, PermissionRule)],
    legacy: &[PermissionRule],
) -> Vec<RuleRow> {
    let mut rows: Vec<(RuleRow, RuleMatcher)> = Vec::new();
    for config in registry.config_rules() {
        rows.push(row(
            &config.rule,
            RuleSource::of_layer(config.layer),
            config.source.clone(),
        ));
    }
    if let Ok(mode_def) = registry.mode(mode) {
        for id in &mode_def.rule_ids {
            let Ok(rule) = registry.rule(id) else {
                continue;
            };
            if !rule.enabled || registry.is_disabled(id) {
                continue;
            }
            let owner = registry.owner(EntryKind::Rule, id);
            let owner = match owner {
                HOST_OWNER | "plugin:permissions" => "runtime",
                other => other,
            };
            rows.push(row(
                rule,
                RuleSource::Mode,
                format!("mode {mode} ({owner})"),
            ));
        }
    }
    for (source, rule) in standing {
        let origin = match source {
            AllowSource::Session => "session",
            AllowSource::Project => "state (project)",
        };
        rows.push(row(
            rule,
            RuleSource::of_answer(*source),
            origin.to_string(),
        ));
    }
    mark(&mut rows);
    let mut rows: Vec<RuleRow> = rows.into_iter().map(|(row, _)| row).collect();
    rows.extend(legacy.iter().map(|rule| {
        row(
            rule,
            RuleSource::Legacy,
            "state (global, legacy; not applied)".to_string(),
        )
        .0
    }));
    rows
}

fn row(rule: &PermissionRule, source: RuleSource, origin: String) -> (RuleRow, RuleMatcher) {
    (
        RuleRow {
            id: rule.id.clone(),
            effect: rule.effect,
            source,
            origin,
            summary: summary(&rule.matcher),
            reason: rule.reason.clone(),
            // A card answer's reason says only that the user approved it.
            lua: lua_line(
                rule.effect,
                &rule.matcher,
                rule.reason.as_deref().filter(|_| !source.prunable()),
            ),
            prunable: source.prunable(),
            covered_by: None,
            shadowed_by: None,
        },
        rule.matcher.clone(),
    )
}

/// Set `covered_by` and `shadowed_by` on every row.
fn mark(rows: &mut [(RuleRow, RuleMatcher)]) {
    let snapshot: Vec<(RuleRow, RuleMatcher)> = rows.to_vec();
    for (index, (row, matcher)) in rows.iter_mut().enumerate() {
        row.shadowed_by = snapshot
            .iter()
            .enumerate()
            .find(|(other_index, (other, other_matcher))| {
                *other_index != index && beats(other, row) && matcher_covers(other_matcher, matcher)
            })
            .map(|(_, (other, _))| other.id.clone());
        if row.shadowed_by.is_some() {
            continue;
        }
        row.covered_by = snapshot
            .iter()
            .enumerate()
            .find(|(other_index, (other, other_matcher))| {
                *other_index != index
                    && other.effect == row.effect
                    && other.source.rank() <= row.source.rank()
                    && matcher_covers(other_matcher, matcher)
                    // Of two rules that cover each other, the first listed
                    // stands and the later one is the redundant one.
                    && (*other_index < index || !matcher_covers(matcher, other_matcher))
            })
            .map(|(_, (other, _))| other.id.clone());
    }
}

/// Whether `other` wins over `row` wherever both match: a deny beats an ask
/// or an allow, and an ask of the overlay beats an allow. A mode's ask beats
/// only the same mode's allows: the overlay and the card answers come after
/// it.
fn beats(other: &RuleRow, row: &RuleRow) -> bool {
    match (other.effect, row.effect) {
        (PermissionEffect::Deny, PermissionEffect::Ask | PermissionEffect::Allow) => true,
        (PermissionEffect::Ask, PermissionEffect::Allow) => {
            other.source.rank() == 0 || (other.source == row.source && row.source.rank() == 1)
        }
        _ => false,
    }
}

/// Whether every request `narrow` matches is one `broad` matches, as far as
/// the two matchers show. False whenever that cannot be told.
pub fn matcher_covers(broad: &RuleMatcher, narrow: &RuleMatcher) -> bool {
    fn same_or_open<T: PartialEq>(broad: &Option<T>, narrow: &Option<T>) -> bool {
        broad.is_none() || broad == narrow
    }
    same_or_open(&broad.tool, &narrow.tool)
        && same_or_open(&broad.tag, &narrow.tag)
        && same_or_open(&broad.not_tag, &narrow.not_tag)
        && match (&broad.domain, &narrow.domain) {
            (None, _) => true,
            (Some(b), Some(n)) => b.trim().eq_ignore_ascii_case(n.trim()),
            (Some(_), None) => false,
        }
        && match (&broad.path, &narrow.path) {
            (None, _) => true,
            (Some(b), Some(n)) => path_covers(b, n),
            (Some(_), None) => false,
        }
        && match (&broad.command, &narrow.command) {
            (None, _) => true,
            (Some(b), Some(n)) => command_covers(b, n),
            (Some(_), None) => false,
        }
}

fn path_covers(broad: &PathMatcher, narrow: &PathMatcher) -> bool {
    narrow.inside.starts_with(&broad.inside) && (broad.write || !narrow.write)
}

/// Whether the command `broad` matches every command `narrow` does. Only
/// the plain shapes are compared: an exact line, and a program with leading
/// arguments. Any filter on either side makes it equal-or-nothing.
fn command_covers(broad: &CommandMatcher, narrow: &CommandMatcher) -> bool {
    if broad == narrow {
        return true;
    }
    // An exact line matches that one command: `broad` covers it when it
    // matches the line itself.
    if let Some(raw) = &narrow.raw {
        return broad.matches(&crate::permissions::shell::analyze_shell_command(raw));
    }
    if broad.raw.is_some() || has_filters(broad) || has_filters(narrow) {
        return false;
    }
    let program = broad.program.is_none() || broad.program == narrow.program;
    // An empty `args` matches any arguments: `CommandMatcher::matches`
    // checks only a non-empty prefix.
    let args = broad.args.is_empty()
        || (narrow.args.starts_with(&broad.args)
            && (broad.allow_extra_args
                || (narrow.args.len() == broad.args.len() && !narrow.allow_extra_args)));
    program && args
}

fn has_filters(command: &CommandMatcher) -> bool {
    command.no_pipe
        || command.no_redirect
        || command.no_subshell
        || command.plain
        || !command.deny_args.is_empty()
        || !command.deny_text.is_empty()
        || !command.allow_args.is_empty()
        || command.allow_positional
        || !command.require_args.is_empty()
}

/// What `matcher` matches, in a line: `tool=shell command="git status"`.
pub fn summary(matcher: &RuleMatcher) -> String {
    let mut parts = Vec::new();
    if let Some(tool) = &matcher.tool {
        parts.push(format!("tool={tool}"));
    }
    if let Some(tag) = &matcher.tag {
        parts.push(format!("tag={tag}"));
    }
    if let Some(tag) = &matcher.not_tag {
        parts.push(format!("not_tag={tag}"));
    }
    if let Some(domain) = &matcher.domain {
        parts.push(format!("domain={domain}"));
    }
    if let Some(path) = &matcher.path {
        let access = if path.write { "read/write" } else { "read" };
        parts.push(format!("path={} ({access})", path.inside.display()));
    }
    if let Some(command) = &matcher.command {
        let text = match &command.raw {
            Some(raw) => format!("{raw:?}"),
            None => {
                let mut words: Vec<&str> = command.program.iter().map(String::as_str).collect();
                words.extend(command.args.iter().map(String::as_str));
                let mut text = words.join(" ");
                if command.allow_extra_args {
                    text.push_str(" …");
                }
                if text.is_empty() {
                    text = "(filters)".to_string();
                }
                text
            }
        };
        parts.push(format!("command={text}"));
    }
    if parts.is_empty() {
        "every call".to_string()
    } else {
        parts.join(" ")
    }
}

/// The `rb.permissions.<effect>({ ... })` line that writes a rule with
/// `matcher` (and `reason`) in `init.lua`. `None` for `pass`, which the
/// overlay does not take.
pub fn lua_line(
    effect: PermissionEffect,
    matcher: &RuleMatcher,
    reason: Option<&str>,
) -> Option<String> {
    let call = match effect {
        PermissionEffect::Allow => "allow",
        PermissionEffect::Ask => "ask",
        PermissionEffect::Deny => "deny",
        PermissionEffect::Pass => return None,
    };
    let mut fields = Vec::new();
    if let Some(tool) = &matcher.tool {
        fields.push(format!("tool = {}", lua_string(tool.as_str())));
    }
    if let Some(tag) = &matcher.tag {
        fields.push(format!("tag = {}", lua_string(tag)));
    }
    if let Some(tag) = &matcher.not_tag {
        fields.push(format!("not_tag = {}", lua_string(tag)));
    }
    if let Some(domain) = &matcher.domain {
        fields.push(format!("domain = {}", lua_string(domain)));
    }
    if let Some(path) = &matcher.path {
        fields.push(format!(
            "path = {{ inside = {}, write = {} }}",
            lua_string(&path.inside.to_string_lossy()),
            path.write
        ));
    }
    if let Some(command) = &matcher.command {
        fields.push(format!("command = {}", lua_command(command)));
    }
    if let Some(reason) = reason {
        fields.push(format!("reason = {}", lua_string(reason)));
    }
    Some(format!(
        "rb.permissions.{call}({{ {} }})",
        fields.join(", ")
    ))
}

/// A command matcher as a Lua table. An exact line is `{ raw = ... }`
/// alone: the other fields of such a matcher are informational.
fn lua_command(command: &CommandMatcher) -> String {
    if let Some(raw) = &command.raw {
        return format!("{{ raw = {} }}", lua_string(raw));
    }
    let list = |items: &[String]| {
        let items: Vec<String> = items.iter().map(|item| lua_string(item)).collect();
        format!("{{ {} }}", items.join(", "))
    };
    let mut fields = Vec::new();
    if let Some(program) = &command.program {
        fields.push(format!("program = {}", lua_string(program)));
    }
    if !command.args.is_empty() {
        fields.push(format!("args = {}", list(&command.args)));
    }
    for (name, on) in [
        ("allow_extra_args", command.allow_extra_args),
        ("no_pipe", command.no_pipe),
        ("no_redirect", command.no_redirect),
        ("no_subshell", command.no_subshell),
        ("plain", command.plain),
        ("allow_positional", command.allow_positional),
    ] {
        if on {
            fields.push(format!("{name} = true"));
        }
    }
    for (name, items) in [
        ("deny_args", &command.deny_args),
        ("deny_text", &command.deny_text),
        ("allow_args", &command.allow_args),
        ("require_args", &command.require_args),
    ] {
        if !items.is_empty() {
            fields.push(format!("{name} = {}", list(items)));
        }
    }
    format!("{{ {} }}", fields.join(", "))
}

/// `text` as a Lua string literal that reads back as the same bytes.
fn lua_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for byte in text.bytes() {
        match byte {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7e => out.push(byte as char),
            // Control bytes and every byte of a multi-byte character, by
            // number: the line stays plain ASCII and Lua reads back the same
            // bytes.
            other => out.push_str(&format!("\\{other:03}")),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::ToolName;
    use std::path::PathBuf;

    fn shell(program: &str, args: &[&str], extra: bool) -> RuleMatcher {
        RuleMatcher {
            tool: Some(ToolName::Shell),
            command: Some(CommandMatcher {
                program: Some(program.to_string()),
                args: args.iter().map(|a| a.to_string()).collect(),
                allow_extra_args: extra,
                ..CommandMatcher::default()
            }),
            ..RuleMatcher::default()
        }
    }

    fn exact(line: &str) -> RuleMatcher {
        RuleMatcher {
            tool: Some(ToolName::Shell),
            command: Some(CommandMatcher {
                raw: Some(line.to_string()),
                ..CommandMatcher::default()
            }),
            ..RuleMatcher::default()
        }
    }

    #[test]
    fn a_broader_matcher_covers_a_narrower_one_and_not_back() {
        let tool = RuleMatcher {
            tool: Some(ToolName::Shell),
            ..RuleMatcher::default()
        };
        let git = shell("git", &[], true);
        let status = shell("git", &["status"], false);
        assert!(matcher_covers(&tool, &git));
        assert!(matcher_covers(&git, &status));
        assert!(matcher_covers(&shell("git", &["status"], true), &status));
        assert!(!matcher_covers(&status, &git));
        assert!(!matcher_covers(&git, &tool));
        assert!(matcher_covers(&tool, &exact("git push")));
        assert!(matcher_covers(&exact("git push"), &exact("git push")));
        assert!(
            matcher_covers(&git, &exact("git push")),
            "git … matches the line"
        );
        assert!(!matcher_covers(
            &shell("git", &["status"], false),
            &exact("git push")
        ));
        assert!(!matcher_covers(&exact("git push"), &git));
        assert!(matcher_covers(&RuleMatcher::default(), &status));
        let read_file = RuleMatcher {
            tool: Some(ToolName::ReadFile),
            ..RuleMatcher::default()
        };
        assert!(!matcher_covers(&read_file, &status));
    }

    #[test]
    fn a_directory_covers_the_ones_inside_it_for_the_access_it_gives() {
        let dir = |inside: &str, write: bool| RuleMatcher {
            path: Some(PathMatcher {
                inside: PathBuf::from(inside),
                write,
            }),
            ..RuleMatcher::default()
        };
        assert!(matcher_covers(&dir("/w", true), &dir("/w/src", true)));
        assert!(matcher_covers(&dir("/w", true), &dir("/w/src", false)));
        assert!(!matcher_covers(&dir("/w", false), &dir("/w/src", true)));
        assert!(!matcher_covers(&dir("/w/src", true), &dir("/w", true)));
        assert!(!matcher_covers(&dir("/w", true), &dir("/wx", true)));
    }

    #[test]
    fn the_lua_line_spells_every_field_and_escapes_strings() {
        let line = lua_line(PermissionEffect::Allow, &exact("echo \"hi\"\n"), None).unwrap();
        assert_eq!(
            line,
            r#"rb.permissions.allow({ tool = "shell", command = { raw = "echo \"hi\"\n" } })"#
        );
        let line = lua_line(
            PermissionEffect::Deny,
            &shell("git", &["push"], true),
            Some("no pushes"),
        )
        .unwrap();
        assert_eq!(
            line,
            r#"rb.permissions.deny({ tool = "shell", command = { program = "git", args = { "push" }, allow_extra_args = true }, reason = "no pushes" })"#
        );
        assert!(lua_line(PermissionEffect::Pass, &RuleMatcher::default(), None).is_none());
        assert_eq!(lua_string("é"), r#""\195\169""#);
    }
}
