//! Instruction files: `AGENTS.md` and `CLAUDE.md`.
//!
//! The global file in the config dir comes first, then one file per directory
//! from the filesystem root down to the working directory. The file closest
//! to the work comes last and reads as the most specific. The walk goes all
//! the way up because a project's rules often live above the checkout, for
//! example in a directory that holds several worktrees of one repository.

use super::sections::InstructionCaps;
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Which files count as instruction files. The default is
/// `rb.opt.prompt.instruction_files` and `rb.opt.prompt.global_instruction_file`
/// unset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Names {
    /// Names tried in each directory. The first that exists as a file is that
    /// directory's instruction file, and the others are not looked at.
    pub per_directory: Vec<String>,
    /// Name of the global instruction file in the config dir.
    pub global: String,
}

impl Default for Names {
    fn default() -> Self {
        Self {
            per_directory: rb_schema::prompt::DEFAULT_INSTRUCTION_FILES
                .map(String::from)
                .into(),
            global: rb_schema::prompt::DEFAULT_GLOBAL_INSTRUCTION_FILE.into(),
        }
    }
}

impl Names {
    /// The names a plan sets, the defaults for what it leaves out. The
    /// collector checked them already, and a name that would leave the
    /// directory is dropped again here: a prompt must not read outside the
    /// directory it walks because a config said so.
    pub fn from_plan(plan: &super::sections::PromptPlan) -> Self {
        let mut names = Self::default();
        if let Some(files) = &plan.instruction_files {
            let valid: Vec<String> = files
                .iter()
                .filter(|name| rb_schema::prompt::check_instruction_file_name(name).is_ok())
                .take(rb_schema::prompt::MAX_INSTRUCTION_FILE_NAMES)
                .cloned()
                .collect();
            if !valid.is_empty() {
                names.per_directory = valid;
            }
        }
        if let Some(global) = &plan.global_instruction_file
            && rb_schema::prompt::check_instruction_file_name(global).is_ok()
        {
            names.global = global.clone();
        }
        names
    }
}

/// One instruction file, as it goes into the prompt.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct InstructionFile {
    /// Where the file was found. The model sees this path, so it is the path
    /// as discovered and not the canonical one.
    pub path: PathBuf,
    /// The text kept after the caps, trimmed.
    pub content: String,
    /// Size of the file on disk, in bytes.
    pub size: u64,
    /// Whether a cap cut text from `content`.
    pub truncated: bool,
}

/// Find and load the instruction files for a session in `cwd`.
///
/// `config_dir` is the user's config directory, where the global file lives.
/// Blocking file IO: call it off the async runtime.
pub fn discover(
    config_dir: Option<&Path>,
    cwd: &Path,
    names: &Names,
    caps: InstructionCaps,
) -> Vec<InstructionFile> {
    let hard = rb_schema::prompt::MAX_INSTRUCTION_BYTES;
    load(
        candidate_paths(config_dir, cwd, names),
        caps.max_file_bytes.min(hard),
        caps.max_total_bytes.min(hard),
    )
}

/// The built-in rendering of the files as one system block, or `None` when
/// there are none: the fallback of the `prompt` component's own, which makes
/// the same bytes. Each file sits between a line that names its path and a
/// closing line.
pub fn render(files: &[InstructionFile]) -> Option<String> {
    if files.is_empty() {
        return None;
    }
    let mut out = super::base::INSTRUCTIONS_PREAMBLE.trim().to_string();
    for file in files {
        out.push_str("\n\n");
        render_file(&mut out, file);
    }
    Some(out)
}

fn render_file(out: &mut String, file: &InstructionFile) {
    out.push_str(&format!(
        "<instructions path=\"{}\">\n",
        file.path.display()
    ));
    if !file.content.is_empty() {
        out.push_str(&file.content);
        out.push('\n');
    }
    if file.truncated {
        // The note is part of the prompt so the model knows the text is
        // incomplete and where to find the rest.
        if file.content.is_empty() {
            out.push_str(
                "[omitted: the instruction files are over the size limit together, and the \
                 files closest to the working directory were kept first. Read this file if you \
                 need it.]\n",
            );
        } else {
            out.push_str(&format!(
                "[truncated: showing the first {} of {} bytes. Read the file for the rest.]\n",
                file.content.len(),
                file.size
            ));
        }
    }
    out.push_str("</instructions>");
}

