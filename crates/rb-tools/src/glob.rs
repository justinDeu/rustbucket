use crate::limits::GLOB_MAX_RESULTS;
use crate::permissions::ReadDeny;
use crate::search::{SearchRoot, opt_str};
use crate::{
    Concurrency, PermissionParamSpec, Tool, ToolCategory, ToolContext, ToolDescriptor, ToolOutput,
    ToolPermissionSpec,
};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

/// Find files by name pattern, newest first.
pub struct GlobTool {
    descriptor: ToolDescriptor,
}

impl GlobTool {
    pub fn new() -> Self {
        let descriptor = ToolDescriptor {
            name: "glob".to_string(),
            description: "Find files by glob, such as `**/*.rs`. Returns paths relative to the \
                working directory, newest first, at most 200. Respects .gitignore. A \
                pattern without a slash matches at any depth. A leading `!` excludes."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string"
                    },
                    "path": {
                        "type": "string"
                    }
                },
                "required": ["pattern"]
            }),
            category: ToolCategory::Read,
            permission: ToolPermissionSpec {
                category: ToolCategory::Read,
                params: vec![PermissionParamSpec::Path {
                    name: "path".to_string(),
                    access: "read".to_string(),
                }],
            },
            concurrency: Concurrency::Exclusive,
        };
        Self { descriptor }
    }
}

impl Default for GlobTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for GlobTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn run(&self, args: serde_json::Value, ctx: &ToolContext) -> ToolOutput {
        self.execute(args, ctx).await.into()
    }
}

impl GlobTool {
    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<String> {
        let pattern = args
            .get("pattern")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| anyhow!("glob tool requires {{\"pattern\": \"...\"}}"))?
            .to_string();
        let path = opt_str(&args, "path").map(str::to_string);
        let cwd = ctx.cwd.to_path_buf();
        let roots = ctx.roots.read_roots().to_vec();
        let deny = ctx.state.read_deny();
        // The walk blocks, so keep it off the runtime.
        tokio::task::spawn_blocking(move || find(&pattern, path.as_deref(), &cwd, &roots, deny))
            .await
            .map_err(|e| anyhow!("glob task failed: {e}"))?
    }
}

