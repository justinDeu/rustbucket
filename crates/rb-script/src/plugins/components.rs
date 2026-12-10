//! What a plugin directory holds besides Lua (plugins 1.1): the halves its
//! directories imply, and the declarative components a host with no Lua
//! still gets.
//!
//! Skills join the session's `SkillRoots` (read from the binary for a plugin
//! that ships in it), `hooks.json` feeds the command
//! hooks, `mcp.json` feeds the MCP server files at the plugin layer. Agents,
//! commands, prompt files, tool declarations and themes are listed here as
//! paths for the items that consume them.

use super::manifest::valid_name_part;
use crate::hooks::CommandHookSpec;
use rb_lua::PluginRoot;
use rb_schema::plugin::{Halves, Phase, PluginDiagnostic, PluginLimits, Severity};
use rb_schema::registry::Layer;
use rb_tools::skills::SkillSource;
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

/// The `mcp.json` of a plugin, read but not yet parsed: parsing needs the
/// session's environment for `${VAR}` references.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpFile {
    pub plugin: String,
    pub text: String,
    /// Where it came from, for messages.
    pub source: String,
    /// The plugin's directory, for `${RUSTBUCKET_PLUGIN_ROOT}`.
    pub dir: Option<PathBuf>,
}

/// The declarative components of one plugin.
#[derive(Clone, Debug, Default)]
pub struct Components {
    /// The plugin's `skills/`, when it has skills: the directory on disk, or
    /// the skills parsed from the embedded files.
    pub skills: Option<SkillSource>,
    /// `agents/*.md`, as paths in the plugin.
    pub agents: Vec<String>,
    /// `commands/*.md`.
    pub commands: Vec<String>,
    /// `prompts/*.md`.
    pub prompts: Vec<String>,
    /// `tools/*.json`.
    pub tools: Vec<String>,
    /// `themes/*.lua`.
    pub themes: Vec<String>,
    /// `doc/*.md`.
    pub docs: Vec<String>,
    /// The command hooks of `hooks.json`, with ids `<plugin>.<id>`.
    pub hooks: Vec<CommandHookSpec>,
    pub mcp: Option<McpFile>,
}

/// Which VMs the plugin has code for.
pub fn halves(root: &PluginRoot) -> Halves {
    let has_lua = |dir: &str| root.list(dir).iter().any(|name| name.ends_with(".lua"));
    Halves {
        session: has_lua("plugin") || has_lua("after/plugin"),
        daemon: has_lua("service") || has_lua("after/service"),
        ui: has_lua("ui") || has_lua("after/ui"),
    }
}

/// The files of `dir` with extension `ext`, as paths in the plugin.
fn files(root: &PluginRoot, dir: &str, ext: &str) -> Vec<String> {
    root.list(dir)
        .into_iter()
        .filter(|name| name.ends_with(ext))
        .map(|name| format!("{dir}/{name}"))
        .filter(|rel| root.is_file(rel))
        .collect()
}