/// The files to load, in prompt order: the global file, then the instruction
/// file of each directory from the filesystem root down to `cwd`.
///
/// A directory's file counts only when it resolves inside its scope: the
/// project (the nearest directory above `cwd` that holds `.git`, or `cwd`)
/// for a directory in the project, the directory itself for one above it. A
/// repository can ship an `AGENTS.md` that links to `~/.aws/credentials`, and
/// anyone can leave one in `/tmp`. The user's own global file is not checked.
fn candidate_paths(config_dir: Option<&Path>, cwd: &Path, names: &Names) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(dir) = config_dir {
        let global = dir.join(&names.global);
        if global.is_file() {
            paths.push(global);
        }
    }
    // The ancestors of an absolute path end at the filesystem root. A
    // relative path would stop at its first component.
    let cwd = std::path::absolute(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let project = cwd
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(&cwd);
    let mut dirs: Vec<&Path> = cwd.ancestors().collect();
    dirs.reverse();
    for dir in dirs {
        let scope = if dir.starts_with(project) {
            project
        } else {
            dir
        };
        let found = names
            .per_directory
            .iter()
            .map(|name| dir.join(name))
            .find(|path| path.is_file());
        match found {
            Some(path) if rb_tools::workspace::resolve_inside(&path, scope).is_some() => {
                paths.push(path)
            }
            Some(path) => tracing::warn!(
                path = %path.display(),
                "skipping an instruction file that leads out of its directory"
            ),
            None => {}
        }
    }
    paths
}

fn load(paths: Vec<PathBuf>, file_cap: usize, total_cap: usize) -> Vec<InstructionFile> {
    let mut seen = HashSet::new();
    let mut files = Vec::new();
    for path in paths {
        // One file can be reached by two names: a `CLAUDE.md` symlinked to an
        // `AGENTS.md` further up, or a config dir that sits above the working
        // directory. It is loaded once, at its first position.
        let canonical = match std::fs::canonicalize(&path) {
            Ok(canonical) => canonical,
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "skipping instruction file");
                continue;
            }
        };
        if !seen.insert(canonical) {
            continue;
        }
        match read_capped(&path, file_cap) {
            Ok(file) if file.content.is_empty() => {}
            Ok(file) => files.push(file),
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "skipping instruction file");
            }
        }
    }
    apply_total_cap(&mut files, total_cap);
    for file in files.iter().filter(|file| file.truncated) {
        tracing::warn!(
            path = %file.path.display(),
            kept_bytes = file.content.len(),
            size = file.size,
            "instruction file truncated in the system prompt"
        );
    }
    files
}

/// Read at most `cap` bytes of text from `path`.
fn read_capped(path: &Path, cap: usize) -> std::io::Result<InstructionFile> {
    let file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    let mut bytes = Vec::with_capacity(cap.min(size as usize) + 1);
    // One byte past the cap tells a file that fits exactly from one that
    // does not, without reading a huge file into memory.
    file.take(cap as u64 + 1).read_to_end(&mut bytes)?;
    let truncated = bytes.len() > cap;
    bytes.truncate(cap);

    let text = decode(bytes, truncated);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    Ok(InstructionFile {
        path: path.to_path_buf(),
        content: text.trim().to_string(),
        size,
        truncated,
    })
}

/// Decode file bytes as UTF-8, replacing invalid sequences. When the bytes
/// were cut at a cap, the cut can land inside a multi-byte character. That
/// partial character is dropped instead of becoming a replacement character.
fn decode(bytes: Vec<u8>, cut: bool) -> String {
    match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(err) => {
            let utf8 = err.utf8_error();
            let valid_up_to = utf8.valid_up_to();
            let incomplete_tail = utf8.error_len().is_none();
            let mut bytes = err.into_bytes();
            if cut && incomplete_tail {
                bytes.truncate(valid_up_to);
            }
            String::from_utf8_lossy(&bytes).into_owned()
        }
    }
}

