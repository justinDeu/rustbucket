use crate::limits::{
    GREP_DEFAULT_LIMIT, GREP_MAX_CONTEXT, GREP_MAX_LIMIT, GREP_MAX_LINE_CHARS,
    GREP_MAX_OUTPUT_BYTES,
};
use crate::permissions::ReadDeny;
use crate::search::{SearchRoot, opt_bool, opt_str, opt_usize};
use crate::{
    Concurrency, PermissionParamSpec, Tool, ToolCategory, ToolContext, ToolDescriptor, ToolOutput,
    ToolPermissionSpec,
};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{
    BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkContextKind, SinkFinish,
    SinkMatch,
};
use ignore::types::TypesBuilder;
use serde_json::json;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Regex search over file contents, built on the ripgrep library crates.
pub struct GrepTool {
    descriptor: ToolDescriptor,
}

impl GrepTool {
    pub fn new() -> Self {
        let descriptor = ToolDescriptor {
            name: "grep".to_string(),
            description:
                "Search file contents with a Rust regex, like ripgrep. Respects .gitignore \
                and skips binary files. Output modes: `files_with_matches` (default) lists \
                paths, `content` gives `path:line:text`, `count` gives `path:N`."
                    .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string"
                    },
                    "path": {
                        "type": "string"
                    },
                    "glob": {
                        "type": "string",
                        "description": "Filter files by glob, such as `*.rs`. A leading `!` excludes"
                    },
                    "type": {
                        "type": "string",
                        "description": "A ripgrep file type, such as `rust` or `py`"
                    },
                    "output_mode": {
                        "type": "string",
                        "enum": ["files_with_matches", "content", "count"]
                    },
                    "context": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Max 20"
                    },
                    "case_insensitive": {
                        "type": "boolean"
                    },
                    "multiline": {
                        "type": "boolean"
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Default 250, max 5000"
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

impl Default for GrepTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for GrepTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn run(&self, args: serde_json::Value, ctx: &ToolContext) -> ToolOutput {
        self.execute(args, ctx).await.into()
    }
}

impl GrepTool {
    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<String> {
        let params = Params::parse(&args)?;
        let cwd = ctx.cwd.to_path_buf();
        let roots = ctx.roots.read_roots().to_vec();
        // The walk and the file reads block, so keep them off the runtime.
        let deny = ctx.state.read_deny();
        tokio::task::spawn_blocking(move || search(&params, &cwd, &roots, deny))
            .await
            .map_err(|e| anyhow!("search task failed: {e}"))?
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    FilesWithMatches,
    Content,
    Count,
}

struct Params {
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
    file_type: Option<String>,
    mode: Mode,
    context: usize,
    case_insensitive: bool,
    multiline: bool,
    limit: usize,
}

impl Params {
    fn parse(args: &serde_json::Value) -> Result<Self> {
        let pattern = args
            .get("pattern")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("grep tool requires {{\"pattern\": \"...\"}}"))?;
        if pattern.is_empty() {
            return Err(anyhow!("pattern cannot be empty"));
        }
        let mode = match opt_str(args, "output_mode") {
            None | Some("files_with_matches") => Mode::FilesWithMatches,
            Some("content") => Mode::Content,
            Some("count") => Mode::Count,
            Some(other) => {
                return Err(anyhow!(
                    "unknown output_mode {other:?}: use files_with_matches, content or count"
                ));
            }
        };
        let limit = match opt_usize(args, "limit")? {
            None => GREP_DEFAULT_LIMIT,
            Some(0) => return Err(anyhow!("limit must be at least 1")),
            Some(n) => n.min(GREP_MAX_LIMIT),
        };
        let context = opt_usize(args, "context")?
            .unwrap_or(0)
            .min(GREP_MAX_CONTEXT);
        Ok(Self {
            pattern: pattern.to_string(),
            path: opt_str(args, "path").map(str::to_string),
            glob: opt_str(args, "glob").map(str::to_string),
            file_type: opt_str(args, "type").map(str::to_string),
            mode,
            context,
            case_insensitive: opt_bool(args, "case_insensitive"),
            multiline: opt_bool(args, "multiline"),
            limit,
        })
    }
}

/// Why collection stopped before the walk finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    Limit,
    Bytes,
}

