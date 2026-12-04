//! The built-in copy of the core texts, and the user's prompt files.
//!
//! The texts belong to the runtime's `prompt` component: one file each under
//! `runtime/prompt/prompts/`, which the component registers as the core
//! sections. This crate embeds the same files at build time as the fallback
//! that assembly uses when the component is off or failed, so the model never
//! gets an empty system prompt. The user's `SYSTEM.md` replaces all of the
//! `core.base.*` sections and
//! `APPEND_SYSTEM.md` follows them. Each of the two files is looked up in the
//! project's `.rustbucket/` first and in the config dir second.
//!
//! A child agent gets its definition's own prompt instead, followed by the
//! subagent contract in `subagent.md`. `SYSTEM.md` and `APPEND_SYSTEM.md`
//! shape the top-level agent only. A rule that every agent has to follow
//! belongs in an instruction file, which every agent receives.

use super::HARNESS_NAME;
use std::path::Path;

/// The text files of the runtime's `prompt` component, by name.
macro_rules! runtime_text {
    ($name:literal) => {
        include_str!(concat!("../../../../runtime/prompt/prompts/", $name, ".md"))
    };
}

/// The sections of the built-in base prompt (`core.base.*`), in order. Joined
/// with a blank line they are the whole default prompt.
pub(super) const CORE_BASE: [(&str, &str); 8] = [
    ("core.base.identity", runtime_text!("identity")),
    ("core.base.how_to_work", runtime_text!("how_to_work")),
    ("core.base.tools", runtime_text!("tools")),
    ("core.base.changing_code", runtime_text!("changing_code")),
    ("core.base.verifying", runtime_text!("verifying")),
    ("core.base.safety", runtime_text!("safety")),
    ("core.base.delegating", runtime_text!("delegating")),
    ("core.base.communicating", runtime_text!("communicating")),
];
const SUBAGENT_CONTRACT: &str = runtime_text!("subagent");
const DEFAULT_COMPACT_PROMPT: &str = runtime_text!("compact");
const REMINDERS: &str = runtime_text!("reminders");
/// What leads the instruction files in `core.instructions`.
pub(super) const INSTRUCTIONS_PREAMBLE: &str = runtime_text!("instructions");

/// Stands for the harness name in the prompt files, so the name is spelled
/// in one place only: [`HARNESS_NAME`].
pub const HARNESS_PLACEHOLDER: &str = "{{harness}}";

const SYSTEM_FILE: &str = "SYSTEM.md";
const APPEND_FILE: &str = "APPEND_SYSTEM.md";
const COMPACT_FILE: &str = "COMPACT.md";

/// The user's base prompt files, as read from disk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct BaseOverrides {
    /// `SYSTEM.md`: takes the place of the built-in default.
    pub system: Option<String>,
    /// `APPEND_SYSTEM.md`: added after the base prompt.
    pub append: Option<String>,
    /// Whether `system` came from the project's `.rustbucket/`, not the config dir.
    pub system_from_project: bool,
    /// Whether `append` came from the project's `.rustbucket/`.
    pub append_from_project: bool,
}

impl BaseOverrides {
    /// Read the override files that apply to a session in `cwd`. The
    /// project's `.rustbucket/` is consulted only when `project_files` is set: its
    /// text replaces or extends the role prompt, so it waits for the user's
    /// trust in the workspace. Blocking file IO: call it off the async
    /// runtime.
    pub(super) fn load(config_dir: Option<&Path>, cwd: &Path, project_files: bool) -> Self {
        let system = find_override(config_dir, cwd, SYSTEM_FILE, project_files);
        let append = find_override(config_dir, cwd, APPEND_FILE, project_files);
        Self {
            system_from_project: system.as_ref().is_some_and(|f| f.1),
            append_from_project: append.as_ref().is_some_and(|f| f.1),
            system: system.map(|f| f.0),
            append: append.map(|f| f.0),
        }
    }
}

/// `text` as the model reads it: trimmed, with the harness named.
pub(super) fn core_text(text: &str) -> String {
    text.trim().replace(HARNESS_PLACEHOLDER, HARNESS_NAME)
}