/// Collect the components of plugin `name`. Problems are diagnostics, and
/// the rest of the plugin still loads.
pub fn collect(
    name: &str,
    root: &PluginRoot,
    dir: Option<&PathBuf>,
    limits: PluginLimits,
    layer: Layer,
    now: &str,
) -> (Components, Vec<PluginDiagnostic>) {
    let mut diagnostics = Vec::new();
    let mut diag = |severity: Severity, file: &str, message: String| {
        let mut d =
            PluginDiagnostic::new(Some(name), layer, severity, Phase::Resolve, message, now);
        d.file = Some(file.to_string());
        diagnostics.push(d);
    };
    let mut components = Components {
        agents: files(root, "agents", ".md"),
        commands: files(root, "commands", ".md"),
        prompts: files(root, "prompts", ".md"),
        tools: files(root, "tools", ".json"),
        themes: files(root, "themes", ".lua"),
        docs: files(root, "doc", ".md"),
        ..Components::default()
    };

    let skill_dirs = root.list("skills");
    if !skill_dirs.is_empty() {
        components.skills = Some(match dir {
            Some(dir) => SkillSource::Dir(dir.join("skills")),
            // Embedded files: nothing on disk to scan, so read them now.
            None => {
                let mut skills = Vec::new();
                for skill in skill_dirs {
                    let file = format!("skills/{skill}/SKILL.md");
                    let Some(text) = root.read(&file) else {
                        continue;
                    };
                    match rb_tools::skills::parse_skill(&text) {
                        Ok(parsed) => skills.push(parsed),
                        Err(e) => diag(Severity::Error, &file, format!("not a skill: {e}")),
                    }
                }
                SkillSource::Embedded(skills)
            }
        });
    }

    if let Some(text) = root.read("hooks.json") {
        let (hooks, problems) = parse_hooks(&text, name, limits);
        components.hooks = hooks;
        for problem in problems {
            diag(Severity::Error, "hooks.json", problem);
        }
    }
    if let Some(text) = root.read("mcp.json") {
        components.mcp = Some(McpFile {
            plugin: name.to_string(),
            text,
            source: match dir {
                Some(dir) => dir.join("mcp.json").display().to_string(),
                None => format!("bundled:{name}/mcp.json"),
            },
            dir: dir.cloned(),
        });
    }
    (components, diagnostics)
}