/// Output gathered across files.
struct Collected {
    lines: Vec<String>,
    /// Results taken so far, counted the way `limit` counts them.
    entries: usize,
    bytes: usize,
    cut: Option<Cut>,
}

fn search(
    params: &Params,
    cwd: &Path,
    roots: &[PathBuf],
    deny: Option<Arc<ReadDeny>>,
) -> Result<String> {
    let root = SearchRoot::resolve(params.path.as_deref(), cwd, roots, deny)?;

    let mut matcher = RegexMatcherBuilder::new();
    matcher.case_insensitive(params.case_insensitive);
    if params.multiline {
        matcher.multi_line(true).dot_matches_new_line(true);
    } else {
        // Refuse patterns that could match a line break instead of
        // silently never matching: lines are searched one at a time.
        matcher.line_terminator(Some(b'\n'));
    }
    let matcher = matcher.build(&params.pattern).map_err(|e| {
        let hint = if !params.multiline
            && (params.pattern.contains('\n') || params.pattern.contains("\\n"))
        {
            " Set multiline to true to match across lines."
        } else {
            ""
        };
        anyhow!("invalid pattern: {e}.{hint}")
    })?;

    let mut searcher = SearcherBuilder::new()
        .line_number(true)
        .multi_line(params.multiline)
        .before_context(params.context)
        .after_context(params.context)
        // Stop at the first NUL byte. A file that is binary anywhere has its
        // results dropped in `FileSink::finish`.
        .binary_detection(BinaryDetection::quit(0))
        .build();

    let mut walker = root.walker();
    let glob = params.glob.as_deref().map(|g| root.glob(g)).transpose()?;
    if let Some(name) = &params.file_type {
        let mut types = TypesBuilder::new();
        types.add_defaults();
        types.select(name);
        let types = types.build().map_err(|e| {
            anyhow!("{e}. Use a ripgrep file type name such as rust, py, js, ts, go or md")
        })?;
        walker.types(types);
    }

    let mut out = Collected {
        lines: Vec::new(),
        entries: 0,
        bytes: 0,
        cut: None,
    };
    for entry in walker.build() {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if glob.as_ref().is_some_and(|glob| !glob.keeps(&entry)) {
            continue;
        }
        let shown = root.display(entry.path());
        let mut sink = FileSink::new(params, &shown, out.entries, out.bytes);
        // A file that cannot be read (permissions, removed mid-walk) is
        // skipped like any other file the search cannot see into.
        if searcher
            .search_path(&matcher, entry.path(), &mut sink)
            .is_err()
        {
            continue;
        }
        commit(params, &mut out, sink);
        if out.cut.is_some() {
            break;
        }
    }

    let mut text = render(params, out);
    if let Some(note) = root.skipped_note() {
        text.push_str("\n\n");
        text.push_str(&note);
    }
    Ok(text)
}

/// Add one searched file's results to the output.
fn commit(params: &Params, out: &mut Collected, sink: FileSink<'_>) {
    if sink.binary {
        return;
    }
    // Content mode ran out of budget on a match it did not take: the file
    // holds more than the limit allows even if it contributed nothing.
    if sink.hit_limit {
        out.cut = Some(Cut::Limit);
    }
    if sink.hit_bytes {
        out.cut = Some(Cut::Bytes);
    }
    if sink.found == 0 {
        return;
    }
    match params.mode {
        Mode::FilesWithMatches | Mode::Count => {
            if out.entries >= params.limit {
                out.cut = Some(Cut::Limit);
                return;
            }
            let line = if params.mode == Mode::Count {
                format!("{}:{}", sink.rel, sink.found)
            } else {
                sink.rel.to_string()
            };
            out.bytes += line.len() + 1;
            out.lines.push(line);
            out.entries += 1;
        }
        Mode::Content => {
            if params.context > 0 && !out.lines.is_empty() {
                out.lines.push("--".to_string());
            }
            out.bytes += sink.bytes;
            out.entries += sink.entries;
            out.lines.extend(sink.lines);
        }
    }
    if out.cut.is_none() && out.bytes >= GREP_MAX_OUTPUT_BYTES {
        out.cut = Some(Cut::Bytes);
    }
}

