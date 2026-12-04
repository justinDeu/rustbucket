use crate::limits::ToolLimits;
use crate::skills::expansion::expand_skill_args;
use crate::skills::{SkillRoots, discover_skills_with_project, find_skill_with_project};
use crate::{
    Concurrency, Tool, ToolCategory, ToolContext, ToolDescriptor, ToolOutput, ToolPermissionSpec,
};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;

/// The `use_skill` tool lets the agent discover and load skills on its own
/// initiative during a turn, without the user having to invoke them via
/// `/name`.
///
/// Two modes, selected by whether `skill` is present:
///
/// - **List** (`skill` absent): returns a compact list of all available
///   skills (name + description). The agent uses this to decide which skill
///   is relevant.
///
/// - **Load** (`skill` present): finds the named skill, expands
///   `$ARGUMENTS` / `$1..$N` in the body using the optional `args` string,
///   and returns the full expanded instructions. The agent then acts on
///   those instructions for the rest of the turn.
///
/// Dedup: the session's [`LoadedSkills`] tracks which skills were loaded.
/// Calling `use_skill` for the same skill a second time returns a short
/// "already loaded" message instead of the full body, so the model doesn't
/// waste tokens on duplicate content.
/// The skills one session has loaded, by name. It lives in the session's
/// [`ToolState`](crate::ToolState).
#[derive(Clone, Default)]
pub struct LoadedSkills(Arc<Mutex<HashSet<String>>>);

impl LoadedSkills {
    pub(crate) async fn clear(&self) {
        self.0.lock().await.clear();
    }
}

pub struct UseSkillTool {
    descriptor: ToolDescriptor,
    /// Where skills are discovered, on every run, for a caller whose state
    /// holds no roots of its own.
    roots: SkillRoots,
}

impl UseSkillTool {
    pub fn new(roots: SkillRoots) -> Self {
        let descriptor = ToolDescriptor {
            name: "use_skill".to_string(),
            description: "Without `skill`, list the skills with their descriptions. With \
                 `skill`, load that skill's instructions. A second load in one session \
                 returns a short note instead of the body."
                .to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "skill": {
                        "type": "string",
                        "description": "Exact skill name"
                    },
                    "args": {
                        "type": "string",
                        "description": "Arguments for the skill's $ARGUMENTS, $1, $2, …"
                    }
                }
            }),
            category: ToolCategory::Read,
            permission: ToolPermissionSpec {
                category: ToolCategory::Read,
                params: vec![],
            },
            concurrency: Concurrency::Exclusive,
        };

        Self { descriptor, roots }
    }
}

#[async_trait]
impl Tool for UseSkillTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn run(&self, args: serde_json::Value, ctx: &ToolContext) -> ToolOutput {
        self.execute(args, ctx).await.into()
    }
}

impl UseSkillTool {
    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<String> {
        let cwd = ctx.cwd.as_path();
        // A session's own roots, which carry its plugins' skills, win over
        // the ones the tool was built with.
        let roots = ctx.state.get::<SkillRoots>().unwrap_or(&self.roots);
        let skill_name = args.get("skill").and_then(|v| v.as_str());

        // List mode: no skill name provided.
        if skill_name.is_none() || skill_name.unwrap().is_empty() {
            return Self::list_skills(roots, cwd);
        }
        let skill_name = skill_name.unwrap();

        // A caller whose state holds no set gets a fresh one: to it nothing
        // was loaded before.
        let loaded = ctx.state.get::<LoadedSkills>().cloned().unwrap_or_default();
        Self::load_skill(
            roots,
            skill_name,
            &args,
            cwd,
            &loaded,
            ToolLimits::of(&ctx.state).max_loaded_skills,
        )
        .await
    }
}