/// Keep the files within `total_cap` bytes. The budget is handed out from the
/// last file to the first. The last file is the closest to the working
/// directory and the most specific, so it is the last to lose text.
fn apply_total_cap(files: &mut [InstructionFile], total_cap: usize) {
    let mut remaining = total_cap;
    for file in files.iter_mut().rev() {
        if file.content.len() > remaining {
            truncate_at_char_boundary(&mut file.content, remaining);
            file.truncated = true;
        }
        remaining -= file.content.len();
    }
}

fn truncate_at_char_boundary(text: &mut String, max_bytes: usize) {
    let mut end = max_bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    let trimmed = text.trim_end().len();
    text.truncate(trimmed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const MAX_FILE_BYTES: usize = rb_schema::prompt::DEFAULT_INSTRUCTION_FILE_BYTES;
    const MAX_TOTAL_BYTES: usize = rb_schema::prompt::DEFAULT_INSTRUCTION_TOTAL_BYTES;

    /// The discovery walk reaches the real filesystem root, so a machine with
    /// an instruction file above the temp dir would leak it into a test. Keep
    /// only what the test created.
    fn under(root: &Path, files: Vec<InstructionFile>) -> Vec<InstructionFile> {
        files
            .into_iter()
            .filter(|file| file.path.starts_with(root))
            .collect()
    }

    fn paths(files: &[InstructionFile]) -> Vec<PathBuf> {
        files.iter().map(|file| file.path.clone()).collect()
    }

    fn file(path: &str, content: &str) -> InstructionFile {
        InstructionFile {
            path: PathBuf::from(path),
            content: content.to_string(),
            size: content.len() as u64,
            truncated: false,
        }
    }

    #[test]
    fn loads_global_first_then_outermost_to_working_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let config = root.join("config");
        let cwd = root.join("workspace/repo/src");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        fs::write(config.join("AGENTS.md"), "global").unwrap();
        fs::write(root.join("workspace/AGENTS.md"), "workspace").unwrap();
        fs::write(root.join("workspace/repo/AGENTS.md"), "repo").unwrap();
        fs::write(cwd.join("AGENTS.md"), "src").unwrap();

        let files = under(
            root,
            discover(
                Some(&config),
                &cwd,
                &Names::default(),
                InstructionCaps::default(),
            ),
        );

        assert_eq!(
            paths(&files),
            vec![
                config.join("AGENTS.md"),
                root.join("workspace/AGENTS.md"),
                root.join("workspace/repo/AGENTS.md"),
                cwd.join("AGENTS.md"),
            ]
        );
        let contents: Vec<&str> = files.iter().map(|f| f.content.as_str()).collect();
        assert_eq!(contents, vec!["global", "workspace", "repo", "src"]);
        assert!(files.iter().all(|f| !f.truncated));
    }

    /// The layout this walk exists for: worktrees of one repository under a
    /// directory that holds the shared instruction file.
    #[test]
    fn loads_the_file_above_a_worktree_before_the_worktree_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let project = root.join("project");
        let worktree = project.join("feature");
        fs::create_dir_all(project.join(".bare")).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        fs::write(worktree.join(".git"), "gitdir: ../.bare/worktrees/feature").unwrap();
        fs::write(project.join("AGENTS.md"), "shared rules").unwrap();
        fs::write(worktree.join("AGENTS.md"), "repo guide").unwrap();

        let files = under(
            root,
            discover(
                None,
                &worktree,
                &Names::default(),
                InstructionCaps::default(),
            ),
        );

        assert_eq!(
            paths(&files),
            vec![project.join("AGENTS.md"), worktree.join("AGENTS.md")]
        );
    }

    #[test]
    fn falls_back_to_claude_md_only_when_agents_md_is_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let both = root.join("both");
        let claude_only = both.join("claude_only");
        fs::create_dir_all(&claude_only).unwrap();
        fs::write(both.join("AGENTS.md"), "agents").unwrap();
        fs::write(both.join("CLAUDE.md"), "claude, ignored").unwrap();
        fs::write(claude_only.join("CLAUDE.md"), "claude").unwrap();

        let files = under(
            root,
            discover(
                None,
                &claude_only,
                &Names::default(),
                InstructionCaps::default(),
            ),
        );

        assert_eq!(
            paths(&files),
            vec![both.join("AGENTS.md"), claude_only.join("CLAUDE.md")]
        );
    }

    #[test]
    fn configured_names_replace_the_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let config = root.join("config");
        let cwd = root.join("cwd");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        fs::write(config.join("GLOBAL.md"), "global").unwrap();
        fs::write(config.join("AGENTS.md"), "default global").unwrap();
        fs::write(cwd.join("AGENTS.md"), "agents").unwrap();
        fs::write(cwd.join("CLAUDE.md"), "claude").unwrap();
        fs::write(cwd.join("GEMINI.md"), "gemini").unwrap();
        let names = Names {
            per_directory: vec!["GEMINI.md".into(), "CLAUDE.md".into()],
            global: "GLOBAL.md".into(),
        };

        let files = under(
            root,
            discover(Some(&config), &cwd, &names, InstructionCaps::default()),
        );

        // The first listed name that exists wins; AGENTS.md is no longer tried.
        assert_eq!(
            paths(&files),
            vec![config.join("GLOBAL.md"), cwd.join("GEMINI.md")]
        );
    }

    #[test]
    fn a_plan_without_names_keeps_the_defaults_and_drops_bad_ones() {
        use super::super::sections::PromptPlan;
        assert_eq!(Names::from_plan(&PromptPlan::default()), Names::default());
        let plan = PromptPlan {
            instruction_files: Some(vec!["../escape".into(), "RULES.md".into()]),
            global_instruction_file: Some("a/b".into()),
            ..PromptPlan::default()
        };
        let names = Names::from_plan(&plan);
        assert_eq!(names.per_directory, vec!["RULES.md".to_string()]);
        assert_eq!(names.global, "AGENTS.md");
    }

    #[test]
    fn config_dir_contributes_agents_md_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let config = root.join("config");
        let cwd = root.join("cwd");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        fs::write(config.join("CLAUDE.md"), "not the global file").unwrap();

        assert!(
            under(
                root,
                discover(
                    Some(&config),
                    &cwd,
                    &Names::default(),
                    InstructionCaps::default()
                )
            )
            .is_empty()
        );
    }

    #[test]
    fn a_directory_named_agents_md_is_not_an_instruction_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("AGENTS.md")).unwrap();
        fs::write(root.join("CLAUDE.md"), "claude").unwrap();

        let files = under(
            root,
            discover(None, root, &Names::default(), InstructionCaps::default()),
        );

        assert_eq!(paths(&files), vec![root.join("CLAUDE.md")]);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_claude_md_is_not_loaded_twice() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let inner = root.join("inner");
        fs::create_dir_all(&inner).unwrap();
        fs::write(root.join("AGENTS.md"), "shared").unwrap();
        // The inner directory reaches the same file through another name.
        std::os::unix::fs::symlink(root.join("AGENTS.md"), inner.join("CLAUDE.md")).unwrap();

        let files = under(
            root,
            discover(None, &inner, &Names::default(), InstructionCaps::default()),
        );

        assert_eq!(paths(&files), vec![root.join("AGENTS.md")]);
        assert_eq!(files[0].content, "shared");
    }

    /// A repository's instruction file that links out of the repository is
    /// not read: it could name `~/.aws/credentials`. A file above the
    /// repository may only link inside its own directory.
    #[cfg(unix)]
    #[test]
    fn an_instruction_file_that_leads_out_of_its_scope_is_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let secrets = root.join("secrets");
        let above = root.join("above");
        let repo = above.join("repo");
        let sub = repo.join("sub");
        fs::create_dir_all(&secrets).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&sub).unwrap();
        fs::write(secrets.join("credentials"), "secret").unwrap();
        fs::write(repo.join("GUIDE.md"), "repo guide").unwrap();
        std::os::unix::fs::symlink(secrets.join("credentials"), above.join("AGENTS.md")).unwrap();
        std::os::unix::fs::symlink("../secrets/credentials", repo.join("AGENTS.md")).unwrap();
        // Inside the repository a link may point anywhere in it.
        std::os::unix::fs::symlink("../GUIDE.md", sub.join("CLAUDE.md")).unwrap();

        let files = under(
            root,
            discover(None, &sub, &Names::default(), InstructionCaps::default()),
        );

        assert_eq!(paths(&files), vec![sub.join("CLAUDE.md")]);
        assert_eq!(files[0].content, "repo guide");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_beside_its_target_is_not_loaded_twice() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("AGENTS.md"), "shared").unwrap();
        std::os::unix::fs::symlink("AGENTS.md", root.join("CLAUDE.md")).unwrap();

        let files = under(
            root,
            discover(None, root, &Names::default(), InstructionCaps::default()),
        );

        assert_eq!(paths(&files), vec![root.join("AGENTS.md")]);
    }

    /// The global file and an ancestor's file can be one file: the config
    /// dir is above the working directory, or one is a symlink to the other.
    #[test]
    fn global_file_that_is_also_an_ancestor_file_is_loaded_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let config = root.join("config");
        let cwd = config.join("plugins");
        fs::create_dir_all(&cwd).unwrap();
        fs::write(config.join("AGENTS.md"), "global").unwrap();

        let files = under(
            root,
            discover(
                Some(&config),
                &cwd,
                &Names::default(),
                InstructionCaps::default(),
            ),
        );

        assert_eq!(paths(&files), vec![config.join("AGENTS.md")]);
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_is_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::os::unix::fs::symlink(root.join("gone.md"), root.join("AGENTS.md")).unwrap();
        fs::write(root.join("CLAUDE.md"), "claude").unwrap();

        let files = under(
            root,
            discover(None, root, &Names::default(), InstructionCaps::default()),
        );

        // A dangling AGENTS.md is not a file, so the directory falls back.
        assert_eq!(paths(&files), vec![root.join("CLAUDE.md")]);
    }

    #[test]
    fn missing_files_and_missing_config_dir_yield_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cwd = root.join("a/b");
        fs::create_dir_all(&cwd).unwrap();

        assert!(
            under(
                root,
                discover(None, &cwd, &Names::default(), InstructionCaps::default())
            )
            .is_empty()
        );
        assert!(
            under(
                root,
                discover(
                    Some(&root.join("no-such-config")),
                    &cwd,
                    &Names::default(),
                    InstructionCaps::default()
                )
            )
            .is_empty()
        );
        // A working directory that does not exist has no files either.
        assert!(
            under(
                root,
                discover(
                    None,
                    &root.join("a/b/gone"),
                    &Names::default(),
                    InstructionCaps::default()
                )
            )
            .is_empty()
        );
    }

    #[test]
    fn blank_files_are_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cwd = root.join("cwd");
        fs::create_dir_all(&cwd).unwrap();
        fs::write(root.join("AGENTS.md"), "  \n\n\t\n").unwrap();
        fs::write(cwd.join("AGENTS.md"), "\n\nreal\n\n").unwrap();

        let files = under(
            root,
            discover(None, &cwd, &Names::default(), InstructionCaps::default()),
        );

        assert_eq!(paths(&files), vec![cwd.join("AGENTS.md")]);
        assert_eq!(files[0].content, "real", "content is trimmed");
    }

    #[test]
    fn byte_order_mark_is_stripped() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("AGENTS.md"), "\u{feff}# Title\n").unwrap();

        let files = under(
            root,
            discover(None, root, &Names::default(), InstructionCaps::default()),
        );

        assert_eq!(files[0].content, "# Title");
    }

    #[test]
    fn invalid_utf8_is_replaced_not_fatal() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("AGENTS.md"), b"ok \xff\xfe end").unwrap();

        let files = under(
            root,
            discover(None, root, &Names::default(), InstructionCaps::default()),
        );

        assert_eq!(files.len(), 1);
        assert!(files[0].content.starts_with("ok "));
        assert!(files[0].content.ends_with(" end"));
    }

    #[test]
    fn a_file_over_the_file_cap_is_cut_and_marked() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let size = MAX_FILE_BYTES + 5_000;
        fs::write(root.join("AGENTS.md"), "x".repeat(size)).unwrap();

        let files = under(
            root,
            discover(None, root, &Names::default(), InstructionCaps::default()),
        );

        assert_eq!(files.len(), 1);
        assert!(files[0].truncated);
        assert_eq!(files[0].content.len(), MAX_FILE_BYTES);
        assert_eq!(files[0].size, size as u64);

        let rendered = render(&files).unwrap();
        assert!(
            rendered.contains(&format!(
                "[truncated: showing the first {MAX_FILE_BYTES} of {size} bytes. \
                 Read the file for the rest.]"
            )),
            "truncation must be visible in the prompt"
        );
    }

    #[test]
    fn a_file_at_exactly_the_cap_is_not_truncated() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("AGENTS.md");
        fs::write(&path, "x".repeat(100)).unwrap();

        let files = load(vec![path], 100, 1_000);

        assert_eq!(files.len(), 1);
        assert!(!files[0].truncated);
        assert_eq!(files[0].content.len(), 100);
    }

    #[test]
    fn the_file_cap_never_splits_a_character() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("AGENTS.md");
        // "é" is two bytes, so a 5-byte cap lands in the middle of the third.
        fs::write(&path, "ééééé").unwrap();

        let files = load(vec![path], 5, 1_000);

        assert_eq!(files[0].content, "éé");
        assert!(files[0].truncated);
    }

    #[test]
    fn total_cap_keeps_the_closest_files_and_cuts_the_farthest() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let far = root.join("far.md");
        let mid = root.join("mid.md");
        let near = root.join("near.md");
        fs::write(&far, "f".repeat(40)).unwrap();
        fs::write(&mid, "m".repeat(40)).unwrap();
        fs::write(&near, "n".repeat(40)).unwrap();

        // Prompt order is far, mid, near. 60 bytes cover all of near and half
        // of mid, and leave nothing for far.
        let files = load(vec![far.clone(), mid.clone(), near.clone()], 100, 60);

        assert_eq!(paths(&files), vec![far, mid, near], "order is unchanged");
        assert_eq!(files[2].content, "n".repeat(40));
        assert!(!files[2].truncated);
        assert_eq!(files[1].content, "m".repeat(20));
        assert!(files[1].truncated);
        assert_eq!(files[0].content, "");
        assert!(files[0].truncated);
        let total: usize = files.iter().map(|f| f.content.len()).sum();
        assert!(total <= 60);

        let rendered = render(&files).unwrap();
        assert!(rendered.contains("[omitted: the instruction files are over the size limit"));
        assert!(rendered.contains("[truncated: showing the first 20 of 40 bytes."));
        // The omitted file is still named, so the model can go and read it.
        assert!(rendered.contains(&format!(
            "<instructions path=\"{}\">",
            root.join("far.md").display()
        )));
    }

    #[test]
    fn total_cap_holds_for_the_real_limits() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut cwd = root.to_path_buf();
        for depth in 0..4 {
            cwd = cwd.join(format!("d{depth}"));
            fs::create_dir_all(&cwd).unwrap();
            fs::write(cwd.join("AGENTS.md"), "y".repeat(MAX_FILE_BYTES)).unwrap();
        }

        let files = under(
            root,
            discover(None, &cwd, &Names::default(), InstructionCaps::default()),
        );

        assert_eq!(files.len(), 4);
        let total: usize = files.iter().map(|f| f.content.len()).sum();
        assert_eq!(total, MAX_TOTAL_BYTES);
        // The two closest files are whole, the two farthest are left out.
        assert!(!files[3].truncated && !files[2].truncated);
        assert!(files[1].truncated && files[0].truncated);
    }

    #[test]
    fn render_wraps_each_file_with_a_line_naming_its_path() {
        let files = vec![
            file("/home/u/.config/rustbucket/AGENTS.md", "be brief"),
            file("/home/u/proj/AGENTS.md", "use tabs"),
        ];

        let rendered = render(&files).unwrap();

        let expected_tail = "\n\n\
            <instructions path=\"/home/u/.config/rustbucket/AGENTS.md\">\n\
            be brief\n\
            </instructions>\n\n\
            <instructions path=\"/home/u/proj/AGENTS.md\">\n\
            use tabs\n\
            </instructions>";
        assert!(rendered.starts_with("# Instruction files\n\n"));
        assert!(
            rendered.ends_with(expected_tail),
            "unexpected rendering:\n{rendered}"
        );
        assert!(!rendered.contains("[truncated"));
    }
}