fn render(params: &Params, out: Collected) -> String {
    if out.lines.is_empty() {
        return "No matches found.".to_string();
    }
    let mut text = out.lines.join("\n");
    match out.cut {
        None => {}
        Some(Cut::Limit) => text.push_str(&format!(
            "\n\n[truncated: stopped at the limit of {} results and more exist. \
             Narrow the search with path, glob or type, or raise limit.]",
            params.limit
        )),
        Some(Cut::Bytes) => text.push_str(&format!(
            "\n\n[truncated: output reached {GREP_MAX_OUTPUT_BYTES} bytes and more may exist. \
             Narrow the search with path, glob or type, or use output_mode files_with_matches.]"
        )),
    }
    text
}

/// Collects the results of searching one file. They stay here until the file
/// is known not to be binary.
struct FileSink<'a> {
    mode: Mode,
    rel: &'a str,
    /// Results the whole search may still take before `limit`.
    budget: usize,
    /// Output lines for this file (content mode).
    lines: Vec<String>,
    /// Context lines waiting for the match they precede. If the limit stops
    /// the search first, they belong to a match that is not shown.
    before: Vec<String>,
    /// A break between context groups, written once the next match is kept.
    break_pending: bool,
    /// Matching lines found (all modes).
    found: usize,
    /// Content lines taken against the limit.
    entries: usize,
    hit_limit: bool,
    /// Bytes of output the whole search may still take.
    byte_budget: usize,
    /// Bytes of `lines` so far, counting a line break after each.
    bytes: usize,
    /// Output is not empty before this file, so a match that overflows the
    /// budget may be dropped. The first match of a search is always kept.
    has_prior_output: bool,
    hit_bytes: bool,
    binary: bool,
}

impl<'a> FileSink<'a> {
    fn new(params: &Params, rel: &'a str, taken: usize, prior_bytes: usize) -> Self {
        Self {
            mode: params.mode,
            rel,
            budget: params.limit.saturating_sub(taken),
            lines: Vec::new(),
            before: Vec::new(),
            break_pending: false,
            found: 0,
            entries: 0,
            hit_limit: false,
            byte_budget: GREP_MAX_OUTPUT_BYTES.saturating_sub(prior_bytes),
            bytes: 0,
            has_prior_output: prior_bytes > 0,
            hit_bytes: false,
            binary: false,
        }
    }

    /// Whether `extra` more bytes fit in the output budget. Records the
    /// overflow when they do not.
    fn fits(&mut self, extra: usize) -> bool {
        let keeps_something = self.has_prior_output || !self.lines.is_empty();
        if keeps_something && self.bytes + extra > self.byte_budget {
            self.hit_bytes = true;
            return false;
        }
        true
    }

    fn format(&self, sep: char, number: Option<u64>, bytes: &[u8]) -> String {
        let number = number.map(|n| n.to_string()).unwrap_or_default();
        format!("{}{sep}{number}{sep}{}", self.rel, clip(bytes))
    }
}