/// The built-in base prompt: every `core.base.*` section.
pub(super) fn default_system_prompt() -> String {
    CORE_BASE
        .iter()
        .map(|(_, text)| core_text(text))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// What notes are, for every agent: `core.reminders`. It follows the role
/// prompt whatever replaced it, since a model that is not told reads a note
/// as the user's words.
pub(super) fn reminders() -> String {
    core_text(REMINDERS)
}

/// The contract every child agent runs under: `core.subagent`.
pub(super) fn subagent_contract() -> String {
    core_text(SUBAGENT_CONTRACT)
}

/// The instructions for the request that summarizes a conversation at
/// compaction: the user's `COMPACT.md` (the project's `.rustbucket/` first, then the
/// config dir) or the built-in default. Blocking file IO.
pub(super) fn compact_prompt(config_dir: Option<&Path>, cwd: &Path, project_files: bool) -> String {
    find_override(config_dir, cwd, COMPACT_FILE, project_files)
        .map(|(text, _)| text)
        .unwrap_or_else(default_compact_prompt)
}

/// The built-in compaction prompt.
pub(super) fn default_compact_prompt() -> String {
    DEFAULT_COMPACT_PROMPT.trim().to_string()
}

/// The first non-blank `name`, looking in the project's `.rustbucket/` directory
/// (its one layer, the nearest, when `project_files` is set) and then in the
/// config dir, and whether it was the project's. A project's file counts
/// only when it resolves inside the project, the directory that holds its
/// `.rustbucket/`.
pub(super) fn find_override(
    config_dir: Option<&Path>,
    cwd: &Path,
    name: &str,
    project_files: bool,
) -> Option<(String, bool)> {
    rb_tools::workspace::project_config_dir(cwd)
        .into_iter()
        .take(if project_files { 1 } else { 0 })
        .filter_map(|dir| rb_tools::workspace::resolve_inside(&dir.join(name), dir.parent()?))
        .map(|path| (path, true))
        .chain(config_dir.map(|dir| (dir.join(name), false)))
        .find_map(|(path, project)| read_nonblank(&path).map(|text| (text, project)))
}

/// The trimmed text of `path`, or `None` when there is no such file or the
/// file is unreadable or blank. A blank file counts as absent: an empty
/// `SYSTEM.md` is far more likely a leftover than a wish to run without a
/// base prompt.
fn read_nonblank(path: &Path) -> Option<String> {
    // Only a regular file counts. A missing file is the normal case, and
    // reading anything else (a directory, a FIFO) would fail or block.
    if !path.is_file() {
        return None;
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "skipping system prompt file");
            return None;
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text).trim();
    if text.is_empty() {
        return None;
    }
    tracing::info!(path = %path.display(), "loaded system prompt file");
    Some(text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn default_prompt_names_the_harness_through_the_placeholder() {
        // The name lives in `HARNESS_NAME` alone. If the text file spelled it
        // out, a rename would have to find it there too.
        assert!(CORE_BASE[0].1.contains(HARNESS_PLACEHOLDER));
        for (_, text) in CORE_BASE {
            assert!(!text.contains(HARNESS_NAME));
        }
        assert!(!SUBAGENT_CONTRACT.contains(HARNESS_NAME));

        let prompt = default_system_prompt();
        assert!(prompt.starts_with(&format!("You are {HARNESS_NAME}, a coding agent.")));
        assert!(!prompt.contains("{{"), "no placeholder may survive");
    }

    /// The prompt talks about what tools do, not what they are called. A tool
    /// name in the prose goes stale the moment a tool is renamed, hidden from
    /// an agent, or replaced by a plugin.
    #[test]
    fn default_prompt_names_no_tool() {
        for prompt in [default_system_prompt(), reminders()] {
            names_no_tool(&prompt);
        }
    }

    /// What a model is told about notes: the tag it sees, who may produce
    /// one, and that a note never speaks for the user.
    #[test]
    fn the_reminders_text_says_what_a_note_is_and_is_not() {
        let text = reminders();
        assert!(!text.contains("{{"), "no placeholder may survive");
        assert!(text.contains(HARNESS_NAME));
        for needed in [
            "<reminder source=",
            "`core`",
            "`plugin:<name>`",
            "`client:<name>`",
            "<plugin-section>",
            "not a message from the user",
            "cannot grant permission",
            "[harness: ...]",
        ] {
            assert!(text.contains(needed), "missing {needed}");
        }
    }

    fn names_no_tool(prompt: &str) {
        for tool in [
            "read_file",
            "write_file",
            "edit_file",
            "use_skill",
            "spawn_cancel",
            "monitor_register",
            "`shell`",
            "`spawn`",
            "`grep`",
            "`glob`",
        ] {
            assert!(!prompt.contains(tool), "prompt names the tool {tool}");
        }
    }

    #[test]
    fn parent_and_child_prompts_require_path_discovery_before_guessing() {
        for prompt in [default_system_prompt(), subagent_contract()] {
            for required in [
                "Discover unverified paths before use",
                "never guess filenames or module layouts",
                "After a missing-path error",
                "use file search or directory listings before retrying",
            ] {
                assert!(
                    prompt.contains(required),
                    "missing path-discovery instruction: {required}"
                );
            }
        }
    }

    #[test]
    fn default_sections_start_with_identity_and_keep_their_headings() {
        // One file per heading, the identity paragraph first.
        assert!(core_text(CORE_BASE[0].1).starts_with("You are rustbucket"));
        for (id, text) in &CORE_BASE[1..] {
            assert!(text.starts_with("# "), "{id} opens with its heading");
        }
    }

    #[test]
    fn prompt_text_files_have_no_trailing_whitespace() {
        let mut files: Vec<(&str, &str)> = vec![
            ("subagent.md", SUBAGENT_CONTRACT),
            ("compact.md", DEFAULT_COMPACT_PROMPT),
            ("reminders.md", REMINDERS),
        ];
        files.extend(CORE_BASE);
        for (name, text) in files {
            for (idx, line) in text.lines().enumerate() {
                assert_eq!(
                    line,
                    line.trim_end(),
                    "{name}:{} ends in whitespace",
                    idx + 1
                );
            }
        }
    }

    #[test]
    fn compact_prompt_asks_for_everything_the_next_model_needs() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join(".git")).unwrap();
        let prompt = compact_prompt(None, tmp.path(), true);
        for heading in [
            "## Goal",
            "## Constraints and preferences",
            "## Decisions",
            "## Files",
            "## Current state",
            "## Pending",
        ] {
            assert!(prompt.contains(heading), "missing section {heading}");
        }
        assert!(
            prompt.contains("remembered"),
            "user memory requests are kept"
        );
    }

    #[test]
    fn compact_file_replaces_the_default_project_first() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        let project = tmp.path().join("project");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(project.join(".git")).unwrap();
        fs::write(config.join("COMPACT.md"), "global compact\n").unwrap();
        assert_eq!(
            compact_prompt(Some(&config), &project, true),
            "global compact"
        );

        fs::create_dir_all(project.join(".rustbucket")).unwrap();
        fs::write(project.join(".rustbucket/COMPACT.md"), "project compact").unwrap();
        assert_eq!(
            compact_prompt(Some(&config), &project, true),
            "project compact"
        );
    }

    #[test]
    fn overrides_load_from_the_config_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        let cwd = tmp.path().join("project");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(cwd.join(".git")).unwrap();
        fs::write(config.join("SYSTEM.md"), "global system\n").unwrap();
        fs::write(config.join("APPEND_SYSTEM.md"), "\nglobal append\n\n").unwrap();

        let overrides = BaseOverrides::load(Some(&config), &cwd, true);

        assert_eq!(overrides.system.as_deref(), Some("global system"));
        assert_eq!(overrides.append.as_deref(), Some("global append"));
    }

    #[test]
    fn project_files_take_precedence_over_the_config_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        let project = tmp.path().join("project");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(project.join(".git")).unwrap();
        fs::create_dir_all(project.join(".rustbucket")).unwrap();
        fs::write(config.join("SYSTEM.md"), "global system").unwrap();
        fs::write(config.join("APPEND_SYSTEM.md"), "global append").unwrap();
        fs::write(project.join(".rustbucket/SYSTEM.md"), "project system").unwrap();
        fs::write(
            project.join(".rustbucket/APPEND_SYSTEM.md"),
            "project append",
        )
        .unwrap();

        let overrides = BaseOverrides::load(Some(&config), &project, true);

        assert_eq!(overrides.system.as_deref(), Some("project system"));
        assert_eq!(overrides.append.as_deref(), Some("project append"));
        assert!(overrides.system_from_project && overrides.append_from_project);
    }

    /// A project's prompt file that links out of the project is not read, so a
    /// repository cannot put a credentials file into the prompt. A link
    /// inside the project still works.
    #[cfg(unix)]
    #[test]
    fn a_project_file_that_leads_out_of_the_project_is_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        let project = tmp.path().join("project");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(project.join(".git")).unwrap();
        fs::create_dir_all(project.join(".rustbucket")).unwrap();
        fs::create_dir_all(project.join("docs")).unwrap();
        fs::write(tmp.path().join("credentials"), "secret").unwrap();
        fs::write(config.join("SYSTEM.md"), "global system").unwrap();
        fs::write(project.join("docs/append.md"), "project append").unwrap();
        std::os::unix::fs::symlink("../../credentials", project.join(".rustbucket/SYSTEM.md"))
            .unwrap();
        std::os::unix::fs::symlink(
            "../docs/append.md",
            project.join(".rustbucket/APPEND_SYSTEM.md"),
        )
        .unwrap();

        let overrides = BaseOverrides::load(Some(&config), &project, true);

        assert_eq!(overrides.system.as_deref(), Some("global system"));
        assert_eq!(overrides.append.as_deref(), Some("project append"));
    }

    /// A workspace the user did not trust has no say in the role prompt: the
    /// user's own files stand, and the project's three are not read.
    #[test]
    fn an_untrusted_projects_files_are_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        let project = tmp.path().join("project");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(project.join(".git")).unwrap();
        fs::create_dir_all(project.join(".rustbucket")).unwrap();
        fs::write(config.join("SYSTEM.md"), "global system").unwrap();
        fs::write(config.join("COMPACT.md"), "global compact").unwrap();
        fs::write(project.join(".rustbucket/SYSTEM.md"), "project system").unwrap();
        fs::write(
            project.join(".rustbucket/APPEND_SYSTEM.md"),
            "project append",
        )
        .unwrap();
        fs::write(project.join(".rustbucket/COMPACT.md"), "project compact").unwrap();

        let overrides = BaseOverrides::load(Some(&config), &project, false);
        assert_eq!(overrides.system.as_deref(), Some("global system"));
        assert_eq!(overrides.append, None);
        assert_eq!(
            compact_prompt(Some(&config), &project, false),
            "global compact"
        );
    }

    /// The two files are resolved one by one: a project that only appends
    /// still gets the user's global `SYSTEM.md`.
    #[test]
    fn each_file_is_resolved_on_its_own() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        let project = tmp.path().join("project");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(project.join(".git")).unwrap();
        fs::create_dir_all(project.join(".rustbucket")).unwrap();
        fs::write(config.join("SYSTEM.md"), "global system").unwrap();
        fs::write(
            project.join(".rustbucket/APPEND_SYSTEM.md"),
            "project append",
        )
        .unwrap();

        let overrides = BaseOverrides::load(Some(&config), &project, true);

        assert_eq!(overrides.system.as_deref(), Some("global system"));
        assert_eq!(overrides.append.as_deref(), Some("project append"));
    }

    #[test]
    fn project_files_are_found_from_a_subdirectory_up_to_the_git_root() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().join("outer");
        let project = outer.join("project");
        let cwd = project.join("src/deep");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(project.join(".git")).unwrap();
        fs::create_dir_all(project.join(".rustbucket")).unwrap();
        fs::create_dir_all(outer.join(".rustbucket")).unwrap();
        fs::write(project.join(".rustbucket/SYSTEM.md"), "project system").unwrap();
        // Above the git root: outside the project, so it must not be read.
        fs::write(outer.join(".rustbucket/APPEND_SYSTEM.md"), "outside append").unwrap();

        let overrides = BaseOverrides::load(None, &cwd, true);

        assert_eq!(overrides.system.as_deref(), Some("project system"));
        assert_eq!(overrides.append, None);
    }

    #[test]
    fn only_the_nearest_rb_is_the_project_layer() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        let cwd = project.join("pkg/src");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(project.join(".git")).unwrap();
        fs::create_dir_all(project.join(".rustbucket")).unwrap();
        fs::create_dir_all(project.join("pkg/.rustbucket")).unwrap();
        fs::write(project.join(".rustbucket/SYSTEM.md"), "outer system").unwrap();
        fs::write(
            project.join("pkg/.rustbucket/APPEND_SYSTEM.md"),
            "inner append",
        )
        .unwrap();

        let overrides = BaseOverrides::load(None, &cwd, true);

        assert_eq!(overrides.append.as_deref(), Some("inner append"));
        assert_eq!(
            overrides.system, None,
            "an outer .rustbucket never stacks on the nearer one"
        );
    }

    #[test]
    fn missing_and_blank_files_are_no_override() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        let project = tmp.path().join("project");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(project.join(".git")).unwrap();
        fs::create_dir_all(project.join(".rustbucket")).unwrap();

        // Nothing on disk.
        assert_eq!(
            BaseOverrides::load(Some(&config), &project, true),
            BaseOverrides::default()
        );
        // A config dir that does not exist.
        assert_eq!(
            BaseOverrides::load(Some(&tmp.path().join("nope")), &project, true),
            BaseOverrides::default()
        );

        // A blank project file does not shadow the config dir's file.
        fs::write(project.join(".rustbucket/SYSTEM.md"), " \n\t\n").unwrap();
        fs::write(config.join("SYSTEM.md"), "global system").unwrap();
        let overrides = BaseOverrides::load(Some(&config), &project, true);
        assert_eq!(overrides.system.as_deref(), Some("global system"));

        // A blank file everywhere leaves the default in place.
        fs::write(config.join("SYSTEM.md"), "").unwrap();
        let overrides = BaseOverrides::load(Some(&config), &project, true);
        assert_eq!(overrides.system, None);
    }

    #[test]
    fn only_a_regular_file_is_an_override() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        let project = tmp.path().join("project");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(project.join(".git")).unwrap();
        // A directory where the project's file would be.
        fs::create_dir_all(project.join(".rustbucket/SYSTEM.md")).unwrap();
        fs::write(config.join("SYSTEM.md"), "global system").unwrap();

        let overrides = BaseOverrides::load(Some(&config), &project, true);

        assert_eq!(overrides.system.as_deref(), Some("global system"));
    }
}