fn find(
    pattern: &str,
    path: Option<&str>,
    cwd: &Path,
    roots: &[PathBuf],
    deny: Option<Arc<ReadDeny>>,
) -> Result<String> {
    let root = SearchRoot::resolve(path, cwd, roots, deny)?;
    if !root.root.is_dir() {
        return Err(anyhow!(
            "path is not a directory: {}",
            root.display(&root.root)
        ));
    }
    // `./src/*.rs` and `src/*.rs` mean the same thing here.
    let pattern = pattern.strip_prefix("./").unwrap_or(pattern);
    let walker = root.walker();
    let glob = root.glob(pattern)?;

    let mut found: Vec<(SystemTime, String)> = Vec::new();
    for entry in walker.build() {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|t| t.is_file()) || !glob.keeps(&entry) {
            continue;
        }
        let modified = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        found.push((modified, root.display(entry.path())));
    }
    let note = root.skipped_note();
    let with_note = |mut text: String| {
        if let Some(note) = &note {
            text.push_str("\n\n");
            text.push_str(note);
        }
        text
    };
    if found.is_empty() {
        return Ok(with_note("No files found.".to_string()));
    }

    // Newest first. Equal times fall back to path order (the walk order,
    // which the stable sort keeps) so output is the same from run to run.
    found.sort_by(|a, b| b.0.cmp(&a.0));
    let total = found.len();
    let shown: Vec<&str> = found
        .iter()
        .take(GLOB_MAX_RESULTS)
        .map(|(_, path)| path.as_str())
        .collect();
    let mut text = shown.join("\n");
    if total > GLOB_MAX_RESULTS {
        text.push_str(&format!(
            "\n\n[truncated: showing the {GLOB_MAX_RESULTS} newest of {total} files. \
             Narrow the pattern or set path to a subdirectory.]"
        ));
    }
    Ok(with_note(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    struct Tree {
        dir: tempfile::TempDir,
        /// Ages are measured from one instant so equal ages mean equal times.
        now: SystemTime,
    }

    impl Tree {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().expect("tempdir"),
                now: SystemTime::now(),
            }
        }

        /// Write a file whose modification time is `age_secs` in the past.
        fn write_aged(&self, rel: &str, age_secs: u64) {
            let path = self.dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).expect("mkdir");
            fs::write(&path, "x").expect("write");
            let when = self.now - Duration::from_secs(age_secs);
            fs::File::options()
                .write(true)
                .open(&path)
                .expect("open")
                .set_modified(when)
                .expect("set mtime");
        }

        fn write(&self, rel: &str) {
            self.write_aged(rel, 0);
        }

        async fn glob(&self, args: serde_json::Value) -> String {
            GlobTool::new()
                .run(args, &ToolContext::new(self.dir.path()))
                .await
                .into_result()
                .expect("glob succeeds")
        }

        async fn glob_err(&self, args: serde_json::Value) -> String {
            GlobTool::new()
                .run(args, &ToolContext::new(self.dir.path()))
                .await
                .into_result()
                .expect_err("glob fails")
                .to_string()
        }
    }

    fn lines(text: &str) -> Vec<&str> {
        text.lines().collect()
    }

    #[tokio::test]
    async fn results_are_newest_first() {
        let t = Tree::new();
        t.write_aged("old.rs", 3000);
        t.write_aged("src/newest.rs", 10);
        t.write_aged("mid.rs", 500);
        let out = t.glob(json!({"pattern": "**/*.rs"})).await;
        assert_eq!(lines(&out), ["src/newest.rs", "mid.rs", "old.rs"]);
    }

    #[tokio::test]
    async fn equal_times_fall_back_to_path_order() {
        let t = Tree::new();
        for name in ["c.rs", "a.rs", "b.rs"] {
            t.write_aged(name, 100);
        }
        let out = t.glob(json!({"pattern": "*.rs"})).await;
        assert_eq!(lines(&out), ["a.rs", "b.rs", "c.rs"]);
    }

    #[tokio::test]
    async fn pattern_without_a_slash_matches_at_any_depth() {
        let t = Tree::new();
        t.write_aged("a.toml", 30);
        t.write_aged("deep/er/b.toml", 20);
        t.write_aged("c.rs", 10);
        let out = t.glob(json!({"pattern": "*.toml"})).await;
        assert_eq!(lines(&out), ["deep/er/b.toml", "a.toml"]);
    }

    #[tokio::test]
    async fn pattern_with_a_directory_is_anchored_to_the_search_root() {
        let t = Tree::new();
        t.write_aged("src/a/mod.rs", 10);
        t.write_aged("src/mod.rs", 20);
        t.write_aged("other/src/mod.rs", 30);
        let out = t.glob(json!({"pattern": "src/**/mod.rs"})).await;
        assert_eq!(lines(&out), ["src/a/mod.rs", "src/mod.rs"]);
        let out = t.glob(json!({"pattern": "./src/mod.rs"})).await;
        assert_eq!(lines(&out), ["src/mod.rs"]);
    }

    #[tokio::test]
    async fn path_scopes_the_search_and_results_stay_relative_to_cwd() {
        let t = Tree::new();
        t.write_aged("a.rs", 10);
        t.write_aged("sub/b.rs", 20);
        let out = t.glob(json!({"pattern": "*.rs", "path": "sub"})).await;
        assert_eq!(lines(&out), ["sub/b.rs"]);
    }

    #[tokio::test]
    async fn respects_gitignore_outside_a_git_repository() {
        let t = Tree::new();
        fs::write(t.dir.path().join(".gitignore"), "skip.rs\ntarget/\n").unwrap();
        t.write_aged("keep.rs", 10);
        t.write_aged("skip.rs", 10);
        t.write_aged("target/gen.rs", 10);
        let out = t.glob(json!({"pattern": "*.rs"})).await;
        assert_eq!(lines(&out), ["keep.rs"]);
    }

    #[tokio::test]
    async fn finds_hidden_files_but_not_dot_git() {
        let t = Tree::new();
        t.write_aged(".github/workflows/ci.yml", 10);
        t.write_aged(".git/hooks/pre-commit.yml", 10);
        let out = t.glob(json!({"pattern": "**/*.yml"})).await;
        assert_eq!(lines(&out), [".github/workflows/ci.yml"]);
    }

    #[tokio::test]
    async fn returns_files_not_directories() {
        let t = Tree::new();
        fs::create_dir_all(t.dir.path().join("dir.rs")).unwrap();
        t.write_aged("real.rs", 10);
        let out = t.glob(json!({"pattern": "*.rs"})).await;
        assert_eq!(lines(&out), ["real.rs"]);
    }

    #[tokio::test]
    async fn no_match_says_so() {
        let t = Tree::new();
        t.write("a.rs");
        assert_eq!(t.glob(json!({"pattern": "*.go"})).await, "No files found.");
    }

    #[tokio::test]
    async fn truncates_to_the_newest_with_a_note() {
        let t = Tree::new();
        let total = GLOB_MAX_RESULTS + 5;
        for i in 0..total {
            // File 0 is the oldest, the last file the newest.
            t.write_aged(&format!("f{i:04}.txt"), (total - i) as u64 * 10);
        }
        let out = t.glob(json!({"pattern": "*.txt"})).await;
        let shown = lines(&out);
        assert_eq!(shown[0], format!("f{:04}.txt", total - 1));
        assert_eq!(shown[GLOB_MAX_RESULTS - 1], "f0005.txt");
        assert!(!out.contains("f0004.txt"));
        assert!(
            out.contains(&format!(
                "[truncated: showing the {GLOB_MAX_RESULTS} newest of {total} files."
            )),
            "{out}"
        );
    }

    #[tokio::test]
    async fn path_outside_the_working_directory_is_rejected() {
        let t = Tree::new();
        let err = t.glob_err(json!({"pattern": "*", "path": "../"})).await;
        assert!(err.contains("outside the workspace"), "{err}");
    }

    #[tokio::test]
    async fn path_must_be_a_directory() {
        let t = Tree::new();
        t.write("a.rs");
        let err = t.glob_err(json!({"pattern": "*", "path": "a.rs"})).await;
        assert!(err.contains("not a directory"), "{err}");
    }

    #[tokio::test]
    async fn rejects_bad_arguments() {
        let t = Tree::new();
        assert!(t.glob_err(json!({})).await.contains("pattern"));
        assert!(
            t.glob_err(json!({"pattern": "  "}))
                .await
                .contains("pattern")
        );
        assert!(
            t.glob_err(json!({"pattern": "[a"}))
                .await
                .contains("invalid glob")
        );
    }

    #[test]
    fn descriptor_is_a_read_tool() {
        let tool = GlobTool::new();
        let d = tool.descriptor();
        assert_eq!(d.name, "glob");
        assert!(matches!(d.category, ToolCategory::Read));
    }

    #[tokio::test]
    async fn a_walk_skips_denied_paths_and_counts_them() {
        let t = Tree::new();
        t.write(".env");
        t.write("a.txt");
        let base = fs::canonicalize(t.dir.path()).unwrap();
        let mut ctx = crate::ToolContext::new(&base);
        ctx.state
            .insert(std::sync::Arc::new(ReadDeny::new(&["**/.env".to_string()])));
        let out = GlobTool::new()
            .run(json!({"pattern": "*"}), &ctx)
            .await
            .into_result()
            .unwrap();
        assert_eq!(
            out,
            "a.txt\n\n[1 path skipped by read_deny. Ask the user to read it directly if it is needed.]"
        );
    }
}