impl UseSkillTool {
    /// List all discoverable skills (global + project) with name and
    /// description. Returned as a compact human-readable list.
    fn list_skills(roots: &SkillRoots, cwd: &Path) -> Result<String> {
        let skills = discover_skills_with_project(roots, Some(cwd));
        if skills.is_empty() {
            return Ok("No skills available. Skills live in ~/.config/rustbucket/skills/<name>/SKILL.md or .rustbucket/skills/<name>/SKILL.md.".to_string());
        }

        let mut out = String::from("Available skills:\n\n");
        for skill in &skills {
            out.push_str(&format!("- **{}**: {}", skill.name, skill.description));
            if let Some(hint) = &skill.argument_hint {
                out.push_str(&format!(" (args: {})", hint));
            }
            out.push('\n');
        }
        out.push_str(
            "\nCall use_skill with `skill` set to one of these names to load its instructions.",
        );
        Ok(out)
    }

    /// Load a named skill: find it, expand arguments, dedup-check, and
    /// return the full expanded body.
    async fn load_skill(
        roots: &SkillRoots,
        name: &str,
        args: &serde_json::Value,
        cwd: &Path,
        loaded: &LoadedSkills,
        max_loaded: usize,
    ) -> Result<String> {
        let arg_str = args.get("args").and_then(|v| v.as_str()).unwrap_or("");

        // Discover and resolve the skill. A plugin's skill answers to its
        // short name when no other skill has it, and is recorded under its
        // full name.
        let skill = find_skill_with_project(roots, name, Some(cwd)).ok_or_else(|| {
            let available = discover_skills_with_project(roots, Some(cwd));
            if available.is_empty() {
                anyhow!(
                    "unknown skill: '{name}'. No skills are available. \
                     Skills live in ~/.config/rustbucket/skills/<name>/SKILL.md \
                     or .rustbucket/skills/<name>/SKILL.md."
                )
            } else {
                let names: Vec<String> = available.iter().map(|s| s.name.clone()).collect();
                anyhow!(
                    "unknown skill: '{name}'. Available skills: {}",
                    names.join(", ")
                )
            }
        })?;
        let name = skill.name.as_str();

        // Dedup check: if this skill was already loaded in this session,
        // return a short message instead of the full body.
        {
            let loaded = loaded.0.lock().await;
            if loaded.contains(name) {
                return Ok(format!(
                    "Skill '{}' is already loaded for this session. \
                     Its instructions are in context from the previous call.",
                    name
                ));
            }
        }

        // Cap check: don't let one session load unbounded skills.
        {
            let loaded = loaded.0.lock().await;
            if loaded.len() >= max_loaded {
                return Ok(format!(
                    "Skill loading limit reached ({max} skills per session). \
                     The skill '{name}' was not loaded.",
                    max = max_loaded
                ));
            }
        }

        // Expand arguments in the skill body.
        let expanded = expand_skill_args(&skill, arg_str);

        // Record the load for dedup.
        {
            loaded.0.lock().await.insert(name.to_string());
        }

        tracing::info!(
            skill = %name,
            args_len = arg_str.len(),
            body_len = expanded.len(),
            "skill loaded via use_skill tool"
        );

        // Return the skill instructions with a header so the model knows
        // what it's looking at.
        Ok(format!("## Skill: {}\n\n{}", skill.name, expanded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolState;
    use crate::skills::Skill;
    use crate::test_util::in_session;
    use std::fs;

    /// The project layer only, so no global skills dir leaks into a test.
    fn project_roots() -> SkillRoots {
        SkillRoots {
            user: None,
            project: true,
            plugins: Vec::new(),
            registered: Vec::new(),
        }
    }

    /// Helper to write a skill into a project-level `.rustbucket/skills/<name>/` tree
    /// rooted at `project_dir`. Also creates `.git` so
    /// `discover_project_skills_dir` stops at the right boundary.
    fn write_skill(project_dir: &Path, name: &str, desc: &str, body: &str) {
        // Ensure .git exists so discovery stops here.
        fs::create_dir_all(project_dir.join(".git")).unwrap();
        let d = project_dir.join(".rustbucket").join("skills").join(name);
        fs::create_dir_all(&d).unwrap();
        fs::write(
            d.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {desc}\n---\n\n{body}\n"),
        )
        .unwrap();
    }

    #[test]
    fn expand_dollar_zero_untouched() {
        let skill = Skill {
            name: "test".to_string(),
            description: "desc".to_string(),
            user_invocable: true,
            allowed_tools: vec![],
            triggers: vec![],
            argument_hint: None,
            body: "Value: $0 is special".to_string(),
            plugin: None,
        };
        // $0 is not a positional reference (only $1+ are). With empty
        // args the unreferenced-append path doesn't fire, so $0 passes
        // through verbatim.
        assert_eq!(expand_skill_args(&skill, ""), "Value: $0 is special");
        // With non-empty args, the args are appended because $0 is not
        // treated as a reference — matching the contract in app/mod.rs.
        let result = expand_skill_args(&skill, "extra");
        assert!(result.starts_with("Value: $0 is special"));
        assert!(result.contains("extra"));
    }

    // `tools.use_skill.max_loaded` sets how many skills a session may load.
    #[tokio::test]
    async fn the_session_limit_caps_loaded_skills() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["alpha", "beta", "gamma"] {
            write_skill(dir.path(), name, "a skill", "do it");
        }
        let tool = UseSkillTool::new(project_roots());
        let mut state = ToolState::for_session();
        state.insert(ToolLimits {
            max_loaded_skills: 2,
            ..ToolLimits::default()
        });
        let ctx = in_session(dir.path(), &state);
        for name in ["alpha", "beta"] {
            let out = tool
                .run(serde_json::json!({ "skill": name }), &ctx)
                .await
                .into_result()
                .unwrap();
            assert!(out.contains("## Skill"), "{out}");
        }
        let refused = tool
            .run(serde_json::json!({ "skill": "gamma" }), &ctx)
            .await
            .into_result()
            .unwrap();
        assert!(
            refused.contains("Skill loading limit reached (2 skills per session)"),
            "{refused}"
        );

        // With no limits in the state, sixteen is the cap as it always was.
        let fresh = ToolState::for_session();
        let ctx = in_session(dir.path(), &fresh);
        let out = tool
            .run(serde_json::json!({ "skill": "gamma" }), &ctx)
            .await
            .into_result()
            .unwrap();
        assert!(out.contains("## Skill"), "{out}");
    }

    #[tokio::test]
    async fn list_skills_empty() {
        let dir = tempfile::tempdir().unwrap();
        // No .rustbucket/skills — just an empty directory — and no global dir.
        let tool = UseSkillTool::new(project_roots());
        let result = UseSkillTool::list_skills(&tool.roots, dir.path()).unwrap();
        // Should always produce output (even if it's the "no skills" message
        // when both global and project are empty).
        assert!(!result.is_empty());
    }

    #[tokio::test]
    async fn list_skills_with_entries() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "alpha", "first skill", "do alpha");
        write_skill(dir.path(), "beta", "second skill", "do beta");

        let tool = UseSkillTool::new(project_roots());
        let result = UseSkillTool::list_skills(&tool.roots, dir.path()).unwrap();
        assert!(result.contains("alpha"));
        assert!(result.contains("first skill"));
        assert!(result.contains("beta"));
        assert!(result.contains("second skill"));
    }

