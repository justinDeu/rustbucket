//! The commands a session offers, from every source, and the name lookup.
//!
//! Three sources feed one list: the commands scripts and plugin files
//! registered (the runtime's own, such as `compact`, among them), the skills
//! on disk and the prompts of the session's MCP servers. The list is built when a client asks, so a skill
//! file written a moment ago and a server that connected a moment ago are
//! in it.
//!
//! When two sources offer one full name the first of these wins: a
//! registered command, a skill, an MCP prompt.

use super::registry::{CommandRegistry, Registered};
use rb_schema::ipc::{
    CommandArgInfo, CommandInfo, CommandKind, McpPromptInfo, McpServerInfo, McpServerState,
};
use rb_tools::skills::FoundSkill;
use std::collections::{BTreeMap, BTreeSet};

/// What running an entry does.
#[derive(Clone, Debug)]
pub enum Source {
    Registered(Registered),
    Skill(FoundSkill),
    Mcp {
        server: String,
        prompt: McpPromptInfo,
    },
}

/// One command: how it is listed and what runs it.
#[derive(Clone, Debug)]
pub struct Entry {
    pub info: CommandInfo,
    pub source: Source,
}

/// What the lists are built from.
pub struct Inputs<'a> {
    pub registry: &'a CommandRegistry,
    /// Every skill found. Those that are not user-invocable are left out
    /// here.
    pub skills: Vec<FoundSkill>,
    pub mcp: Vec<McpServerInfo>,
}

/// Why a name did not resolve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unresolved {
    Unknown,
    /// Several commands answer to it: their full names.
    Ambiguous(Vec<String>),
}

impl Unresolved {
    pub fn message(&self, name: &str) -> String {
        match self {
            Unresolved::Unknown => format!("unknown command: {name}"),
            Unresolved::Ambiguous(names) => {
                format!("{name} is ambiguous: use {}", names.join(" or "))
            }
        }
    }
}

/// A plugin's command whose name carries no plugin: only a plugin of the
/// runtime's origin registers one, so it is the harness's own.
pub fn runtime_owned(entry: &Registered) -> bool {
    entry.plugin.is_none() && entry.owner.starts_with("plugin:")
}

fn registered_info(entry: &Registered) -> CommandInfo {
    CommandInfo {
        name: entry.name.clone(),
        short: None,
        description: entry.spec.description.clone(),
        kind: if entry.owner == "host" || runtime_owned(entry) {
            CommandKind::Builtin
        } else {
            CommandKind::Plugin
        },
        owner: entry.owner.clone(),
        args: entry
            .spec
            .args
            .iter()
            .map(|arg| CommandArgInfo {
                name: arg.name.clone(),
                required: arg.required,
                description: arg.description.clone(),
                complete: arg.complete.clone(),
            })
            .collect(),
        arg_hint: entry.spec.arg_hint.clone(),
        aliases: entry.spec.aliases.clone(),
        hidden: entry.spec.hidden,
    }
}

fn skill_info(found: &FoundSkill) -> CommandInfo {
    CommandInfo {
        name: found.skill.name.clone(),
        short: None,
        description: found.skill.description.clone(),
        kind: CommandKind::Skill,
        owner: found.owner.clone(),
        args: Vec::new(),
        arg_hint: found.skill.argument_hint.clone(),
        aliases: Vec::new(),
        hidden: false,
    }
}

fn mcp_info(server: &str, prompt: &McpPromptInfo) -> CommandInfo {
    CommandInfo {
        name: format!("{server}:{}", prompt.name),
        short: None,
        description: prompt.description.clone().unwrap_or_default(),
        kind: CommandKind::Mcp,
        owner: format!("mcp:{server}"),
        args: prompt
            .arguments
            .iter()
            .map(|arg| CommandArgInfo {
                name: arg.name.clone(),
                required: arg.required,
                description: arg.description.clone(),
                complete: None,
            })
            .collect(),
        arg_hint: None,
        aliases: Vec::new(),
        hidden: false,
    }
}