impl Sink for FileSink<'_> {
    type Error = io::Error;

    fn matched(&mut self, _searcher: &Searcher, mat: &SinkMatch<'_>) -> Result<bool, io::Error> {
        match self.mode {
            Mode::FilesWithMatches => {
                self.found = 1;
                Ok(false)
            }
            Mode::Count => {
                self.found += mat.lines().count();
                Ok(true)
            }
            Mode::Content => {
                let first = mat.line_number();
                for (offset, line) in mat.lines().enumerate() {
                    if self.entries >= self.budget {
                        self.before.clear();
                        self.hit_limit = true;
                        return Ok(false);
                    }
                    let number = first.map(|n| n + offset as u64);
                    let formatted = self.format(':', number, line);
                    let extra = formatted.len()
                        + 1
                        + self.before.iter().map(|l| l.len() + 1).sum::<usize>()
                        + if self.break_pending { 3 } else { 0 };
                    if !self.fits(extra) {
                        self.before.clear();
                        return Ok(false);
                    }
                    if self.break_pending {
                        self.lines.push("--".to_string());
                        self.break_pending = false;
                    }
                    let kept = std::mem::take(&mut self.before);
                    self.lines.extend(kept);
                    self.lines.push(formatted);
                    self.bytes += extra;
                    self.entries += 1;
                    self.found += 1;
                }
                Ok(true)
            }
        }
    }

    fn context(&mut self, _searcher: &Searcher, ctx: &SinkContext<'_>) -> Result<bool, io::Error> {
        let line = self.format('-', ctx.line_number(), ctx.bytes());
        match ctx.kind() {
            SinkContextKind::Before => self.before.push(line),
            _ => {
                if !self.fits(line.len() + 1) {
                    return Ok(false);
                }
                self.bytes += line.len() + 1;
                self.lines.push(line);
            }
        }
        Ok(true)
    }

    fn context_break(&mut self, _searcher: &Searcher) -> Result<bool, io::Error> {
        if !self.lines.is_empty() {
            self.break_pending = true;
        }
        Ok(true)
    }

    fn finish(&mut self, _searcher: &Searcher, finish: &SinkFinish) -> Result<(), io::Error> {
        self.binary = finish.binary_byte_offset().is_some();
        Ok(())
    }
}

