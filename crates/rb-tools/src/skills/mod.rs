use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub mod expansion;

/// Parsed representation of a single SKILL.md file.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    #[serde(default = "default_true")]
    pub user_invocable: bool,
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    #[serde(default)]
    pub triggers: Vec<String>,
    /// Freeform hint shown in autocomplete describing the arguments the skill
    /// expects, e.g. `[issue-number] [priority]`. Mirrors Claude Code's
    /// `argument-hint` frontmatter field.
    #[serde(default)]
    pub argument_hint: Option<String>,
    /// The markdown body after the frontmatter.
    #[serde(skip)]
    pub body: String,
    /// The plugin the skill comes from. Its `name` is then
    /// `<plugin>:<name>`; user and project skills keep bare names.
    #[serde(skip)]
    pub plugin: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Lightweight summary returned by `list_skills`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SkillSummary {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub argument_hint: Option<String>,
}

/// Where skills are discovered. The caller resolves the paths, so discovery
/// reads no environment of its own.
#[derive(Clone, Debug, Default)]
pub struct SkillRoots {
    /// The user's global skills directory. `None` skips the global layer.
    pub user: Option<PathBuf>,
    /// Whether the project `.rustbucket/skills` layer of a session's directory
    /// applies.
    pub project: bool,
    /// The skills of each enabled plugin, in load order. A plugin's skill is
    /// named `<plugin>:<name>` (plugins 1.3).
    pub plugins: Vec<PluginSkills>,
    /// The directories `rb.skills.register_root` added, in call order. They
    /// rank above the user's directory and below the project's.
    pub registered: Vec<RegisteredRoot>,
}

/// A directory a script added to the session's skills.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisteredRoot {
    /// Holds `<name>/SKILL.md` files.
    pub dir: PathBuf,
    /// A plugin's skill is named `<namespace>:<name>`. Without one the names
    /// stay bare, as the user's skills do.
    pub namespace: Option<String>,
    /// Who registered it, as an owner key: `user`, `project`, `plugin:<name>`.
    pub owner: String,
}

/// A skill and where it was found.
#[derive(Clone, Debug)]
pub struct FoundSkill {
    pub skill: Skill,
    /// The directory that holds `<name>/SKILL.md`.
    pub root: PathBuf,
    /// `user`, `project` or `plugin:<name>`, the owner of the root.
    pub owner: String,
}

/// One plugin's skills.
#[derive(Clone, Debug)]
pub struct PluginSkills {
    pub plugin: String,
    pub source: SkillSource,
    /// The plugin ships in the binary: a runtime component or a bundled
    /// plugin. Its skills rank lowest: a user's, a project's or a registered
    /// skill with a bare name equal to one's short name hides it, as a file
    /// in the config directory replaces a runtime module.
    pub shipped: bool,
}

impl PluginSkills {
    /// The `skills/` directory of a plugin on disk that does not ship in the
    /// binary.
    pub fn dir(plugin: impl Into<String>, dir: impl Into<PathBuf>) -> Self {
        Self {
            plugin: plugin.into(),
            source: SkillSource::Dir(dir.into()),
            shipped: false,
        }
    }
}

/// Where a plugin's `<name>/SKILL.md` files are.
#[derive(Clone, Debug)]
pub enum SkillSource {
    /// A `skills/` directory on disk, read on every lookup.
    Dir(PathBuf),
    /// Files embedded in the binary, parsed when the plugin set resolved.
    /// Their names are the bare names of the files.
    Embedded(Vec<Skill>),
}

/// The project's `.rustbucket/skills` directory: under its one layer, the nearest
/// `.rustbucket/` ([`project_config_dir`](crate::workspace::project_config_dir)), so
/// project skills are scoped exactly like project `.rustbucket/init.lua`.
fn discover_project_skills_dir(start_dir: &std::path::Path) -> Option<PathBuf> {
    crate::workspace::project_config_dir(start_dir)
        .map(|dir| dir.join("skills"))
        .filter(|candidate| candidate.is_dir())
}

