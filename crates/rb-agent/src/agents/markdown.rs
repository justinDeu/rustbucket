//! An agent definition written as a Markdown file (`agents/*.md` of a
//! plugin, `rb.agents.load_markdown`): front matter for the fields, the body
//! for the prompt.
//!
//! ```text
//! ---
//! name: scout
//! description: Reads code and reports
//! tools: read_file, grep, glob
//! model: anthropic/claude-sonnet-4-5
//! ---
//! You read code and report what you find.
//! ```

use super::definition::{
    AgentContext, AgentDefinition, AgentModelDefaults, AgentPermissionDefaults, AgentPrompt,
    SpawnCapability, ToolCapability,
};
use anyhow::{Result, anyhow, bail};
use rb_schema::session::SpawnIsolation;
use rb_tools::frontmatter;
use std::collections::BTreeMap;

/// The front matter keys the loader reads.
const KNOWN_KEYS: &[&str] = &["name", "description", "tools", "model", "isolation"];

/// How a file is turned into a definition.
#[derive(Clone, Debug, Default)]
pub struct MarkdownOptions {
    /// The name when the front matter has none: a plugin's file stem.
    pub name: Option<String>,
    /// Put in front of the name as `<prefix>:<name>`.
    pub prefix: Option<String>,
    /// Renames the tools a file lists, for files written for another harness
    /// (`Read` is `read_file`). A tool the map does not name stays as it is.
    pub tool_map: BTreeMap<String, String>,
}

/// A parsed file and what the loader did not read of it.
#[derive(Clone, Debug)]
pub struct LoadedAgent {
    pub agent: AgentDefinition,
    /// Front matter keys the loader does not know. They are left out.
    pub ignored: Vec<String>,
}

/// Parse an agent file. `tools` absent gives the agent every tool its parent
/// allows, as an agent file of Claude Code does.
pub fn parse_agent_markdown(text: &str, options: &MarkdownOptions) -> Result<LoadedAgent> {
    let doc = frontmatter::parse(text)?;
    let local = doc
        .text("name")
        .map(str::to_string)
        .or_else(|| options.name.clone())
        .ok_or_else(|| anyhow!("the agent has no name: add `name:` to the front matter"))?;
    if !valid_part(&local) {
        bail!("the agent name {local:?} is not [a-z0-9_.-]{{1,64}}");
    }
    let name = match &options.prefix {
        Some(prefix) => format!("{prefix}:{local}"),
        None => local.clone(),
    };
    let prompt = doc.body.trim();
    if prompt.is_empty() {
        bail!("the agent {name} has no prompt: the body of the file is empty");
    }
    let tools = match doc.list("tools") {
        None => ToolCapability::All,
        Some(items) if items.iter().any(|item| item == "*") => ToolCapability::All,
        Some(items) if items.is_empty() => ToolCapability::None,
        Some(items) => ToolCapability::Named {
            names: items
                .into_iter()
                .map(|tool| options.tool_map.get(&tool).cloned().unwrap_or(tool))
                .collect(),
        },
    };
    let mut model = AgentModelDefaults::default();
    if let Some(spec) = doc.text("model") {
        match spec.split_once('/') {
            Some((provider, model_name)) if !provider.is_empty() && !model_name.is_empty() => {
                model.provider = Some(provider.to_string());
                model.name = Some(model_name.to_string());
            }
            _ => model.name = Some(spec.to_string()),
        }
    }
    let isolation = match doc.text("isolation") {
        None => SpawnIsolation::default(),
        Some("shared") => SpawnIsolation::Shared,
        Some("worktree") => SpawnIsolation::Worktree,
        Some("project_worktree") => SpawnIsolation::ProjectWorktree,
        Some(other) => {
            bail!(
                "the agent {name}: isolation must be \"shared\", \"worktree\" or \"project_worktree\", got {other:?}"
            )
        }
    };
    let ignored = doc
        .unknown_keys(KNOWN_KEYS)
        .into_iter()
        .map(str::to_string)
        .collect();
    Ok(LoadedAgent {
        agent: AgentDefinition {
            name,
            label: local,
            description: doc.text("description").unwrap_or_default().to_string(),
            prompt: AgentPrompt::Text {
                text: prompt.to_string(),
            },
            model,
            tools,
            permission: AgentPermissionDefaults::default(),
            spawn: SpawnCapability::default(),
            context: AgentContext::default(),
            output_schema: None,
            limits: Default::default(),
            isolation,
        },
        ignored,
    })
}