/// One line of output text: no line terminator, lossy UTF-8, and cut to
/// `GREP_MAX_LINE_CHARS`.
fn clip(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim_end_matches(['\n', '\r']);
    match text.char_indices().nth(GREP_MAX_LINE_CHARS) {
        None => text.to_string(),
        Some((cut, _)) => {
            let hidden = text[cut..].chars().count();
            format!("{} [line cut, {hidden} more characters]", &text[..cut])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    struct Tree {
        dir: tempfile::TempDir,
    }

    impl Tree {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().expect("tempdir"),
            }
        }

        fn write(&self, rel: &str, contents: impl AsRef<[u8]>) -> PathBuf {
            let path = self.dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).expect("mkdir");
            fs::write(&path, contents).expect("write");
            path
        }

        async fn grep(&self, args: serde_json::Value) -> String {
            GrepTool::new()
                .run(args, &ToolContext::new(self.dir.path()))
                .await
                .into_result()
                .expect("grep succeeds")
        }

        async fn grep_err(&self, args: serde_json::Value) -> String {
            GrepTool::new()
                .run(args, &ToolContext::new(self.dir.path()))
                .await
                .into_result()
                .expect_err("grep fails")
                .to_string()
        }
    }

    fn lines(text: &str) -> Vec<&str> {
        text.lines().collect()
    }

    #[tokio::test]
    async fn lists_files_with_matches_in_path_order() {
        let t = Tree::new();
        t.write("b.txt", "needle\n");
        t.write("a.txt", "needle\nneedle\n");
        t.write("sub/c.txt", "needle\n");
        t.write("other.txt", "haystack\n");
        let out = t.grep(json!({"pattern": "needle"})).await;
        assert_eq!(lines(&out), ["a.txt", "b.txt", "sub/c.txt"]);
    }

    #[tokio::test]
    async fn no_match_says_so() {
        let t = Tree::new();
        t.write("a.txt", "hay\n");
        assert_eq!(
            t.grep(json!({"pattern": "needle"})).await,
            "No matches found."
        );
    }

    #[tokio::test]
    async fn respects_gitignore_outside_a_git_repository() {
        let t = Tree::new();
        t.write(".gitignore", "ignored.txt\nbuild/\n");
        t.write("kept.txt", "needle\n");
        t.write("ignored.txt", "needle\n");
        t.write("build/out.txt", "needle\n");
        let out = t.grep(json!({"pattern": "needle"})).await;
        assert_eq!(lines(&out), ["kept.txt"]);
    }

    #[tokio::test]
    async fn respects_nested_gitignore() {
        let t = Tree::new();
        t.write("pkg/.gitignore", "gen.txt\n");
        t.write("pkg/gen.txt", "needle\n");
        t.write("pkg/real.txt", "needle\n");
        t.write("gen.txt", "needle\n");
        let out = t.grep(json!({"pattern": "needle"})).await;
        assert_eq!(lines(&out), ["gen.txt", "pkg/real.txt"]);
    }

    #[tokio::test]
    async fn searches_hidden_files_but_not_dot_git() {
        let t = Tree::new();
        t.write(".github/ci.yml", "needle\n");
        t.write(".git/config", "needle\n");
        let out = t.grep(json!({"pattern": "needle"})).await;
        assert_eq!(lines(&out), [".github/ci.yml"]);
    }

    #[tokio::test]
    async fn skips_binary_files() {
        let t = Tree::new();
        t.write("text.txt", "needle\n");
        t.write("blob.bin", b"needle\0\x01\x02 more needle\n");
        let out = t.grep(json!({"pattern": "needle"})).await;
        assert_eq!(lines(&out), ["text.txt"]);
        let out = t
            .grep(json!({"pattern": "needle", "output_mode": "content"}))
            .await;
        assert_eq!(lines(&out), ["text.txt:1:needle"]);
    }

    #[tokio::test]
    async fn skips_a_file_that_turns_binary_after_its_first_match() {
        // The NUL sits past the searcher's first buffer, so only a search
        // that reads the whole file sees it. Content and count mode do;
        // files_with_matches stops at the first match, like ripgrep.
        let t = Tree::new();
        let mut late = b"needle\n".to_vec();
        late.extend(vec![b'x'; 200_000]);
        late.extend(b"\nneedle\0\n");
        t.write("late.bin", late);
        t.write("text.txt", "needle\n");
        for mode in ["content", "count"] {
            let out = t
                .grep(json!({"pattern": "needle", "output_mode": mode}))
                .await;
            assert!(out.starts_with("text.txt:"), "{mode}: {out}");
            assert!(!out.contains("late.bin"), "{mode}: {out}");
        }
    }

    #[tokio::test]
    async fn content_mode_shows_numbered_lines() {
        let t = Tree::new();
        t.write("a.rs", "fn one() {}\nlet x = 1;\nfn two() {}\n");
        let out = t
            .grep(json!({"pattern": "^fn ", "output_mode": "content"}))
            .await;
        assert_eq!(lines(&out), ["a.rs:1:fn one() {}", "a.rs:3:fn two() {}"]);
    }

    #[tokio::test]
    async fn context_lines_surround_matches_with_group_breaks() {
        let t = Tree::new();
        t.write("a.txt", "1\n2\nmatch A\n4\n5\n6\n7\nmatch B\n9\n");
        t.write("b.txt", "x\nmatch C\ny\n");
        let out = t
            .grep(json!({"pattern": "match", "output_mode": "content", "context": 1}))
            .await;
        assert_eq!(
            lines(&out),
            [
                "a.txt-2-2",
                "a.txt:3:match A",
                "a.txt-4-4",
                "--",
                "a.txt-7-7",
                "a.txt:8:match B",
                "a.txt-9-9",
                "--",
                "b.txt-1-x",
                "b.txt:2:match C",
                "b.txt-3-y",
            ]
        );
    }

    #[tokio::test]
    async fn adjacent_context_groups_merge_without_a_break() {
        let t = Tree::new();
        t.write("a.txt", "match 1\nmid\nmatch 2\n");
        let out = t
            .grep(json!({"pattern": "match", "output_mode": "content", "context": 1}))
            .await;
        assert_eq!(
            lines(&out),
            ["a.txt:1:match 1", "a.txt-2-mid", "a.txt:3:match 2"]
        );
    }

    #[tokio::test]
    async fn count_mode_counts_matching_lines_per_file() {
        let t = Tree::new();
        t.write("a.txt", "foo\nbar\nfoo foo\n");
        t.write("b.txt", "foo\n");
        t.write("c.txt", "bar\n");
        let out = t
            .grep(json!({"pattern": "foo", "output_mode": "count"}))
            .await;
        assert_eq!(lines(&out), ["a.txt:2", "b.txt:1"]);
    }

    #[tokio::test]
    async fn case_insensitive_flag() {
        let t = Tree::new();
        t.write("a.txt", "Needle\n");
        assert_eq!(
            t.grep(json!({"pattern": "needle"})).await,
            "No matches found."
        );
        assert_eq!(
            t.grep(json!({"pattern": "needle", "case_insensitive": true}))
                .await,
            "a.txt"
        );
    }

    #[tokio::test]
    async fn multiline_matches_across_lines() {
        let t = Tree::new();
        t.write("a.rs", "struct S {\n    a: u8,\n    b: u8,\n}\nstruct T;\n");
        let out = t
            .grep(json!({
                "pattern": "struct S \\{.*?\\}",
                "output_mode": "content",
                "multiline": true
            }))
            .await;
        assert_eq!(
            lines(&out),
            [
                "a.rs:1:struct S {",
                "a.rs:2:    a: u8,",
                "a.rs:3:    b: u8,",
                "a.rs:4:}"
            ]
        );
    }

    #[tokio::test]
    async fn pattern_with_a_newline_needs_multiline() {
        let t = Tree::new();
        t.write("a.txt", "one\ntwo\n");
        let err = t.grep_err(json!({"pattern": "one\\ntwo"})).await;
        assert!(err.contains("multiline"), "{err}");
        let out = t
            .grep(json!({"pattern": "one\\ntwo", "multiline": true}))
            .await;
        assert_eq!(out, "a.txt");
    }

    #[tokio::test]
    async fn invalid_regex_is_an_error() {
        let t = Tree::new();
        t.write("a.txt", "x\n");
        let err = t.grep_err(json!({"pattern": "a("})).await;
        assert!(err.contains("invalid pattern"), "{err}");
    }

    #[tokio::test]
    async fn glob_filter_limits_files_searched() {
        let t = Tree::new();
        t.write("a.rs", "needle\n");
        t.write("src/b.rs", "needle\n");
        t.write("src/c.ts", "needle\n");
        let out = t.grep(json!({"pattern": "needle", "glob": "*.rs"})).await;
        assert_eq!(lines(&out), ["a.rs", "src/b.rs"]);
        let out = t
            .grep(json!({"pattern": "needle", "glob": "src/**/*.ts"}))
            .await;
        assert_eq!(lines(&out), ["src/c.ts"]);
        let out = t.grep(json!({"pattern": "needle", "glob": "!*.rs"})).await;
        assert_eq!(lines(&out), ["src/c.ts"]);
    }

    #[tokio::test]
    async fn glob_and_type_filters_never_bring_back_ignored_files() {
        let t = Tree::new();
        t.write(".gitignore", "target/\n");
        t.write("src/a.rs", "needle\n");
        t.write("target/gen.rs", "needle\n");
        for filter in [
            json!({"glob": "*.rs"}),
            json!({"glob": "**/*.rs"}),
            json!({"type": "rust"}),
        ] {
            let mut args = json!({"pattern": "needle"});
            args.as_object_mut()
                .unwrap()
                .extend(filter.as_object().unwrap().clone());
            let out = t.grep(args).await;
            assert_eq!(lines(&out), ["src/a.rs"], "{filter}");
        }
    }

    #[tokio::test]
    async fn type_filter_limits_files_searched() {
        let t = Tree::new();
        t.write("a.rs", "needle\n");
        t.write("b.py", "needle\n");
        let out = t.grep(json!({"pattern": "needle", "type": "rust"})).await;
        assert_eq!(lines(&out), ["a.rs"]);
        let err = t
            .grep_err(json!({"pattern": "needle", "type": "nosuchtype"}))
            .await;
        assert!(err.contains("file type"), "{err}");
    }

    #[tokio::test]
    async fn path_scopes_the_search_and_results_stay_relative_to_cwd() {
        let t = Tree::new();
        t.write("a.txt", "needle\n");
        t.write("sub/b.txt", "needle\n");
        let out = t.grep(json!({"pattern": "needle", "path": "sub"})).await;
        assert_eq!(lines(&out), ["sub/b.txt"]);
        let out = t
            .grep(json!({"pattern": "needle", "path": "sub/b.txt", "output_mode": "content"}))
            .await;
        assert_eq!(lines(&out), ["sub/b.txt:1:needle"]);
    }

    #[tokio::test]
    async fn path_outside_the_working_directory_is_rejected() {
        let t = Tree::new();
        let outside = tempfile::tempdir().expect("tempdir");
        fs::write(outside.path().join("x.txt"), "needle\n").unwrap();
        let err = t
            .grep_err(json!({"pattern": "needle", "path": outside.path().to_str().unwrap()}))
            .await;
        assert!(err.contains("outside the workspace"), "{err}");
        let err = t
            .grep_err(json!({"pattern": "needle", "path": "../"}))
            .await;
        assert!(err.contains("outside the workspace"), "{err}");
    }

    #[tokio::test]
    async fn limit_truncates_files_with_a_note() {
        let t = Tree::new();
        for name in ["a", "b", "c", "d"] {
            t.write(&format!("{name}.txt"), "needle\n");
        }
        let out = t.grep(json!({"pattern": "needle", "limit": 2})).await;
        assert_eq!(lines(&out)[..2], ["a.txt", "b.txt"]);
        assert!(
            out.contains("[truncated: stopped at the limit of 2 results"),
            "{out}"
        );
        assert!(!out.contains("c.txt"));
    }

    #[tokio::test]
    async fn limit_equal_to_the_result_count_is_not_truncated() {
        let t = Tree::new();
        t.write("a.txt", "needle\n");
        t.write("b.txt", "needle\n");
        let out = t.grep(json!({"pattern": "needle", "limit": 2})).await;
        assert_eq!(lines(&out), ["a.txt", "b.txt"]);
    }

    #[tokio::test]
    async fn limit_truncates_content_lines_across_files() {
        let t = Tree::new();
        t.write("a.txt", "needle 1\nneedle 2\nneedle 3\n");
        t.write("b.txt", "needle 4\n");
        let out = t
            .grep(json!({"pattern": "needle", "output_mode": "content", "limit": 2}))
            .await;
        assert!(
            out.starts_with("a.txt:1:needle 1\na.txt:2:needle 2\n\n[truncated"),
            "{out}"
        );
        assert!(!out.contains("needle 3"));
        assert!(!out.contains("b.txt"));
    }

    #[tokio::test]
    async fn truncation_drops_context_of_the_match_that_is_not_shown() {
        let t = Tree::new();
        t.write("a.txt", "needle 1\nafter\nbefore\nneedle 2\n");
        let out = t
            .grep(json!({
                "pattern": "needle",
                "output_mode": "content",
                "context": 1,
                "limit": 1
            }))
            .await;
        assert!(
            out.starts_with("a.txt:1:needle 1\na.txt-2-after\n\n[truncated"),
            "{out}"
        );
        assert!(!out.contains("before"));
        assert!(!out.contains("--\n"));
    }

    #[tokio::test]
    async fn limit_truncates_count_rows() {
        let t = Tree::new();
        t.write("a.txt", "x\n");
        t.write("b.txt", "x\n");
        t.write("c.txt", "x\n");
        let out = t
            .grep(json!({"pattern": "x", "output_mode": "count", "limit": 2}))
            .await;
        assert!(out.starts_with("a.txt:1\nb.txt:1\n\n[truncated"), "{out}");
    }

    #[tokio::test]
    async fn long_lines_are_cut() {
        let t = Tree::new();
        t.write("min.js", format!("needle{}\n", "x".repeat(2000)));
        let out = t
            .grep(json!({"pattern": "needle", "output_mode": "content"}))
            .await;
        assert!(out.len() < 700, "{} bytes", out.len());
        assert!(out.contains("[line cut, "), "{out}");
    }

    #[tokio::test]
    async fn output_byte_cap_truncates_with_a_note() {
        let t = Tree::new();
        let line = format!("needle {}\n", "y".repeat(400));
        t.write("big.txt", line.repeat(400));
        t.write("later.txt", "needle\n");
        let out = t
            .grep(json!({"pattern": "needle", "output_mode": "content", "limit": 5000}))
            .await;
        assert!(out.contains("[truncated: output reached"), "{out}");
        assert!(!out.contains("later.txt"));
    }

    #[tokio::test]
    async fn one_large_file_is_cut_at_the_end_below_the_transcript_cap() {
        // Every match lives in one file, with context: the budget has to hold
        // inside the file, not only between files.
        let t = Tree::new();
        let body: String = (0..3000)
            .map(|i| {
                format!(
                    "needle {i} {}\ncontext line {}\n",
                    "z".repeat(60),
                    "c".repeat(60)
                )
            })
            .collect();
        t.write("big.txt", body);
        let out = t
            .grep(json!({
                "pattern": "needle", "output_mode": "content",
                "context": 3, "limit": 5000,
            }))
            .await;
        // The default transcript cap is 30,000 chars; grep stays under it so
        // the cap never cuts the middle of the list.
        assert!(out.len() < 30_000, "{} bytes", out.len());
        assert!(out.contains("[truncated: output reached"), "{out}");
        let (body, note) = out.split_once("\n\n[truncated").expect("note at the end");
        assert!(note.ends_with(']'), "{note}");
        assert!(body.starts_with("big.txt:"), "{body}");
        // Whole lines only: the last one is a complete match or context row.
        let last = body.lines().last().unwrap();
        assert!(
            last.ends_with(&"z".repeat(60)) || last.ends_with(&"c".repeat(60)),
            "cut mid-line: {last}"
        );
    }

    #[tokio::test]
    async fn non_utf8_text_is_searched_and_shown_lossy() {
        let t = Tree::new();
        t.write("latin.txt", b"caf\xe9 needle\n");
        let out = t
            .grep(json!({"pattern": "needle", "output_mode": "content"}))
            .await;
        assert_eq!(out, "latin.txt:1:caf\u{fffd} needle");
    }

    #[tokio::test]
    async fn rejects_bad_arguments() {
        let t = Tree::new();
        assert!(t.grep_err(json!({})).await.contains("pattern"));
        assert!(t.grep_err(json!({"pattern": ""})).await.contains("empty"));
        assert!(
            t.grep_err(json!({"pattern": "x", "output_mode": "bogus"}))
                .await
                .contains("output_mode")
        );
        assert!(
            t.grep_err(json!({"pattern": "x", "limit": 0}))
                .await
                .contains("limit")
        );
        assert!(
            t.grep_err(json!({"pattern": "x", "context": -1}))
                .await
                .contains("context")
        );
    }

    #[test]
    fn descriptor_is_a_read_tool_with_an_optional_path() {
        let tool = GrepTool::new();
        let d = tool.descriptor();
        assert_eq!(d.name, "grep");
        assert!(matches!(d.category, ToolCategory::Read));
        assert_eq!(d.input_schema["required"], json!(["pattern"]));
    }

    fn denying(dir: &std::path::Path, globs: &[&str]) -> ToolContext {
        let globs: Vec<String> = globs.iter().map(|g| g.to_string()).collect();
        let mut ctx = ToolContext::new(dir);
        ctx.state
            .insert(std::sync::Arc::new(crate::permissions::ReadDeny::new(
                &globs,
            )));
        ctx
    }

    // A search from a directory that holds credentials (the home directory)
    // skips them and says so.
    #[tokio::test]
    async fn a_walk_skips_denied_paths_and_counts_them() {
        let t = Tree::new();
        t.write(".env", "aws_secret=1\n");
        t.write(".ssh/id_ed25519", "PRIVATE KEY\n");
        t.write("src/main.rs", "PRIVATE KEY in a test\n");
        let base = fs::canonicalize(t.dir.path()).unwrap();
        let ctx = denying(&base, &["**/.env", &format!("{}/.ssh/**", base.display())]);
        let out = GrepTool::new()
            .run(json!({"pattern": "PRIVATE KEY|aws_secret"}), &ctx)
            .await
            .into_result()
            .unwrap();
        assert!(out.starts_with("src/main.rs"), "{out}");
        assert!(
            !out.contains(".env") && !out.contains("id_ed25519"),
            "{out}"
        );
        assert!(out.contains("[2 paths skipped by read_deny."), "{out}");
        // Content mode keeps the secret lines out too.
        let out = GrepTool::new()
            .run(
                json!({"pattern": "aws_secret", "output_mode": "content"}),
                &ctx,
            )
            .await
            .into_result()
            .unwrap();
        assert!(!out.contains("aws_secret=1"), "{out}");
        assert!(out.starts_with("No matches found."), "{out}");
        assert!(out.contains("skipped by read_deny"), "{out}");
    }
}