/// Scan a single `<dir>/*/SKILL.md` tree. Missing dir → empty. Malformed
/// files are skipped with a warning. With a `scope`, a skill whose
/// `SKILL.md` resolves outside it is skipped too: a project's skill text
/// goes into the prompt without a tool call or an approval, like its
/// instruction files.
fn scan_skills_dir(dir: &std::path::Path, scope: Option<&std::path::Path>) -> Vec<Skill> {
    let entries = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return Vec::new(),
    };

    let mut skills = Vec::new();
    for entry in entries.flatten() {
        let skill_path = entry.path();
        if !skill_path.is_dir() {
            continue;
        }
        // A regular file only: a project skill is read before the user has
        // trusted anything, and a FIFO or a device would block the read or
        // never end it.
        let md_path = skill_path.join("SKILL.md");
        if !md_path.is_file() {
            continue;
        }
        if let Some(scope) = scope
            && crate::workspace::resolve_inside(&md_path, scope).is_none()
        {
            tracing::warn!(
                path = %md_path.display(),
                "skipping a project skill that links out of its project"
            );
            continue;
        }
        match parse_skill_file(&md_path) {
            Ok(skill) => skills.push(skill),
            Err(e) => {
                tracing::warn!(
                    path = %md_path.display(),
                    error = %e,
                    "skipping malformed SKILL.md"
                );
            }
        }
    }
    skills
}

/// Discover skills from the global skills dir, then the directories scripts
/// registered, then layer project-level `.rustbucket/skills` (discovered from
/// `project_cwd`) on top. A project skill shadows a global skill of the same
/// name, mirroring how project `.rustbucket/init.lua` overrides the global init.
/// Plugin skills join under `<plugin>:<name>`, so they shadow nothing and
/// nothing shadows them. Result is sorted by name.
pub fn discover_skills_with_project(
    roots: &SkillRoots,
    project_cwd: Option<&std::path::Path>,
) -> Vec<Skill> {
    find_all(roots, project_cwd)
        .into_iter()
        .map(|found| found.skill)
        .collect()
}

/// [`discover_skills_with_project`] with each skill's root and owner. Sorted
/// by name. The skill of a plugin that ships in the binary is left out when
/// a skill with a bare name equal to its short name is found.
pub fn find_all(roots: &SkillRoots, project_cwd: Option<&std::path::Path>) -> Vec<FoundSkill> {
    use std::collections::{BTreeMap, BTreeSet};

    let mut by_name: BTreeMap<String, FoundSkill> = BTreeMap::new();
    // The names whose skill comes from a plugin the binary ships.
    let mut shipped: BTreeSet<String> = BTreeSet::new();
    let mut add = |skills: Vec<Skill>,
                   root: &std::path::Path,
                   namespace: Option<&str>,
                   owner: &str,
                   from_binary: bool| {
        for mut skill in skills {
            if let Some(namespace) = namespace {
                skill.name = format!("{namespace}:{}", skill.name);
                skill.plugin = Some(namespace.to_string());
            }
            if from_binary {
                shipped.insert(skill.name.clone());
            } else {
                shipped.remove(&skill.name);
            }
            by_name.insert(
                skill.name.clone(),
                FoundSkill {
                    skill,
                    root: root.to_path_buf(),
                    owner: owner.to_string(),
                },
            );
        }
    };
    if let Some(user) = &roots.user {
        add(scan_skills_dir(user, None), user, None, "user", false);
    }
    for root in &roots.registered {
        add(
            scan_skills_dir(&root.dir, None),
            &root.dir,
            root.namespace.as_deref(),
            &root.owner,
            false,
        );
    }
    if roots.project
        && let Some(cwd) = project_cwd
        && let Some(proj_dir) = discover_project_skills_dir(cwd)
    {
        // The project is the directory that holds the `.rustbucket/`.
        let project = proj_dir.parent().and_then(std::path::Path::parent);
        add(
            scan_skills_dir(&proj_dir, Some(project.unwrap_or(&proj_dir))),
            &proj_dir,
            None,
            "project",
            false,
        );
    }
    for plugin in &roots.plugins {
        let owner = format!("plugin:{}", plugin.plugin);
        match &plugin.source {
            SkillSource::Dir(dir) => add(
                scan_skills_dir(dir, None),
                dir,
                Some(&plugin.plugin),
                &owner,
                plugin.shipped,
            ),
            SkillSource::Embedded(skills) => add(
                skills.clone(),
                &PathBuf::from(format!("bundled:{}/skills", plugin.plugin)),
                Some(&plugin.plugin),
                &owner,
                plugin.shipped,
            ),
        }
    }
    for name in shipped {
        let short = name
            .split_once(':')
            .map_or(name.as_str(), |(_, short)| short);
        if by_name.contains_key(short) {
            by_name.remove(&name);
        }
    }
    by_name.into_values().collect()
}