/// The part of a name after its plugin, for the commands a plugin owns.
fn local_of(entry: &Entry) -> Option<&str> {
    let plugin = match &entry.source {
        Source::Registered(registered) => registered.plugin.as_deref(),
        Source::Skill(found) => found.skill.plugin.as_deref(),
        _ => None,
    }?;
    entry
        .info
        .name
        .strip_prefix(plugin)
        .and_then(|rest| rest.strip_prefix(':'))
}

/// Build the list: every source, the first of two same-named entries kept,
/// the disabled names left out, short names set where nothing else answers
/// to them. Sorted by name.
pub fn build(inputs: Inputs<'_>) -> Vec<Entry> {
    let mut by_name: BTreeMap<String, Entry> = BTreeMap::new();
    let mut add = |entry: Entry| {
        by_name.entry(entry.info.name.clone()).or_insert(entry);
    };
    for registered in inputs.registry.entries() {
        add(Entry {
            info: registered_info(registered),
            source: Source::Registered(registered.clone()),
        });
    }
    for found in inputs.skills.into_iter().filter(|f| f.skill.user_invocable) {
        add(Entry {
            info: skill_info(&found),
            source: Source::Skill(found),
        });
    }
    for server in inputs.mcp {
        if server.state != McpServerState::Ready {
            continue;
        }
        for prompt in &server.prompts {
            add(Entry {
                info: mcp_info(&server.name, prompt),
                source: Source::Mcp {
                    server: server.name.clone(),
                    prompt: prompt.clone(),
                },
            });
        }
    }
    let mut entries: Vec<Entry> = by_name
        .into_values()
        .filter(|entry| !inputs.registry.is_disabled(&entry.info.name))
        .collect();

    // An alias another command's name or alias claims first is dropped, so
    // one word never runs two commands.
    let names: BTreeSet<String> = entries.iter().map(|e| e.info.name.clone()).collect();
    let mut claimed: BTreeSet<String> = BTreeSet::new();
    for entry in &mut entries {
        entry.info.aliases.retain(|alias| {
            !names.contains(alias)
                && !inputs.registry.is_disabled(alias)
                && claimed.insert(alias.clone())
        });
    }

    // A short name answers when exactly one plugin command has it and no
    // full name or alias is the same word.
    let mut locals: BTreeMap<String, usize> = BTreeMap::new();
    for entry in &entries {
        if let Some(local) = local_of(entry) {
            *locals.entry(local.to_string()).or_default() += 1;
        }
    }
    let aliases: BTreeSet<&str> = entries
        .iter()
        .flat_map(|e| e.info.aliases.iter().map(String::as_str))
        .collect();
    let shorts: Vec<Option<String>> = entries
        .iter()
        .map(|entry| {
            let local = local_of(entry)?;
            (locals[local] == 1 && !names.contains(local) && !aliases.contains(local))
                .then(|| local.to_string())
        })
        .collect();
    for (entry, short) in entries.iter_mut().zip(shorts) {
        entry.info.short = short;
    }
    entries
}