/// The command hooks of a plugin's `hooks.json` (lua-api 3.6):
/// `{ "hooks": [ ... ] }`, each entry the shape `rb.hooks.register_command`
/// takes. An entry that does not read is skipped with its reason.
///
/// A hook's id is `<plugin>.<id>`, or `<plugin>.hook-<n>` with none. Its
/// owner is `plugin:<name>`, so a note it queues is attributed to the
/// plugin and never to the user. A `timeout_ms` above the plugin's ceiling is
/// cut to it.
pub fn parse_hooks(
    text: &str,
    plugin: &str,
    limits: PluginLimits,
) -> (Vec<CommandHookSpec>, Vec<String>) {
    let mut problems = Vec::new();
    let root: Value = match serde_json::from_str(text) {
        Ok(root) => root,
        Err(e) => return (Vec::new(), vec![format!("not valid JSON: {e}")]),
    };
    let entries = match root.as_object() {
        Some(map) => {
            for key in map.keys().filter(|key| key.as_str() != "hooks") {
                problems.push(format!("unknown key \"{key}\""));
            }
            match map.get("hooks") {
                Some(Value::Array(entries)) => entries.clone(),
                _ => {
                    problems.push("expected \"hooks\" to be an array".to_string());
                    return (Vec::new(), problems);
                }
            }
        }
        None => {
            return (
                Vec::new(),
                vec!["expected an object with a \"hooks\" array".to_string()],
            );
        }
    };
    let ceiling = Duration::from_millis(limits.hook_timeout_max_ms);
    let owner = format!("plugin:{plugin}");
    let mut hooks: Vec<CommandHookSpec> = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let mut entry = entry.clone();
        let local = match entry.get("id") {
            None | Some(Value::Null) => format!("hook-{}", index + 1),
            Some(Value::String(id)) if valid_name_part(id) => id.clone(),
            Some(other) => {
                problems.push(format!(
                    "hooks[{index}]: the id {other} is not a name of [a-z0-9_.-]{{1,64}}"
                ));
                continue;
            }
        };
        let id = format!("{plugin}.{local}");
        if hooks.iter().any(|spec| spec.meta.id == id) {
            problems.push(format!("hooks[{index}]: the id {id} is already taken"));
            continue;
        }
        if let Some(map) = entry.as_object_mut() {
            map.insert("id".to_string(), Value::String(id.clone()));
        }
        match CommandHookSpec::parse(&entry, index, &owner) {
            Ok(mut spec) => {
                if spec.meta.timeout > ceiling {
                    problems.push(format!(
                        "hooks[{index}] ({id}): timeout_ms is above the plugin's ceiling of {} ms. Using the ceiling",
                        limits.hook_timeout_max_ms
                    ));
                    spec.meta.timeout = ceiling;
                }
                hooks.push(spec);
            }
            Err(reason) => problems.push(format!("hooks[{index}]: {reason}. The hook is skipped")),
        }
    }
    (hooks, problems)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::hook::HookEvent;

    fn write(dir: &std::path::Path, rel: &str, text: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn halves_follow_the_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let root = PluginRoot::Dir(tmp.path().into());
        assert_eq!(halves(&root), Halves::default(), "no Lua, no halves");
        write(tmp.path(), "ui/a.lua", "");
        assert_eq!(
            halves(&root),
            Halves {
                session: false,
                daemon: false,
                ui: true
            }
        );
        write(tmp.path(), "after/plugin/z.lua", "");
        write(tmp.path(), "service/readme.txt", "not lua");
        assert_eq!(
            halves(&root),
            Halves {
                session: true,
                daemon: false,
                ui: true
            }
        );
        write(tmp.path(), "after/service/s.lua", "");
        assert!(halves(&root).daemon);
    }

    #[test]
    fn components_list_their_files_and_find_skills_hooks_and_mcp() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "agents/reviewer.md", "---\n---\n");
        write(tmp.path(), "commands/ship.md", "x");
        write(tmp.path(), "commands/notes.txt", "x");
        write(tmp.path(), "prompts/p.md", "x");
        write(tmp.path(), "tools/t.json", "{}");
        write(tmp.path(), "themes/dark.lua", "");
        write(tmp.path(), "doc/readme.md", "x");
        write(
            tmp.path(),
            "skills/audit/SKILL.md",
            "---\nname: audit\ndescription: d\n---\n",
        );
        write(
            tmp.path(),
            "hooks.json",
            r#"{"hooks":[{"id":"guard","event":"tool.call","command":["g"],"guard":true}]}"#,
        );
        write(tmp.path(), "mcp.json", r#"{"mcpServers":{}}"#);
        let dir = tmp.path().to_path_buf();
        let (c, diags) = collect(
            "demo",
            &PluginRoot::Dir(dir.clone()),
            Some(&dir),
            PluginLimits::default(),
            Layer::Session,
            "t",
        );
        assert!(diags.is_empty(), "{diags:?}");
        assert_eq!(c.agents, ["agents/reviewer.md"]);
        assert_eq!(c.commands, ["commands/ship.md"], "only .md");
        assert_eq!(c.prompts, ["prompts/p.md"]);
        assert_eq!(c.tools, ["tools/t.json"]);
        assert_eq!(c.themes, ["themes/dark.lua"]);
        assert_eq!(c.docs, ["doc/readme.md"]);
        assert!(matches!(c.skills, Some(SkillSource::Dir(d)) if d == dir.join("skills")));
        assert_eq!(c.hooks.len(), 1);
        assert_eq!(c.hooks[0].meta.id, "demo.guard");
        assert_eq!(c.hooks[0].meta.owner, "plugin:demo");
        assert_eq!(c.hooks[0].meta.event, HookEvent::ToolCall);
        assert!(c.hooks[0].meta.guard);
        let mcp = c.mcp.expect("mcp.json");
        assert_eq!(mcp.plugin, "demo");
        assert_eq!(mcp.dir, Some(dir));
    }

    #[test]
    fn a_plugin_with_nothing_has_no_components() {
        let tmp = tempfile::tempdir().unwrap();
        let (c, diags) = collect(
            "empty",
            &PluginRoot::Dir(tmp.path().into()),
            Some(&tmp.path().to_path_buf()),
            PluginLimits::default(),
            Layer::User,
            "t",
        );
        assert!(diags.is_empty());
        assert!(c.skills.is_none() && c.hooks.is_empty() && c.mcp.is_none());
    }

    #[test]
    fn hook_ids_take_the_plugin_prefix_and_a_default_counts_from_one() {
        let (hooks, problems) = parse_hooks(
            r#"{"hooks":[
                {"event":"tool.call","command":"a"},
                {"id":"two","event":"turn.complete","command":"b"}
            ]}"#,
            "demo",
            PluginLimits::default(),
        );
        assert!(problems.is_empty(), "{problems:?}");
        let ids: Vec<&str> = hooks.iter().map(|h| h.meta.id.as_str()).collect();
        assert_eq!(ids, ["demo.hook-1", "demo.two"]);
    }

    #[test]
    fn a_bad_entry_costs_one_hook_and_says_why() {
        let (hooks, problems) = parse_hooks(
            r#"{"hooks":[
                {"id":"ok","event":"tool.call","command":"a"},
                {"id":"bad event","event":"tool.call","command":"a"},
                {"id":"nope","event":"no.such.event","command":"a"},
                {"id":"ok","event":"tool.call","command":"c"},
                {"id":"fmt","event":"tool.call","command":"a","format":"claude"}
            ]}"#,
            "demo",
            PluginLimits::default(),
        );
        assert_eq!(hooks.len(), 1);
        assert_eq!(problems.len(), 4, "{problems:?}");
        assert!(problems[0].contains("not a name"));
        assert!(problems[1].contains("unknown event"));
        assert!(problems[2].contains("already taken"));
        assert!(problems[3].contains("unsupported format"));
    }

    #[test]
    fn a_timeout_above_the_ceiling_is_cut_and_raising_the_ceiling_lifts_it() {
        let text =
            r#"{"hooks":[{"id":"slow","event":"tool.call","command":"a","timeout_ms":120000}]}"#;
        let (hooks, problems) = parse_hooks(text, "demo", PluginLimits::default());
        assert_eq!(hooks[0].meta.timeout, Duration::from_millis(60_000));
        assert_eq!(problems.len(), 1);
        let raised = PluginLimits {
            hook_timeout_max_ms: 180_000,
        };
        let (hooks, problems) = parse_hooks(text, "demo", raised);
        assert_eq!(hooks[0].meta.timeout, Duration::from_millis(120_000));
        assert!(problems.is_empty());
    }

    #[test]
    fn hooks_json_must_be_an_object_with_a_hooks_array() {
        assert!(parse_hooks("[]", "d", PluginLimits::default()).1[0].contains("object"));
        assert!(parse_hooks("{", "d", PluginLimits::default()).1[0].contains("not valid JSON"));
        assert!(parse_hooks(r#"{"hooks":1}"#, "d", PluginLimits::default()).1[0].contains("array"));
        let (_, problems) = parse_hooks(r#"{"hooks":[],"extra":1}"#, "d", PluginLimits::default());
        assert!(problems[0].contains("unknown key"));
    }

    /// Embedded skills are read from the table, and one that does not parse
    /// is an error of its file while the others load.
    #[test]
    fn embedded_skills_are_read_from_the_binary() {
        static TABLE: &[(&str, &str)] = &[
            ("p/skills/bad/SKILL.md", "---"),
            (
                "p/skills/good/SKILL.md",
                "---\nname: good\ndescription: d\n---\nBody\n",
            ),
        ];
        let root = PluginRoot::embedded_under(TABLE, "p/");
        let (c, diags) = collect(
            "p",
            &root,
            None,
            PluginLimits::default(),
            Layer::Plugin,
            "t",
        );
        let Some(SkillSource::Embedded(skills)) = c.skills else {
            panic!("embedded skills: {:?}", c.skills);
        };
        let names: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["good"]);
        assert_eq!(skills[0].body, "Body\n");
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].severity, Severity::Error);
        assert_eq!(diags[0].file.as_deref(), Some("skills/bad/SKILL.md"));
    }
}