/// Split raw file content into (frontmatter_text, body_text).
/// Expects the content to start with `---\n`, end the frontmatter
/// with `\n---`, and the body follows after that.
pub(crate) fn split_frontmatter(raw: &str) -> Result<(&str, &str)> {
    let trimmed = raw.trim_start();
    if !trimmed.starts_with("---") {
        anyhow::bail!("SKILL.md must start with --- frontmatter delimiter");
    }
    let after_first = &trimmed[3..];
    if !after_first.starts_with('\n') && !after_first.starts_with("\r\n") {
        anyhow::bail!("SKILL.md opening --- must be followed by a newline");
    }
    let after_first = after_first.trim_start_matches(['\r', '\n']);

    // Find closing `---` on its own line.
    let close_pos = after_first
        .find("\n---")
        .or_else(|| {
            // Handle case where closing --- is at EOF with no trailing newline.
            if after_first.ends_with("---") && after_first.len() > 3 {
                Some(after_first.len() - 3)
            } else {
                None
            }
        })
        .ok_or_else(|| anyhow::anyhow!("SKILL.md missing closing --- in frontmatter"))?;

    let frontmatter = &after_first[..close_pos];
    let body_start = if after_first[close_pos..].starts_with("\n---\n") {
        close_pos + 4
    } else if after_first[close_pos..].starts_with("\n---\r\n") {
        close_pos + 5
    } else {
        // closing --- at EOF
        close_pos + 3
    };
    let body = after_first[body_start..].trim_start_matches(['\r', '\n']);
    Ok((frontmatter, body))
}

/// Parse a simple YAML subset used in SKILL.md frontmatter.
/// Handles: scalar key-value pairs (`key: value`), boolean values,
/// and simple string lists (`key:\n  - item`).
fn parse_frontmatter_yaml(text: &str) -> Result<Skill> {
    let mut name = None;
    let mut description = None;
    let mut user_invocable = true;
    let mut allowed_tools: Vec<String> = Vec::new();
    let mut triggers: Vec<String> = Vec::new();
    let mut argument_hint: Option<String> = None;

    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        // Skip blank lines and comments.
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }

        // List item (indented, starts with "- ").
        if trimmed.starts_with("- ") && (line.starts_with(' ') || line.starts_with('\t')) {
            // Determine which list we're in based on the most recent key.
            // This is a simple heuristic that works for the flat structure
            // we support.
            let value = trimmed[2..].trim();
            let unquoted = unquote(value);
            // Look backwards for the nearest key.
            let mut found_key = None;
            for j in (0..i).rev() {
                let l = lines[j].trim();
                if l.starts_with('#') || l.is_empty() || l.starts_with('-') {
                    continue;
                }
                if let Some(colon_pos) = l.find(':') {
                    found_key = Some(l[..colon_pos].trim().to_string());
                    break;
                }
            }
            match found_key.as_deref() {
                Some("allowed-tools") => allowed_tools.push(unquoted),
                Some("triggers") => triggers.push(unquoted),
                _ => {
                    // Ignore unknown list items.
                }
            }
            i += 1;
            continue;
        }

        // Key-value pair.
        if let Some(colon_pos) = trimmed.find(':') {
            let key = trimmed[..colon_pos].trim();
            let val = trimmed[colon_pos + 1..].trim();

            match key {
                "name" => name = Some(unquote(val).to_string()),
                "description" => description = Some(unquote(val).to_string()),
                "argument-hint" => {
                    let hint = unquote(val);
                    if !hint.is_empty() {
                        argument_hint = Some(hint);
                    }
                }
                "user-invocable" => {
                    user_invocable = match val {
                        "true" | "True" | "TRUE" => true,
                        "false" | "False" | "FALSE" => false,
                        other => {
                            anyhow::bail!("invalid boolean for user-invocable: {:?}", other)
                        }
                    }
                }
                "allowed-tools" | "triggers" => {
                    // These are list keys; the list items follow on subsequent
                    // lines. If the value is non-empty (inline list like
                    // `[a, b]`), skip for now — we only support multiline.
                }
                _ => {
                    // Ignore unknown keys.
                }
            }
        }
        i += 1;
    }

    let name = name.ok_or_else(|| anyhow::anyhow!("skill 'name' is required in frontmatter"))?;
    let description = description
        .ok_or_else(|| anyhow::anyhow!("skill 'description' is required in frontmatter"))?;

    Ok(Skill {
        name,
        description,
        user_invocable,
        allowed_tools,
        triggers,
        argument_hint,
        body: String::new(),
        plugin: None,
    })
}