fn valid_part(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCOUT: &str = "---\nname: scout\ndescription: Reads code\ntools: Read, grep\n\
                         model: anthropic/claude-sonnet-4-5\ncolor: red\n---\nYou read code.\n";

    #[test]
    fn a_file_becomes_a_definition() {
        let options = MarkdownOptions {
            prefix: Some("tools".into()),
            tool_map: BTreeMap::from([("Read".to_string(), "read_file".to_string())]),
            ..Default::default()
        };
        let loaded = parse_agent_markdown(SCOUT, &options).unwrap();
        let agent = loaded.agent;
        assert_eq!(agent.name, "tools:scout");
        assert_eq!(agent.label, "scout");
        assert_eq!(agent.description, "Reads code");
        assert_eq!(
            agent.tools,
            ToolCapability::Named {
                names: vec!["read_file".into(), "grep".into()]
            }
        );
        assert_eq!(agent.model.provider.as_deref(), Some("anthropic"));
        assert_eq!(agent.model.name.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(
            agent.prompt,
            AgentPrompt::Text {
                text: "You read code.".into()
            }
        );
        assert_eq!(loaded.ignored, ["color"]);
    }

    #[test]
    fn the_file_stem_names_an_agent_with_no_name_and_no_tools_means_all() {
        let options = MarkdownOptions {
            name: Some("stem".into()),
            ..Default::default()
        };
        let agent = parse_agent_markdown("Just a prompt.\n", &options)
            .unwrap()
            .agent;
        assert_eq!(agent.name, "stem");
        assert_eq!(agent.tools, ToolCapability::All);
        assert_eq!(agent.model, AgentModelDefaults::default());
    }

    #[test]
    fn a_nameless_promptless_or_badly_named_file_is_refused() {
        let none = MarkdownOptions::default();
        assert!(
            parse_agent_markdown("---\ndescription: x\n---\nbody", &none)
                .unwrap_err()
                .to_string()
                .contains("no name")
        );
        let named = MarkdownOptions {
            name: Some("a".into()),
            ..Default::default()
        };
        assert!(
            parse_agent_markdown("---\ndescription: x\n---\n", &named)
                .unwrap_err()
                .to_string()
                .contains("no prompt")
        );
        assert!(parse_agent_markdown("---\nname: Bad Name\n---\nx", &none).is_err());
    }

    #[test]
    fn the_isolation_key_sets_the_workspace_and_a_bad_value_refuses() {
        let options = MarkdownOptions {
            name: Some("iso".into()),
            ..Default::default()
        };
        let agent = parse_agent_markdown("---\nisolation: worktree\n---\nGo.\n", &options)
            .unwrap()
            .agent;
        assert_eq!(agent.isolation, SpawnIsolation::Worktree);
        let agent = parse_agent_markdown("---\nisolation: project_worktree\n---\nGo.\n", &options)
            .unwrap()
            .agent;
        assert_eq!(agent.isolation, SpawnIsolation::ProjectWorktree);
        let agent = parse_agent_markdown("---\nisolation: shared\n---\nGo.\n", &options)
            .unwrap()
            .agent;
        assert_eq!(agent.isolation, SpawnIsolation::Shared);
        let plain = parse_agent_markdown("Go.\n", &options).unwrap().agent;
        assert_eq!(plain.isolation, SpawnIsolation::Shared);
        let error = parse_agent_markdown("---\nisolation: copy\n---\nGo.\n", &options)
            .unwrap_err()
            .to_string();
        assert!(error.contains("isolation must be"), "{error}");
    }
}