    #[tokio::test]
    async fn load_skill_found() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(
            dir.path(),
            "review",
            "Code review",
            "Check for bugs.\n\n$ARGUMENTS",
        );

        let tool = UseSkillTool::new(project_roots());
        let args = serde_json::json!({"skill": "review", "args": "src/main.rs"});
        let result = tool
            .run(args, &ToolContext::new(dir.path()))
            .await
            .into_result()
            .unwrap();
        assert!(result.contains("## Skill: review"));
        assert!(result.contains("Check for bugs."));
        assert!(result.contains("src/main.rs"));
    }

    #[tokio::test]
    async fn load_skill_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let tool = UseSkillTool::new(project_roots());
        let args = serde_json::json!({"skill": "nonexistent"});
        let result = tool
            .run(args, &ToolContext::new(dir.path()))
            .await
            .into_result();
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("unknown skill"));
    }

    #[tokio::test]
    async fn load_skill_dedup() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "review", "Code review", "Check for bugs.");

        let tool = UseSkillTool::new(project_roots());

        // First load: should get the full body.
        let session = ToolState::for_session();
        let args1 = serde_json::json!({"skill": "review"});
        let result1 = tool
            .run(args1.clone(), &in_session(dir.path(), &session))
            .await
            .into_result()
            .unwrap();
        assert!(result1.contains("Check for bugs."));

        // Second load: should get the dedup message.
        let result2 = tool
            .run(args1, &in_session(dir.path(), &session))
            .await
            .into_result()
            .unwrap();
        assert!(result2.contains("already loaded"));
        assert!(!result2.contains("Check for bugs."));
    }

    // The loaded set was keyed by the working directory, so a second session
    // in the same directory was told a skill was already in its context.
    #[tokio::test]
    async fn sessions_in_one_directory_load_skills_independently() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "alpha", "first", "Do alpha.");
        let tool = UseSkillTool::new(project_roots());
        let args = serde_json::json!({"skill": "alpha"});

        let sessions = [ToolState::for_session(), ToolState::for_session()];
        for session in &sessions {
            let out = tool
                .run(args.clone(), &in_session(dir.path(), session))
                .await
                .into_result()
                .unwrap();
            assert!(out.contains("Do alpha."), "{out}");
        }

        // The second session's load did not clear the first's: it is still
        // told the skill is already in its context.
        let again = tool
            .run(args, &in_session(dir.path(), &sessions[0]))
            .await
            .into_result()
            .unwrap();
        assert!(again.contains("already loaded"), "{again}");
    }

    #[tokio::test]
    async fn run_without_skill_lists() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "test", "a test skill", "body");

        let tool = UseSkillTool::new(project_roots());

        // No `skill` key at all.
        let args = serde_json::json!({});
        let result = tool
            .run(args, &ToolContext::new(dir.path()))
            .await
            .into_result()
            .unwrap();
        assert!(result.contains("test"));
        assert!(result.contains("a test skill"));

        // Empty `skill` string.
        let args = serde_json::json!({"skill": ""});
        let result = tool
            .run(args, &ToolContext::new(dir.path()))
            .await
            .into_result()
            .unwrap();
        assert!(result.contains("test"));
    }

    #[tokio::test]
    async fn a_session_state_with_roots_loads_a_plugins_skill_by_either_name() {
        let cwd = tempfile::tempdir().unwrap();
        let plugin = tempfile::tempdir().unwrap();
        let skill_dir = plugin.path().join("audit");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: audit\ndescription: Audit the diff\n---\n\nLook closely.\n",
        )
        .unwrap();
        // The tool was built with no plugins. The session's roots add one.
        let tool = UseSkillTool::new(project_roots());
        let mut state = ToolState::for_session();
        state.insert(SkillRoots {
            plugins: vec![crate::skills::PluginSkills {
                plugin: "git".to_string(),
                dir: plugin.path().to_path_buf(),
            }],
            ..SkillRoots::default()
        });
        let ctx = in_session(cwd.path(), &state);

        let listed = tool
            .run(serde_json::json!({}), &ctx)
            .await
            .into_result()
            .unwrap();
        assert!(listed.contains("git:audit"), "{listed}");

        let loaded = tool
            .run(serde_json::json!({"skill": "audit"}), &ctx)
            .await
            .into_result()
            .unwrap();
        assert!(loaded.contains("## Skill: git:audit"), "{loaded}");
        let again = tool
            .run(serde_json::json!({"skill": "git:audit"}), &ctx)
            .await
            .into_result()
            .unwrap();
        assert!(
            again.contains("already loaded"),
            "the two names are one skill: {again}"
        );
    }
}