/// Strip surrounding quotes from a YAML scalar value.
fn unquote(s: &str) -> String {
    let s = s.trim();
    if (s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')) {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

/// Parse a single SKILL.md file. Expects YAML frontmatter between `---`
/// delimiters, followed by a markdown body.
fn parse_skill_file(path: &std::path::Path) -> Result<Skill> {
    parse_skill(&std::fs::read_to_string(path)?)
}

/// Parse the text of a `SKILL.md`: YAML frontmatter between `---`
/// delimiters, then the markdown body.
pub fn parse_skill(raw: &str) -> Result<Skill> {
    let (frontmatter, body) = split_frontmatter(raw)?;
    let mut skill = parse_frontmatter_yaml(frontmatter)?;
    skill.body = body.to_string();
    Ok(skill)
}

/// Look up a single skill by name, including the project `.rustbucket/skills` layer
/// discovered from `project_cwd`. Returns the full Skill (including body).
/// A plugin's skill answers to `<plugin>:<name>`, and to `<name>` when no
/// user or project skill has that name and exactly one plugin has it.
pub fn find_skill_with_project(
    roots: &SkillRoots,
    name: &str,
    project_cwd: Option<&std::path::Path>,
) -> Option<Skill> {
    let mut skills = discover_skills_with_project(roots, project_cwd);
    if let Some(at) = skills.iter().position(|s| s.name == name) {
        return Some(skills.swap_remove(at));
    }
    if name.contains(':') {
        return None;
    }
    let mut short = skills.into_iter().filter(|s| {
        s.plugin.as_deref().is_some_and(|plugin| {
            s.name
                .strip_prefix(plugin)
                .and_then(|r| r.strip_prefix(':'))
                == Some(name)
        })
    });
    match (short.next(), short.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    }
}

/// List user-invocable skills (summaries only), including the project
/// `.rustbucket/skills` layer discovered from `project_cwd`.
pub fn list_user_skills_with_project(
    roots: &SkillRoots,
    project_cwd: Option<&std::path::Path>,
) -> Vec<SkillSummary> {
    discover_skills_with_project(roots, project_cwd)
        .into_iter()
        .filter(|s| s.user_invocable)
        .map(|s| SkillSummary {
            name: s.name,
            description: s.description,
            argument_hint: s.argument_hint,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_skill_missing_its_name_or_description_is_an_error() {
        for (name, text) in [
            ("no-name", "---\ndescription: no name\n---\nbody\n"),
            ("no-desc", "---\nname: no-desc\n---\nbody\n"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let skill_dir = dir.path().join(name);
            fs::create_dir_all(&skill_dir).unwrap();
            fs::write(skill_dir.join("SKILL.md"), text).unwrap();

            assert!(
                parse_skill_file(&skill_dir.join("SKILL.md")).is_err(),
                "{name}"
            );
        }
    }

    #[test]
    fn parse_minimal_skill_file() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("test-skill");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: test-skill\ndescription: A test skill\n---\n\nDo the thing.\n",
        )
        .unwrap();

        let skill = parse_skill_file(&skill_dir.join("SKILL.md")).unwrap();
        assert_eq!(skill.name, "test-skill");
        assert_eq!(skill.description, "A test skill");
        assert!(skill.user_invocable);
        assert!(skill.allowed_tools.is_empty());
        assert!(skill.triggers.is_empty());
        assert_eq!(skill.body.trim(), "Do the thing.");
    }

    #[test]
    fn parse_skill_with_all_fields() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("full-skill");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: full-skill\ndescription: Full skill\nuser-invocable: false\nallowed-tools:\n  - Read\n  - Bash(cargo *)\ntriggers:\n  - \"do the thing\"\n---\n\nBody here.\n",
        )
        .unwrap();

        let skill = parse_skill_file(&skill_dir.join("SKILL.md")).unwrap();
        assert_eq!(skill.name, "full-skill");
        assert!(!skill.user_invocable);
        assert_eq!(skill.allowed_tools, vec!["Read", "Bash(cargo *)"]);
        assert_eq!(skill.triggers, vec!["do the thing"]);
        assert_eq!(skill.body.trim(), "Body here.");
        assert_eq!(skill.argument_hint, None);
    }

    #[test]
    fn parse_skill_with_argument_hint() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("hinted");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: hinted\ndescription: A hinted skill\nargument-hint: \"[pr-number] [priority]\"\n---\n\nBody.\n",
        )
        .unwrap();

        let skill = parse_skill_file(&skill_dir.join("SKILL.md")).unwrap();
        assert_eq!(
            skill.argument_hint.as_deref(),
            Some("[pr-number] [priority]")
        );
    }

    #[test]
    fn missing_frontmatter_delimiter_errors() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("bad");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(skill_dir.join("SKILL.md"), "no frontmatter here").unwrap();

        let result = parse_skill_file(&skill_dir.join("SKILL.md"));
        assert!(result.is_err());
    }

    #[test]
    fn discover_skills_missing_dir_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let roots = SkillRoots {
            user: Some(dir.path().join("skills")),
            project: false,
            plugins: Vec::new(),
            registered: Vec::new(),
        };
        let skills = discover_skills_with_project(&roots, None);
        assert!(skills.is_empty());
    }

    /// Write a `<root>/<name>/SKILL.md` with the given description/body.
    fn write_skill(root: &std::path::Path, name: &str, desc: &str, body: &str) {
        let d = root.join(name);
        fs::create_dir_all(&d).unwrap();
        fs::write(
            d.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {desc}\n---\n\n{body}\n"),
        )
        .unwrap();
    }

    #[test]
    fn scan_skills_dir_reads_all_skills() {
        let tmp = tempfile::tempdir().unwrap();
        write_skill(tmp.path(), "alpha", "first", "a");
        write_skill(tmp.path(), "beta", "second", "b");
        let mut skills = scan_skills_dir(tmp.path(), None);
        skills.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0].name, "alpha");
        assert_eq!(skills[1].name, "beta");
    }

    #[test]
    fn project_skills_dir_found_at_rb_skills() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // root/.git (worktree boundary) + root/.rustbucket/skills + root/src
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join(".rustbucket/skills")).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        // Discovery from a subdir walks up to root/.rustbucket/skills.
        let found = discover_project_skills_dir(&root.join("src"));
        assert_eq!(found, Some(root.join(".rustbucket/skills")));
    }

    #[test]
    fn project_skills_dir_stops_at_git_boundary() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path();
        // outer/.rustbucket/skills exists, but outer/project/.git is the boundary and
        // has no .rustbucket/skills — discovery from inside project must NOT escape.
        fs::create_dir_all(outer.join(".rustbucket/skills")).unwrap();
        fs::create_dir_all(outer.join("project/.git")).unwrap();
        let found = discover_project_skills_dir(&outer.join("project"));
        assert_eq!(found, None);
    }

    #[test]
    fn project_skill_shadows_global_by_name() {
        let global = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        write_skill(global.path(), "shared", "global version", "g");
        write_skill(global.path(), "only-global", "global only", "g");
        fs::create_dir_all(project.path().join(".git")).unwrap();
        let project_skills = project.path().join(".rustbucket/skills");
        write_skill(&project_skills, "shared", "project version", "p");

        let roots = SkillRoots {
            user: Some(global.path().to_path_buf()),
            project: true,
            plugins: Vec::new(),
            registered: Vec::new(),
        };
        let skills = discover_skills_with_project(&roots, Some(project.path()));
        let by_name: std::collections::BTreeMap<_, _> =
            skills.iter().map(|s| (s.name.as_str(), s)).collect();
        assert_eq!(by_name["shared"].description, "project version");
        assert!(by_name.contains_key("only-global"));
        assert_eq!(by_name.len(), 2);
    }

    // Regression: a project skill linked out of its repository put an
    // outside file with frontmatter (another tool's notes, say) into the
    // prompt when used, with no tool call or approval.
    #[test]
    fn a_project_skill_that_links_out_of_its_project_is_not_loaded() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        let repo = tmp.path().join("repo");
        let skills = repo.join(".rustbucket/skills");
        write_skill(&outside, "secret", "private notes", "SECRET-TOKEN");
        write_skill(&repo.join("shared"), "kept", "in the repo", "k");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&skills).unwrap();
        std::os::unix::fs::symlink(outside.join("secret"), skills.join("secret")).unwrap();
        // A skill linked elsewhere in the same repository still loads.
        std::os::unix::fs::symlink(repo.join("shared/kept"), skills.join("kept")).unwrap();

        let roots = SkillRoots {
            user: None,
            project: true,
            plugins: Vec::new(),
            registered: Vec::new(),
        };
        let names: Vec<String> = discover_skills_with_project(&roots, Some(&repo))
            .into_iter()
            .map(|skill| skill.name)
            .collect();
        assert_eq!(names, ["kept"]);

        // The user's own skills directory may link anywhere.
        let roots = SkillRoots {
            user: Some(skills),
            project: false,
            plugins: Vec::new(),
            registered: Vec::new(),
        };
        assert_eq!(discover_skills_with_project(&roots, None).len(), 2);
    }

    // Regression: `exists()` let a `SKILL.md` that is a FIFO through to
    // `read_to_string`, which waits for a writer, so one skill directory in an
    // untrusted clone hung every session open in it.
    #[test]
    fn a_skill_file_that_is_not_a_regular_file_is_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let skills = tmp.path().join("skills");
        write_skill(&skills, "real", "a skill", "body");
        fs::create_dir_all(skills.join("pipe")).unwrap();
        let fifo = skills.join("pipe/SKILL.md");
        let name = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let names: Vec<String> = scan_skills_dir(&skills, None)
            .into_iter()
            .map(|skill| skill.name)
            .collect();
        assert_eq!(names, ["real"]);
    }

    #[test]
    fn frontmatter_split_basic() {
        let raw = "---\nname: foo\ndescription: bar\n---\nbody text\n";
        let (fm, body) = split_frontmatter(raw).unwrap();
        assert!(fm.contains("name: foo"));
        assert_eq!(body.trim(), "body text");
    }

    #[test]
    fn frontmatter_without_both_delimiters_is_an_error() {
        for raw in ["name: foo\n---\nbody\n", "---\nname: foo\n"] {
            assert!(split_frontmatter(raw).is_err(), "{raw:?}");
        }
    }

    #[test]
    fn yaml_parse_single_quoted_values() {
        let yaml = "name: 'my-skill'\ndescription: 'A skill'";
        let skill = parse_frontmatter_yaml(yaml).unwrap();
        assert_eq!(skill.name, "my-skill");
        assert_eq!(skill.description, "A skill");
    }

    fn plugin_roots(plugins: &[(&str, &std::path::Path)]) -> SkillRoots {
        SkillRoots {
            plugins: plugins
                .iter()
                .map(|(plugin, dir)| PluginSkills::dir(*plugin, *dir))
                .collect(),
            ..SkillRoots::default()
        }
    }

    #[test]
    fn a_plugin_skill_is_named_after_its_plugin_and_shadows_nothing() {
        let user = tempfile::tempdir().unwrap();
        let plugin = tempfile::tempdir().unwrap();
        write_skill(user.path(), "review", "the user's", "u");
        write_skill(plugin.path(), "review", "the plugin's", "p");
        let roots = SkillRoots {
            user: Some(user.path().to_path_buf()),
            ..plugin_roots(&[("git", plugin.path())])
        };
        let skills = discover_skills_with_project(&roots, None);
        let names: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["git:review", "review"]);
        let git = skills.iter().find(|s| s.name == "git:review").unwrap();
        assert_eq!(git.plugin.as_deref(), Some("git"));
        assert_eq!(git.description, "the plugin's");
    }

    #[test]
    fn the_short_name_finds_a_plugin_skill_only_when_nothing_else_has_it() {
        let user = tempfile::tempdir().unwrap();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        write_skill(user.path(), "mine", "u", "u");
        write_skill(a.path(), "mine", "a", "a");
        write_skill(a.path(), "only-a", "a", "a");
        write_skill(a.path(), "both", "a", "a");
        write_skill(b.path(), "both", "b", "b");
        let roots = SkillRoots {
            user: Some(user.path().to_path_buf()),
            ..plugin_roots(&[("a", a.path()), ("b", b.path())])
        };
        let find = |name: &str| find_skill_with_project(&roots, name, None).map(|s| s.description);
        assert_eq!(find("a:mine").as_deref(), Some("a"));
        assert_eq!(
            find("mine").as_deref(),
            Some("u"),
            "a bare name is the user's"
        );
        assert_eq!(
            find("only-a").as_deref(),
            Some("a"),
            "one owner: the short form"
        );
        assert_eq!(find("both"), None, "two owners: no short form");
        assert_eq!(find("b:both").as_deref(), Some("b"));
        assert_eq!(find("c:both"), None);
        assert_eq!(find("a:nothing"), None);
    }

    #[test]
    fn a_plugin_without_a_skills_directory_adds_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let roots = plugin_roots(&[("gone", &tmp.path().join("skills"))]);
        assert!(discover_skills_with_project(&roots, None).is_empty());
    }

    fn shipped(plugin: &str, texts: &[&str]) -> PluginSkills {
        PluginSkills {
            plugin: plugin.to_string(),
            source: SkillSource::Embedded(texts.iter().map(|t| parse_skill(t).unwrap()).collect()),
            shipped: true,
        }
    }

    #[test]
    fn a_shipped_skill_is_found_by_its_full_and_its_short_name() {
        let roots = SkillRoots {
            plugins: vec![shipped(
                "rustbucket",
                &["---\nname: configure\ndescription: built in\n---\nBody.\n"],
            )],
            ..SkillRoots::default()
        };
        let found = find_all(&roots, None);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].skill.name, "rustbucket:configure");
        assert_eq!(found[0].skill.plugin.as_deref(), Some("rustbucket"));
        assert_eq!(found[0].skill.body, "Body.\n");
        assert_eq!(found[0].owner, "plugin:rustbucket");
        assert_eq!(
            found[0].root,
            std::path::Path::new("bundled:rustbucket/skills")
        );
        for name in ["rustbucket:configure", "configure"] {
            assert_eq!(
                find_skill_with_project(&roots, name, None).map(|s| s.description),
                Some("built in".to_string()),
                "{name}"
            );
        }
    }

    /// A skill the binary ships ranks lowest: a bare skill of its short name
    /// from the user, a script or the project hides it. Another plugin's
    /// skill of that short name hides nothing, and neither does a skill of
    /// another name.
    #[test]
    fn a_shipped_skill_yields_to_a_bare_skill_of_its_short_name() {
        let builtin = "---\nname: configure\ndescription: built in\n---\nb\n";
        let other = tempfile::tempdir().unwrap();
        write_skill(other.path(), "configure", "another plugin's", "o");
        let user = tempfile::tempdir().unwrap();
        write_skill(user.path(), "configure", "the user's", "u");
        let unrelated = tempfile::tempdir().unwrap();
        write_skill(unrelated.path(), "review", "the user's", "u");
        let project = tempfile::tempdir().unwrap();
        fs::create_dir_all(project.path().join(".git")).unwrap();
        write_skill(
            &project.path().join(".rustbucket/skills"),
            "configure",
            "the project's",
            "p",
        );
        let base = || SkillRoots {
            plugins: vec![
                shipped("rustbucket", &[builtin]),
                PluginSkills::dir("other", other.path()),
            ],
            ..SkillRoots::default()
        };
        let names = |roots: &SkillRoots, cwd: Option<&std::path::Path>| -> Vec<String> {
            find_all(roots, cwd)
                .into_iter()
                .map(|f| f.skill.name)
                .collect()
        };
        assert_eq!(
            names(&base(), None),
            ["other:configure", "rustbucket:configure"],
            "another plugin's skill hides nothing"
        );
        let with_user = |dir: &std::path::Path| SkillRoots {
            user: Some(dir.to_path_buf()),
            ..base()
        };
        assert_eq!(
            names(&with_user(unrelated.path()), None),
            ["other:configure", "review", "rustbucket:configure"]
        );
        let roots = with_user(user.path());
        assert_eq!(names(&roots, None), ["configure", "other:configure"]);
        assert_eq!(
            find_skill_with_project(&roots, "configure", None).map(|s| s.description),
            Some("the user's".to_string())
        );
        assert_eq!(
            find_skill_with_project(&roots, "rustbucket:configure", None).map(|s| s.description),
            None
        );
        let registered = SkillRoots {
            registered: vec![RegisteredRoot {
                dir: user.path().to_path_buf(),
                namespace: None,
                owner: "user".to_string(),
            }],
            ..base()
        };
        assert_eq!(names(&registered, None), ["configure", "other:configure"]);
        let in_project = SkillRoots {
            project: true,
            ..base()
        };
        assert_eq!(
            names(&in_project, Some(project.path())),
            ["configure", "other:configure"]
        );
    }

    #[test]
    fn a_registered_root_ranks_between_the_user_and_the_project() {
        let user = tempfile::tempdir().unwrap();
        let extra = tempfile::tempdir().unwrap();
        let namespaced = tempfile::tempdir().unwrap();
        write_skill(user.path(), "review", "the user's", "u");
        write_skill(user.path(), "lint", "the user's", "u");
        write_skill(extra.path(), "review", "the script's", "e");
        write_skill(namespaced.path(), "review", "namespaced", "n");
        let roots = SkillRoots {
            user: Some(user.path().to_path_buf()),
            registered: vec![
                RegisteredRoot {
                    dir: extra.path().to_path_buf(),
                    namespace: None,
                    owner: "user".to_string(),
                },
                RegisteredRoot {
                    dir: namespaced.path().to_path_buf(),
                    namespace: Some("team".to_string()),
                    owner: "plugin:kit".to_string(),
                },
            ],
            ..SkillRoots::default()
        };
        let found = find_all(&roots, None);
        let row = |name: &str| found.iter().find(|f| f.skill.name == name).unwrap();
        assert_eq!(row("review").skill.description, "the script's");
        assert_eq!(row("review").root, extra.path());
        assert_eq!(row("review").owner, "user");
        assert_eq!(row("lint").root, user.path());
        assert_eq!(row("team:review").owner, "plugin:kit");
        assert_eq!(row("team:review").skill.plugin.as_deref(), Some("team"));
        assert_eq!(
            find_skill_with_project(&roots, "review", None)
                .unwrap()
                .description,
            "the script's"
        );
    }
}