/// The entry `name` runs: a full name, else an alias, else a short name.
pub fn resolve<'a>(entries: &'a [Entry], name: &str) -> Result<&'a Entry, Unresolved> {
    let name = name.trim_start_matches('/');
    if let Some(entry) = entries.iter().find(|e| e.info.name == name) {
        return Ok(entry);
    }
    let by_word: Vec<&Entry> = entries
        .iter()
        .filter(|e| {
            e.info.aliases.iter().any(|a| a == name) || e.info.short.as_deref() == Some(name)
        })
        .collect();
    match by_word.as_slice() {
        [] => {
            // A word that two plugins' commands share is ambiguous, not
            // unknown: say which.
            let sharing: Vec<String> = entries
                .iter()
                .filter(|entry| local_of(entry) == Some(name))
                .map(|entry| entry.info.name.clone())
                .collect();
            if sharing.len() > 1 {
                Err(Unresolved::Ambiguous(sharing))
            } else {
                Err(Unresolved::Unknown)
            }
        }
        [only] => Ok(only),
        many => Err(Unresolved::Ambiguous(
            many.iter().map(|e| e.info.name.clone()).collect(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::registry::{Action, CommandSpec};
    use rb_schema::ipc::McpPromptArgument;
    use rb_tools::skills::Skill;
    use std::path::PathBuf;

    fn skill(name: &str, plugin: Option<&str>) -> FoundSkill {
        FoundSkill {
            skill: Skill {
                name: name.to_string(),
                description: format!("skill {name}"),
                user_invocable: true,
                allowed_tools: Vec::new(),
                triggers: Vec::new(),
                argument_hint: None,
                body: String::new(),
                plugin: plugin.map(str::to_string),
            },
            root: PathBuf::from("/skills"),
            owner: plugin.map_or("user".to_string(), |p| format!("plugin:{p}")),
        }
    }

    fn registered(plugin: Option<&str>, local: &str) -> Registered {
        Registered {
            name: crate::commands::registry::full_name(plugin, local),
            plugin: plugin.map(str::to_string),
            local: local.to_string(),
            owner: plugin.map_or("user".to_string(), |p| format!("plugin:{p}")),
            spec: CommandSpec {
                description: format!("registered {local}"),
                ..CommandSpec::default()
            },
            action: Action::Lua,
        }
    }

    fn server(name: &str, state: McpServerState, prompts: &[&str]) -> McpServerInfo {
        McpServerInfo {
            name: name.to_string(),
            state,
            scope: "user".into(),
            transport: "stdio".into(),
            target: "x".into(),
            source: None,
            env_names: Vec::new(),
            protocol_version: None,
            tools: Vec::new(),
            prompts: prompts
                .iter()
                .map(|p| McpPromptInfo {
                    name: p.to_string(),
                    description: Some("a prompt".into()),
                    arguments: vec![McpPromptArgument {
                        name: "n".into(),
                        description: None,
                        required: true,
                    }],
                })
                .collect(),
            resource_count: 0,
            error: None,
            warnings: Vec::new(),
            stderr_tail: None,
        }
    }

    fn names(entries: &[Entry]) -> Vec<&str> {
        entries.iter().map(|e| e.info.name.as_str()).collect()
    }

    #[test]
    fn every_source_is_listed_and_a_server_that_is_not_ready_adds_nothing() {
        let mut registry = CommandRegistry::default();
        registry.register(registered(Some("kit"), "hello")).unwrap();
        let entries = build(Inputs {
            registry: &registry,
            skills: vec![skill("review", None), skill("kit:audit", Some("kit"))],
            mcp: vec![
                server("docs", McpServerState::Ready, &["summarize"]),
                server("wiki", McpServerState::Failed, &["lost"]),
            ],
        });
        assert_eq!(
            names(&entries),
            ["docs:summarize", "kit:audit", "kit:hello", "review"]
        );
        let docs = entries
            .iter()
            .find(|e| e.info.name == "docs:summarize")
            .unwrap();
        assert_eq!(docs.info.kind, CommandKind::Mcp);
        assert_eq!(docs.info.owner, "mcp:docs");
        assert!(docs.info.args[0].required);
        assert_eq!(docs.info.short, None);
    }

    #[test]
    fn a_skill_that_is_not_user_invocable_is_not_a_command() {
        let mut hidden = skill("model-only", None);
        hidden.skill.user_invocable = false;
        let entries = build(Inputs {
            registry: &CommandRegistry::default(),
            skills: vec![hidden],
            mcp: Vec::new(),
        });
        assert!(names(&entries).is_empty());
    }

    #[test]
    fn precedence_is_registered_then_skill_then_mcp() {
        let mut registry = CommandRegistry::default();
        registry.register(registered(None, "review")).unwrap();
        let entries = build(Inputs {
            registry: &registry,
            skills: vec![skill("review", None), skill("docs:p", None)],
            mcp: vec![server("docs", McpServerState::Ready, &["p"])],
        });
        let source =
            |name: &str| match &entries.iter().find(|e| e.info.name == name).unwrap().source {
                Source::Registered(_) => "registered",
                Source::Skill(_) => "skill",
                Source::Mcp { .. } => "mcp",
            };
        assert_eq!(source("review"), "registered");
        assert_eq!(source("docs:p"), "skill");
    }

    #[test]
    fn disabling_hides_a_name_from_every_source() {
        let mut registry = CommandRegistry::default();
        registry
            .register(registered(Some("prompt"), "compact"))
            .unwrap();
        registry.disable("prompt:compact", "user").unwrap();
        registry.disable("review", "user").unwrap();
        let entries = build(Inputs {
            registry: &registry,
            skills: vec![skill("review", None)],
            mcp: Vec::new(),
        });
        assert!(entries.is_empty(), "{:?}", names(&entries));
    }

    #[test]
    fn a_short_name_needs_exactly_one_owner_and_no_competing_word() {
        let mut registry = CommandRegistry::default();
        registry.register(registered(Some("a"), "only")).unwrap();
        registry.register(registered(Some("a"), "both")).unwrap();
        registry.register(registered(Some("b"), "both")).unwrap();
        registry.register(registered(Some("a"), "review")).unwrap();
        let entries = build(Inputs {
            registry: &registry,
            skills: vec![skill("review", None)],
            mcp: Vec::new(),
        });
        let short = |name: &str| {
            entries
                .iter()
                .find(|e| e.info.name == name)
                .unwrap()
                .info
                .short
                .clone()
        };
        assert_eq!(short("a:only").as_deref(), Some("only"));
        assert_eq!(short("a:both"), None);
        assert_eq!(short("b:both"), None);
        assert_eq!(short("a:review"), None, "the user's skill has the word");
        assert_eq!(resolve(&entries, "only").unwrap().info.name, "a:only");
        assert_eq!(resolve(&entries, "review").unwrap().info.name, "review");
        assert_eq!(
            resolve(&entries, "both").unwrap_err(),
            Unresolved::Ambiguous(vec!["a:both".into(), "b:both".into()])
        );
        assert_eq!(
            resolve(&entries, "nothing").unwrap_err(),
            Unresolved::Unknown
        );
        assert_eq!(resolve(&entries, "/a:only").unwrap().info.name, "a:only");
    }

    #[test]
    fn an_alias_resolves_unless_a_name_or_an_earlier_alias_has_it() {
        let mut registry = CommandRegistry::default();
        let mut one = registered(None, "one");
        one.spec.aliases = vec!["o".into(), "compact".into()];
        registry.register(one).unwrap();
        let mut compact = registered(Some("prompt"), "compact");
        // A runtime component's command has a bare name.
        compact.name = "compact".into();
        compact.plugin = None;
        registry.register(compact).unwrap();
        let entries = build(Inputs {
            registry: &registry,
            skills: Vec::new(),
            mcp: Vec::new(),
        });
        assert_eq!(resolve(&entries, "o").unwrap().info.name, "one");
        assert_eq!(
            resolve(&entries, "compact").unwrap().info.name,
            "compact",
            "a name beats an alias"
        );
        let one = entries.iter().find(|e| e.info.name == "one").unwrap();
        assert_eq!(one.info.aliases, ["o"]);
        let compact = entries.iter().find(|e| e.info.name == "compact").unwrap();
        assert_eq!(compact.info.kind, CommandKind::Builtin, "the runtime's own");
        assert_eq!(compact.info.short, None);
    }
}
