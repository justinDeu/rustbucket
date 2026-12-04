use crate::file_support::{
    diff_files, digest, display_payload, marker_text, normalize_path_alias, path_arg,
};
use crate::limits::MAX_EDIT_FILE_BYTES;
use crate::{
    Concurrency, PermissionParamSpec, ReadRecord, Tool, ToolCategory, ToolContext, ToolDescriptor,
    ToolOutput, ToolPermissionSpec, scope,
};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use serde_json::{Value, json};
use similar::TextDiff;
use std::path::Path;
use std::time::{Duration, Instant};

pub struct EditFileTool {
    descriptor: ToolDescriptor,
}

impl EditFileTool {
    pub fn new() -> Self {
        let descriptor = ToolDescriptor {
            name: "edit_file".to_string(),
            description: "Replace exact text in an existing file. Read the file first and copy \
                old_string from it. old_string must occur once unless replace_all is set. \
                `edits` applies several replacements in order, all or none. An empty \
                old_string fills an empty file."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string"
                    },
                    "old_string": {
                        "type": "string"
                    },
                    "new_string": {
                        "type": "string"
                    },
                    "replace_all": {
                        "type": "boolean"
                    },
                    "edits": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_string": { "type": "string" },
                                "new_string": { "type": "string" },
                                "replace_all": { "type": "boolean" }
                            },
                            "required": ["old_string", "new_string"]
                        }
                    }
                },
                "required": ["path"]
            }),
            category: ToolCategory::Write,
            permission: ToolPermissionSpec {
                category: ToolCategory::Write,
                params: vec![PermissionParamSpec::Path {
                    name: "path".to_string(),
                    access: "write".to_string(),
                }],
            },
            concurrency: Concurrency::Exclusive,
        };
        Self { descriptor }
    }
}

/// One replacement of a call.
struct Edit<'a> {
    old_string: &'a str,
    new_string: &'a str,
    replace_all: bool,
}

/// Parsed and validated edit_file arguments. Used by both `run` (write
/// path) and `preview` (read-only path) so the two can't drift.
struct EditArgs<'a> {
    path: &'a str,
    edits: Vec<Edit<'a>>,
    /// The call used `edits`, so messages name the edit they are about.
    multi: bool,
}

/// What `edit_file` says when an edit cannot apply.
struct EditError {
    message: String,
    /// The text was not found or not unique. If the file also changed since
    /// the model read it, that is the likelier cause and the message says so.
    mismatch: bool,
}

impl EditError {
    fn invalid(message: String) -> Self {
        Self {
            message,
            mismatch: false,
        }
    }

    fn mismatch(message: String) -> Self {
        Self {
            message,
            mismatch: true,
        }
    }
}

fn string_field<'a>(object: &'a Value, key: &str, whose: &str) -> Result<&'a str> {
    object
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("{whose} requires {{\"{key}\": \"...\"}}"))
}

fn parse_args(args: &Value) -> Result<EditArgs<'_>> {
    let path =
        path_arg(args).ok_or_else(|| anyhow!("edit_file tool requires {{\"path\": \"...\"}}"))?;

    // A model may send `"edits": null` beside the single-edit fields.
    let given = |key: &str| args.get(key).is_some_and(|value| !value.is_null());
    let Some(list) = args.get("edits").filter(|value| !value.is_null()) else {
        let edit = parse_edit(args, "edit_file tool", "")?;
        return Ok(EditArgs {
            path,
            edits: vec![edit],
            multi: false,
        });
    };
    if given("old_string") || given("new_string") {
        return Err(anyhow!(
            "pass either edits or old_string and new_string, not both"
        ));
    }
    let list = list
        .as_array()
        .ok_or_else(|| anyhow!("edits must be a list of {{old_string, new_string}} objects"))?;
    if list.is_empty() {
        return Err(anyhow!("edits is empty; pass at least one edit"));
    }
    let edits = list
        .iter()
        .enumerate()
        .map(|(index, item)| {
            parse_edit(
                item,
                &format!("edits[{index}]"),
                &format!("edits[{index}]: "),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(EditArgs {
        path,
        edits,
        multi: true,
    })
}

/// One edit from `object`. `whose` names it in a missing-field message and
/// `prefix` leads the no-op message.
fn parse_edit<'a>(object: &'a Value, whose: &str, prefix: &str) -> Result<Edit<'a>> {
    let old_string = string_field(object, "old_string", whose)?;
    let new_string = string_field(object, "new_string", whose)?;
    let replace_all = object
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // An empty old_string is no longer rejected outright: it is the
    // natural way to populate a file that exists but is empty (e.g. a
    // freshly created/truncated file the model has already read). The
    // empty/empty case still trips the no-op check below; an empty
    // old_string against a *non-empty* file is rejected in
    // apply_edits, where the file contents are available to judge.
    if old_string == new_string {
        return Err(anyhow!(
            "{prefix}old_string and new_string are identical (no-op)"
        ));
    }
    Ok(Edit {
        old_string,
        new_string,
        replace_all,
    })
}

/// The file after every edit, and how many places each one replaced.
struct Applied {
    updated: String,
    replaced: Vec<usize>,
}

/// Apply the edits in order, each to the result of the one before. Nothing
/// touches the disk: a failing edit returns its error and the caller has
/// written nothing.
fn apply_edits(
    original: &str,
    args: &EditArgs<'_>,
    shown_path: &Path,
) -> std::result::Result<Applied, EditError> {
    let mut text = original.to_string();
    let mut replaced = Vec::with_capacity(args.edits.len());
    for (index, edit) in args.edits.iter().enumerate() {
        let prefix = if args.multi {
            format!("edits[{index}]: ")
        } else {
            String::new()
        };

        // Empty old_string means "insert into an empty file". An empty
        // pattern matches at every byte boundary, so it is only well-defined
        // when the file has no content; against a non-empty file the intended
        // insertion point is ambiguous, so reject it with a clear pointer.
        if edit.old_string.is_empty() {
            if !text.is_empty() {
                return Err(EditError::invalid(format!(
                    "{prefix}old_string is empty but {} is not; an empty old_string only \
                     inserts into an empty file. Pass the exact text to replace, or use \
                     write_file.",
                    shown_path.display()
                )));
            }
            text = edit.new_string.to_string();
            replaced.push(0);
            continue;
        }

        let count = text.matches(edit.old_string).count();
        if count == 0 {
            let hint = match closest_line(&text, edit.old_string) {
                // The text is the file after the earlier edits, so the line
                // number matches the file on disk only for the first edit.
                Some((line, content)) if index > 0 => format!(
                    " The closest line is {line} once the earlier edits are applied: {content}"
                ),
                Some((line, content)) => format!(" The closest line is {line}: {content}"),
                None => String::new(),
            };
            return Err(EditError::mismatch(format!(
                "{prefix}old_string not found in {}.{hint}",
                shown_path.display()
            )));
        }
        if count > 1 && !edit.replace_all {
            return Err(EditError::mismatch(format!(
                "{prefix}old_string matched {count} places in {}; include more surrounding \
                 context to make it unique, or pass replace_all=true",
                shown_path.display()
            )));
        }
        if !edit.replace_all && matches_again_inside_first(&text, edit.old_string) {
            return Err(EditError::mismatch(format!(
                "{prefix}old_string matches overlapping places in {}; include more \
                 surrounding context to make it unique, or pass replace_all=true",
                shown_path.display()
            )));
        }
        text = if edit.replace_all {
            text.replace(edit.old_string, edit.new_string)
        } else {
            text.replacen(edit.old_string, edit.new_string, 1)
        };
        replaced.push(if edit.replace_all { count } else { 1 });
    }
    Ok(Applied {
        updated: text,
        replaced,
    })
}

/// Whether `needle`, which `text` holds, matches again at a place that
/// overlaps its first match, as "aa" does in "aaa". Counting matches does not
/// see this, because it takes them one after another and never looks inside
/// the last one. An edit of such text cannot say which place it means.
fn matches_again_inside_first(text: &str, needle: &str) -> bool {
    let Some(first) = text.find(needle) else {
        return false;
    };
    let step = text[first..].chars().next().map_or(1, char::len_utf8);
    text[first + step..].contains(needle)
}

/// How long the search for a near match may run. A file of a million lines
/// gets a partial answer rather than a slow error.
const CLOSEST_LINE_BUDGET: Duration = Duration::from_millis(50);

/// The line of `haystack` most like the first line of `needle`, as its
/// 1-based number and its trimmed text. `None` when nothing is close.
fn closest_line(haystack: &str, needle: &str) -> Option<(usize, String)> {
    let target = needle
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let target: String = target.chars().take(300).collect();
    let target_len = target.chars().count();
    let started = Instant::now();
    let mut best: Option<(f32, usize, &str)> = None;
    for (index, line) in haystack.lines().enumerate() {
        if index % 64 == 0 && started.elapsed() > CLOSEST_LINE_BUDGET {
            break;
        }
        let line = line.trim();
        let len = line.chars().count();
        if len == 0 || len * 2 < target_len || len > target_len * 2 + 40 {
            continue;
        }
        let candidate: String = line.chars().take(300).collect();
        let ratio = TextDiff::from_chars(target.as_str(), candidate.as_str()).ratio();
        if best.is_none_or(|(top, _, _)| ratio > top) {
            best = Some((ratio, index + 1, line));
        }
    }
    let (ratio, line, text) = best?;
    if ratio < 0.6 {
        return None;
    }
    let shown: String = text.chars().take(160).collect();
    Some((line, shown))
}

/// What running `args` would change in the file at `canonical`, as the diff
/// text a call's preview carries. `None` when the call would fail.
fn preview_of(args: &Value, canonical: &Path) -> Option<String> {
    proposal_of(args, canonical).map(|(text, _)| text)
}

fn proposal_of(args: &Value, canonical: &Path) -> Option<(String, [u8; 32])> {
    let parsed = parse_args(args).ok()?;
    let meta = std::fs::metadata(canonical).ok()?;
    if meta.len() > MAX_EDIT_FILE_BYTES {
        return None;
    }
    let original = std::fs::read_to_string(canonical).ok()?;
    let applied = apply_edits(&original, &parsed, canonical).ok()?;
    let diff = diff_files(
        &canonical.display().to_string(),
        &original,
        &applied.updated,
    );
    Some((marker_text(&diff), digest(original.as_bytes())))
}

/// Per-session, per-call revision guards for edits shown on independent cards.
/// Neither another call nor a user's replacement arguments can reuse a guard.
#[derive(Default)]
pub struct ApprovalEdits(std::sync::Mutex<std::collections::HashMap<String, ApprovalEdit>>);

struct ApprovalEdit {
    path: std::path::PathBuf,
    args: Value,
    digest: [u8; 32],
}

/// Prepare the complete diff within the already authorized workspace scope,
/// and retain the exact source revision for validation by execution.
pub fn prepare_approval(
    args: &Value,
    ctx: &ToolContext,
) -> Option<rb_schema::approval::ApprovalPreview> {
    let guards = ctx.state.get::<ApprovalEdits>()?;
    let mut guards = guards.0.lock().ok()?;
    guards.remove(&ctx.tool_use_id);
    let parsed = parse_args(args).ok()?;
    let canonical = scope::resolve_existing(parsed.path, &ctx.cwd, ctx.roots.write_roots()).ok()?;
    let (text, digest) = proposal_of(args, &canonical)?;
    let revision = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    guards.insert(
        ctx.tool_use_id.clone(),
        ApprovalEdit {
            path: canonical,
            args: args.clone(),
            digest,
        },
    );
    Some(rb_schema::approval::ApprovalPreview {
        tool_use_id: ctx.tool_use_id.clone(),
        args: args.clone(),
        text,
        revision: Some(revision),
    })
}

/// Read-only preview of what `run(args, ctx)` would produce, suitable for
/// rendering in the transcript before the user approves the edit.
///
/// Returns `None` for any failure mode: invalid args, missing file, path
/// outside the workspace, file too large, no match, ambiguous match. The
/// approval flow does not need to surface those errors here; the real
/// `run()` call will produce a precise error if approval is granted.
/// Side-effect-free: only reads the file off disk.
pub fn preview_edit(args: &Value, ctx: &ToolContext) -> Option<String> {
    let parsed = parse_args(args).ok()?;
    let canonical = scope::resolve_existing(parsed.path, &ctx.cwd, ctx.roots.write_roots()).ok()?;
    preview_of(args, &canonical)
}

#[cfg(test)]
thread_local! {
    /// Test-only seam. A closure stashed here is invoked exactly once,
    /// in the window between the first stat and the content read,
    /// to simulate an external write racing the edit (TOCTOU). Used by
    /// `external_write_between_check_and_read_rejected`.
    static MIDREAD_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Fire and clear the mid-read test hook, if one is installed.
#[cfg(test)]
fn fire_midread_hook() {
    MIDREAD_HOOK.with(|h| {
        if let Some(f) = h.borrow_mut().take() {
            f();
        }
    });
}

impl Default for EditFileTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for EditFileTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn run(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        self.execute(args, ctx)
            .await
            .unwrap_or_else(|e| ToolOutput::error(e.to_string()))
    }

    fn normalize_input(&self, input: &mut Value) {
        normalize_path_alias(input);
    }

    fn preview(&self, args: &Value, cwd: &Path) -> Option<String> {
        self.preview_with_context(args, &ToolContext::new(cwd))
    }

    fn preview_with_context(&self, args: &Value, ctx: &ToolContext) -> Option<String> {
        preview_edit(args, ctx)
    }
}

impl EditFileTool {
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let read_cache = ctx.state.read_cache();
        use std::io::Read as _;

        let parsed = parse_args(&args)?;

        // An isolated child never writes into its parent's real workspace,
        // even where a root would allow it: the gate refuses the call first,
        // and this holds the line when it is not in the path.
        if let Some(reason) = ctx.roots.write_refusal_for(parsed.path, &ctx.cwd) {
            return Err(anyhow!(reason));
        }

        // edit_file only works on existing files: the resolver rejects
        // non-existent paths.
        let canonical = scope::resolve_existing(parsed.path, &ctx.cwd, ctx.roots.write_roots())?;
        let record = read_cache.lock().await.get(&canonical).copied();

        // Open the file once and drive the size check and the content read
        // off this single fd. Stat'ing a path and then reading it as a
        // separate syscall opens a TOCTOU window: an external write landing
        // between the two makes us edit bytes that no check saw. Reading from
        // the opened handle and re-stat'ing it afterwards closes that window.
        let mut file = std::fs::File::open(&canonical)?;
        let meta_before = file.metadata()?;
        if meta_before.len() > MAX_EDIT_FILE_BYTES {
            return Err(anyhow!(
                "file too large: {} bytes (max {})",
                meta_before.len(),
                MAX_EDIT_FILE_BYTES
            ));
        }
        let mtime_before = meta_before
            .modified()
            .map_err(|e| anyhow!("could not read mtime of {}: {}", canonical.display(), e))?;

        // Test seam: simulate an external write landing in the window
        // between the stat and the content read.
        #[cfg(test)]
        fire_midread_hook();

        let mut bytes = Vec::with_capacity(meta_before.len() as usize);
        file.read_to_end(&mut bytes)?;

        // Re-stat the same fd after reading. If the mtime moved, a write
        // raced our read: abort rather than apply the edits to bytes that
        // are part old and part new.
        let mtime_after = file
            .metadata()?
            .modified()
            .map_err(|e| anyhow!("could not read mtime of {}: {}", canonical.display(), e))?;
        if mtime_after != mtime_before {
            return Err(anyhow!(
                "file changed while reading; read it again: {}",
                canonical.display()
            ));
        }

        let before = digest(&bytes);
        if let Some(guards) = ctx.state.get::<ApprovalEdits>() {
            let guard = guards
                .0
                .lock()
                .map_err(|_| anyhow!("edit approval guard unavailable"))?
                .remove(&ctx.tool_use_id);
            if let Some(guard) = guard
                && (guard.path != canonical || guard.args != args || guard.digest != before)
            {
                return Err(anyhow!(
                    "file or arguments changed since the proposed diff was approved; request a new preview and approval"
                ));
            }
        }
        let original = String::from_utf8(bytes)
            .map_err(|_| anyhow!("{} is not valid UTF-8 text", canonical.display()))?;

        // The model read this file and it differs now. A match that is still
        // exact and unique is safe to edit; one that is not is most likely
        // the other change, so the error says to read again.
        let changed = record.is_some_and(|record| record.sha256 != before);
        let applied = match apply_edits(&original, &parsed, &canonical) {
            Ok(applied) => applied,
            Err(e) if changed && e.mismatch => {
                return Err(anyhow!(
                    "file changed since last read; read it again: {} ({})",
                    canonical.display(),
                    e.message
                ));
            }
            Err(e) => return Err(anyhow!(e.message)),
        };

        tokio::fs::write(&canonical, applied.updated.as_bytes()).await?;

        // Refresh the cache so a follow-up edit or write in the same session
        // works without a re-read. A file the model never read stays unread,
        // so write_file still asks for a read. When the file had other changes
        // the model has not seen them, so its record goes too.
        if record.is_some() {
            let mut cache = read_cache.lock().await;
            let mtime = std::fs::metadata(&canonical).and_then(|meta| meta.modified());
            match mtime {
                Ok(mtime) if !changed => {
                    cache.insert(
                        canonical.clone(),
                        ReadRecord::of(mtime, applied.updated.as_bytes()),
                    );
                }
                _ => {
                    cache.remove(&canonical);
                }
            }
        }

        let diff = diff_files(
            &canonical.display().to_string(),
            &original,
            &applied.updated,
        );
        let (added, removed) = diff.counts();
        let total: usize = applied.replaced.iter().sum();
        let counts = format!("+{added} -{removed} lines");
        let mut summary = if original.is_empty() && !applied.updated.is_empty() {
            // An empty file only gets this far with an empty old_string;
            // "replaced 1 occurrence" would read as nonsense.
            format!(
                "wrote {} bytes into empty {}",
                applied.updated.len(),
                canonical.display()
            )
        } else if parsed.multi {
            format!(
                "applied {} edits to {}: replaced {} occurrence{} ({counts})",
                parsed.edits.len(),
                canonical.display(),
                total,
                if total == 1 { "" } else { "s" },
            )
        } else {
            format!(
                "replaced {} occurrence{} in {} ({counts})",
                total,
                if total == 1 { "" } else { "s" },
                canonical.display()
            )
        };
        if changed {
            summary.push_str(
                "\nNote: the file had other changes since you last read it. The edit \
                 applied because its text matched exactly and, unless replace_all was \
                 set, once. Read the file again before relying on the rest of it.",
            );
        }
        let output = ToolOutput::ok(summary);
        Ok(match display_payload(&diff) {
            Some(display) => output.with_display(display),
            None => output,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolState;
    use crate::file_support::DIFF_HEADER_MARKER;
    use crate::read_file::ReadFileTool;
    use crate::test_util::in_session;
    use rb_schema::tool::LineKind;
    use rb_testing::TestDir;
    use serde_json::json;
    use std::path::PathBuf;

    /// A fresh directory and session, with `content` written to `name` and
    /// read by the session when `read` is set.
    async fn fixture(name: &str, content: &str, read: bool) -> (TestDir, PathBuf, ToolState) {
        let cwd = TestDir::new();
        let target = cwd.join(name);
        std::fs::write(&target, content).expect("seed");
        let session = ToolState::for_session();
        if read {
            read_file(&session, &cwd, name).await;
        }
        (cwd, target, session)
    }

    async fn read_file(session: &ToolState, cwd: &Path, path: &str) -> String {
        ReadFileTool::new()
            .run(json!({ "path": path }), &in_session(cwd, session))
            .await
            .into_result()
            .expect("read")
    }

    async fn edit(session: &ToolState, cwd: &Path, args: Value) -> ToolOutput {
        EditFileTool::new()
            .run(args, &in_session(cwd, session))
            .await
    }

    fn contents(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[tokio::test]
    async fn unique_match_succeeds() {
        let (cwd, target, session) = fixture("a.txt", "hello world\n", true).await;
        let out = edit(
            &session,
            &cwd,
            json!({ "path": "a.txt", "old_string": "world", "new_string": "rust" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("replaced 1 occurrence"), "{}", out.text);
        assert!(out.text.contains("+1 -1 lines"), "{}", out.text);
        // The model reads a summary. The diff goes to the UI.
        assert!(!out.text.contains(DIFF_HEADER_MARKER));
        let diff = &out.display.expect("a display payload")["diff"][0];
        assert_eq!(diff["kind"], "modified");
        assert_eq!(diff["hunks"][0]["lines"][0]["text"], "hello world");
        assert_eq!(diff["hunks"][0]["lines"][0]["kind"], "remove");
        assert_eq!(diff["hunks"][0]["lines"][1]["text"], "hello rust");
        assert_eq!(contents(&target), "hello rust\n");
    }

    #[tokio::test]
    async fn three_edits_apply_in_order_each_to_the_result_of_the_one_before() {
        let (cwd, target, session) = fixture("a.txt", "one\ntwo\nthree\nfour\n", true).await;
        let out = edit(
            &session,
            &cwd,
            json!({
                "path": "a.txt",
                "edits": [
                    { "old_string": "one", "new_string": "ONE" },
                    // Only matches because edit 0 ran first.
                    { "old_string": "ONE\ntwo", "new_string": "ONE-TWO" },
                    { "old_string": "four", "new_string": "FOUR" },
                ],
            }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("applied 3 edits"), "{}", out.text);
        assert_eq!(contents(&target), "ONE-TWO\nthree\nFOUR\n");
    }

    #[tokio::test]
    async fn a_failing_edit_leaves_the_file_byte_identical_and_names_it() {
        let original = "fn alpha() {}\nfn beta() {}\nfn gamma() {}\n";
        let (cwd, target, session) = fixture("a.rs", original, true).await;
        let out = edit(
            &session,
            &cwd,
            json!({
                "path": "a.rs",
                "edits": [
                    { "old_string": "alpha", "new_string": "ALPHA" },
                    { "old_string": "fn betta() {}", "new_string": "fn BETA() {}" },
                    { "old_string": "gamma", "new_string": "GAMMA" },
                ],
            }),
        )
        .await;
        assert!(out.is_error);
        assert!(out.text.contains("edits[1]"), "{}", out.text);
        assert!(out.text.contains("not found"), "{}", out.text);
        assert!(
            out.text
                .contains("closest line is 2 once the earlier edits are applied: fn beta() {}"),
            "{}",
            out.text
        );
        assert_eq!(std::fs::read(&target).unwrap(), original.as_bytes());
    }

    #[tokio::test]
    async fn a_later_edit_that_is_ambiguous_fails_the_call() {
        let original = "x = 1\nx = 2\n";
        let (cwd, target, session) = fixture("a.py", original, true).await;
        let out = edit(
            &session,
            &cwd,
            json!({
                "path": "a.py",
                "edits": [
                    { "old_string": "1", "new_string": "10" },
                    { "old_string": "x = ", "new_string": "y = " },
                ],
            }),
        )
        .await;
        assert!(out.is_error);
        assert!(out.text.contains("edits[1]"), "{}", out.text);
        assert!(out.text.contains("matched 2 places"), "{}", out.text);
        assert_eq!(contents(&target), original);
    }

    #[tokio::test]
    async fn replace_all_replaces_every_match() {
        let (cwd, target, session) = fixture("a.txt", "a a a\n", true).await;
        let out = edit(
            &session,
            &cwd,
            json!({ "path": "a.txt", "old_string": "a", "new_string": "b", "replace_all": true }),
        )
        .await;
        assert!(out.text.contains("replaced 3 occurrences"), "{}", out.text);
        assert_eq!(contents(&target), "b b b\n");

        // Inside a list, one edit replaces all and the next replaces one.
        let (cwd, target, session) = fixture("a.txt", "a a\nz\n", true).await;
        let out = edit(
            &session,
            &cwd,
            json!({
                "path": "a.txt",
                "edits": [
                    { "old_string": "a", "new_string": "b", "replace_all": true },
                    { "old_string": "z", "new_string": "y" },
                ],
            }),
        )
        .await;
        assert!(out.text.contains("replaced 3 occurrences"), "{}", out.text);
        assert_eq!(contents(&target), "b b\ny\n");
    }

    #[tokio::test]
    async fn the_display_of_a_multi_edit_has_one_hunk_per_distant_change() {
        let body: String = (1..=30).map(|n| format!("line {n}\n")).collect();
        let (cwd, _target, session) = fixture("a.txt", &body, true).await;
        let out = edit(
            &session,
            &cwd,
            json!({
                "path": "a.txt",
                "edits": [
                    { "old_string": "line 2\n", "new_string": "line two\n" },
                    { "old_string": "line 15\n", "new_string": "line fifteen\n" },
                    { "old_string": "line 29\n", "new_string": "line twenty-nine\n" },
                ],
            }),
        )
        .await;
        let payload = out.display.expect("display");
        let diff: rb_schema::tool::FileDiff =
            serde_json::from_value(payload["diff"][0].clone()).unwrap();
        assert_eq!(diff.hunks.len(), 3);
        assert_eq!(diff.counts(), (3, 3));
        assert!(
            diff.hunks[1]
                .lines
                .iter()
                .any(|l| l.kind == LineKind::Add && l.text == "line fifteen")
        );
    }

    #[tokio::test]
    async fn a_file_changed_since_the_read_refuses_an_edit_whose_text_is_gone() {
        let (cwd, target, session) = fixture("a.txt", "v1\nkeep\n", true).await;
        std::fs::write(&target, "v2-external\nkeep\n").unwrap();
        let out = edit(
            &session,
            &cwd,
            json!({ "path": "a.txt", "old_string": "v1", "new_string": "v3" }),
        )
        .await;
        assert!(out.is_error);
        assert!(
            out.text.contains("file changed since last read"),
            "{}",
            out.text
        );
        assert_eq!(contents(&target), "v2-external\nkeep\n");
    }

    #[tokio::test]
    async fn a_file_changed_since_the_read_refuses_a_match_that_is_no_longer_unique() {
        let (cwd, target, session) = fixture("a.txt", "name = 1\n", true).await;
        std::fs::write(&target, "name = 1\nname = 1\n").unwrap();
        let out = edit(
            &session,
            &cwd,
            json!({ "path": "a.txt", "old_string": "name = 1", "new_string": "name = 2" }),
        )
        .await;
        assert!(out.is_error);
        assert!(
            out.text.contains("file changed since last read"),
            "{}",
            out.text
        );
        assert!(out.text.contains("matched 2 places"), "{}", out.text);
        assert_eq!(contents(&target), "name = 1\nname = 1\n");
    }

    #[tokio::test]
    async fn a_file_changed_elsewhere_still_takes_an_exact_unique_edit_and_says_so() {
        let (cwd, target, session) = fixture("a.txt", "top\nmiddle\n", true).await;
        std::fs::write(&target, "top\nmiddle\nadded by someone else\n").unwrap();
        let out = edit(
            &session,
            &cwd,
            json!({ "path": "a.txt", "old_string": "middle", "new_string": "center" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("other changes"), "{}", out.text);
        assert_eq!(contents(&target), "top\ncenter\nadded by someone else\n");

        // The model has not seen what the other writer added, so a write that
        // replaces the whole file waits for a fresh read.
        let write = crate::write_file::WriteFileTool::new()
            .run(
                json!({ "path": "a.txt", "content": "x" }),
                &in_session(&cwd, &session),
            )
            .await;
        assert!(write.is_error, "{}", write.text);
    }

    #[tokio::test]
    async fn a_touch_without_a_content_change_is_no_change() {
        let (cwd, target, session) = fixture("a.txt", "same\n", true).await;
        std::fs::write(&target, "same\n").unwrap();
        let out = edit(
            &session,
            &cwd,
            json!({ "path": "a.txt", "old_string": "same", "new_string": "other" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(!out.text.contains("other changes"), "{}", out.text);
    }

    #[tokio::test]
    async fn a_file_never_read_takes_an_exact_unique_edit() {
        let (cwd, target, session) = fixture("a.txt", "alpha\nbeta\n", false).await;
        let out = edit(
            &session,
            &cwd,
            json!({ "path": "a.txt", "old_string": "beta", "new_string": "gamma" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(!out.text.contains("other changes"), "{}", out.text);
        assert_eq!(contents(&target), "alpha\ngamma\n");

        let missing = edit(
            &session,
            &cwd,
            json!({ "path": "a.txt", "old_string": "nope", "new_string": "x" }),
        )
        .await;
        assert!(missing.is_error);
        assert!(!missing.text.contains("changed since"), "{}", missing.text);
    }

    #[tokio::test]
    async fn the_edit_after_an_edit_needs_no_read_between() {
        let (cwd, target, session) = fixture("a.txt", "alpha\n", true).await;
        for (old, new) in [("alpha", "beta"), ("beta", "gamma")] {
            let out = edit(
                &session,
                &cwd,
                json!({ "path": "a.txt", "old_string": old, "new_string": new }),
            )
            .await;
            assert!(!out.is_error, "{}", out.text);
            assert!(!out.text.contains("other changes"), "{}", out.text);
        }
        assert_eq!(contents(&target), "gamma\n");
    }

    #[tokio::test]
    async fn file_path_is_an_alias_of_path() {
        let (cwd, target, session) = fixture("a.txt", "one\n", true).await;
        let out = edit(
            &session,
            &cwd,
            json!({ "file_path": "a.txt", "old_string": "one", "new_string": "two" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(contents(&target), "two\n");

        let mut args = json!({ "file_path": "a.txt", "old_string": "a", "new_string": "b" });
        EditFileTool::new().normalize_input(&mut args);
        assert_eq!(args["path"], "a.txt");
        assert!(args.get("file_path").is_none());
    }

    #[tokio::test]
    async fn bad_argument_shapes_are_refused() {
        let (cwd, target, session) = fixture("a.txt", "x\n", true).await;
        let cases = [
            (
                json!({ "path": "a.txt", "old_string": "x", "new_string": "y",
                        "edits": [{ "old_string": "x", "new_string": "z" }] }),
                "not both",
            ),
            (json!({ "path": "a.txt", "edits": [] }), "edits is empty"),
            (
                json!({ "path": "a.txt", "edits": [{ "old_string": "x" }] }),
                "edits[0] requires",
            ),
            (
                json!({ "path": "a.txt",
                        "edits": [{ "old_string": "x", "new_string": "y" },
                                  { "old_string": "q", "new_string": "q" }] }),
                "edits[1]: old_string and new_string are identical",
            ),
        ];
        for (args, wanted) in cases {
            let out = edit(&session, &cwd, args).await;
            assert!(out.is_error);
            assert!(
                out.text.contains(wanted),
                "wanted {wanted:?}, got {}",
                out.text
            );
        }
        assert_eq!(contents(&target), "x\n");
    }

    #[tokio::test]
    async fn a_null_edits_beside_the_single_edit_fields_is_absent() {
        let (cwd, target, session) = fixture("a.txt", "x\n", true).await;
        let out = edit(
            &session,
            &cwd,
            json!({ "path": "a.txt", "old_string": "x", "new_string": "y", "edits": null }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(
            out.text.starts_with("replaced 1 occurrence"),
            "{}",
            out.text
        );
        assert_eq!(contents(&target), "y\n");

        // The multi-edit form with the single-edit fields sent as null.
        let out = edit(
            &session,
            &cwd,
            json!({ "path": "a.txt", "old_string": null, "new_string": null,
                    "edits": [{ "old_string": "y", "new_string": "z" }] }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(contents(&target), "z\n");
    }

    #[tokio::test]
    async fn a_later_edits_closest_line_is_numbered_after_the_earlier_edits() {
        let original = "top\nfn beta() {}\n";
        let (cwd, target, session) = fixture("a.rs", original, true).await;
        let out = edit(
            &session,
            &cwd,
            json!({
                "path": "a.rs",
                "edits": [
                    { "old_string": "top", "new_string": "one\ntwo\nthree\nfour\nfive" },
                    { "old_string": "fn betta() {}", "new_string": "x" },
                ],
            }),
        )
        .await;
        assert!(out.is_error);
        // Line 6 exists only in the text the first edit made. The message
        // says so, since the file on disk has beta on line 2.
        assert!(
            out.text
                .contains("closest line is 6 once the earlier edits are applied: fn beta() {}"),
            "{}",
            out.text
        );
        assert_eq!(std::fs::read(&target).unwrap(), original.as_bytes());
    }

    #[tokio::test]
    async fn an_edit_of_a_file_never_read_leaves_it_unread_for_write_file() {
        let (cwd, _target, session) = fixture("a.txt", "alpha\n", false).await;
        let out = edit(
            &session,
            &cwd,
            json!({ "path": "a.txt", "old_string": "alpha", "new_string": "beta" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        let write = crate::write_file::WriteFileTool::new()
            .run(
                json!({ "path": "a.txt", "content": "x" }),
                &in_session(&cwd, &session),
            )
            .await;
        assert!(write.is_error, "{}", write.text);
        assert!(
            write.text.contains("must read file before writing"),
            "{}",
            write.text
        );
    }

    #[tokio::test]
    async fn no_match_names_the_closest_line() {
        let (cwd, _target, session) = fixture(
            "a.rs",
            "fn main() {\n    let total = compute(1, 2);\n}\n",
            true,
        )
        .await;
        let out = edit(
            &session,
            &cwd,
            json!({ "path": "a.rs", "old_string": "let totl = compute(1, 2);", "new_string": "x" }),
        )
        .await;
        assert!(out.is_error);
        assert!(
            out.text
                .contains("closest line is 2: let total = compute(1, 2);"),
            "{}",
            out.text
        );

        let far = edit(
            &session,
            &cwd,
            json!({ "path": "a.rs", "old_string": "zzzzzzzzzzzzzzzz", "new_string": "x" }),
        )
        .await;
        assert!(far.text.contains("not found"));
        assert!(!far.text.contains("closest line"), "{}", far.text);
    }

    #[tokio::test]
    async fn multi_edit_preview_shows_the_combined_diff_without_writing() {
        let (cwd, target, session) = fixture("a.txt", "a\nb\nc\n", false).await;
        let args = json!({
            "path": "a.txt",
            "edits": [
                { "old_string": "a", "new_string": "A" },
                { "old_string": "c", "new_string": "C" },
            ],
        });
        let preview = EditFileTool::new()
            .preview_with_context(&args, &in_session(&cwd, &session))
            .expect("preview");
        assert!(preview.starts_with(DIFF_HEADER_MARKER));
        assert!(preview.contains("+2 -2"), "{preview}");
        assert!(
            preview.contains("-1\ta") && preview.contains("+3\tC"),
            "{preview}"
        );
        assert_eq!(contents(&target), "a\nb\nc\n");

        // A call that would fail has no preview.
        let bad = json!({ "path": "a.txt", "edits": [{ "old_string": "q", "new_string": "r" }] });
        assert!(
            EditFileTool::new()
                .preview_with_context(&bad, &in_session(&cwd, &session))
                .is_none()
        );
    }

    #[tokio::test]
    async fn preview_edit_returns_none_for_missing_file() {
        let cwd = TestDir::new();
        let args = json!({ "path": "nope.txt", "old_string": "x", "new_string": "y" });
        assert!(preview_edit(&args, &ToolContext::new(&cwd)).is_none());
    }

    #[tokio::test]
    async fn preview_matches_what_the_edit_then_writes() {
        let (cwd, target, session) = fixture("a.txt", "hello world\n", false).await;
        let args = json!({ "path": "a.txt", "old_string": "world", "new_string": "rust" });
        let preview =
            Tool::preview_with_context(&EditFileTool::new(), &args, &in_session(&cwd, &session))
                .expect("preview");
        assert!(preview.contains("+1 -1"), "{preview}");
        assert!(preview.contains("-1\thello world"), "{preview}");
        assert!(preview.contains("+1\thello rust"), "{preview}");
        assert_eq!(contents(&target), "hello world\n");
    }

    #[tokio::test]
    async fn external_write_between_check_and_read_rejected() {
        // TOCTOU regression: an external write that lands after the first
        // stat but before the content read must be caught. The mid-read hook
        // fires in exactly that window and rewrites the file. The post-read
        // re-stat detects the mtime move and aborts.
        let (cwd, target, session) = fixture("a.txt", "reviewed line\n", true).await;
        let hook_target = target.clone();
        MIDREAD_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                // Sleep past the 1s mtime resolution so the racing write
                // is observable, then clobber the file mid-window.
                #[expect(
                    clippy::disallowed_methods,
                    reason = "ratchet: a test sleeps instead of waiting on a signal"
                )]
                std::thread::sleep(std::time::Duration::from_millis(1100));
                std::fs::write(&hook_target, "sneaky unreviewed line\n").expect("racing write");
            }));
        });
        let out = edit(
            &session,
            &cwd,
            json!({ "path": "a.txt", "old_string": "reviewed line", "new_string": "edited line" }),
        )
        .await;
        assert!(out.is_error);
        assert!(
            out.text.contains("file changed while reading"),
            "{}",
            out.text
        );
        assert_eq!(contents(&target), "sneaky unreviewed line\n");
    }

    #[tokio::test]
    async fn nonexistent_file_rejected() {
        let (cwd, _target, session) = fixture("a.txt", "x", false).await;
        let out = edit(
            &session,
            &cwd,
            json!({ "path": "nope.txt", "old_string": "x", "new_string": "y" }),
        )
        .await;
        assert!(out.is_error);
        assert!(out.text.contains("cannot resolve path"), "{}", out.text);
    }

    #[tokio::test]
    async fn empty_old_string_on_nonempty_file_rejected() {
        let (cwd, target, session) = fixture("a.txt", "anything\n", true).await;
        let out = edit(
            &session,
            &cwd,
            json!({ "path": "a.txt", "old_string": "", "new_string": "x" }),
        )
        .await;
        assert!(out.is_error);
        assert!(
            out.text.contains("old_string is empty but") && out.text.contains("is not"),
            "{}",
            out.text
        );
        assert_eq!(contents(&target), "anything\n");
    }

    #[tokio::test]
    async fn empty_old_string_inserts_into_empty_file() {
        let (cwd, target, session) = fixture("a.txt", "", true).await;
        let args = json!({ "path": "a.txt", "old_string": "", "new_string": "hello\nworld\n" });
        let preview = EditFileTool::new()
            .preview_with_context(&args, &in_session(&cwd, &session))
            .expect("preview for an empty-file insert");
        assert!(preview.contains("+1\thello"), "{preview}");
        let out = edit(&session, &cwd, args).await;
        assert!(!out.is_error, "{}", out.text);
        assert!(
            out.text.contains("wrote") && out.text.contains("empty"),
            "{}",
            out.text
        );
        assert_eq!(contents(&target), "hello\nworld\n");
    }

    #[tokio::test]
    async fn identical_strings_rejected() {
        let (cwd, _target, session) = fixture("a.txt", "hello\n", true).await;
        let out = edit(
            &session,
            &cwd,
            json!({ "path": "a.txt", "old_string": "hello", "new_string": "hello" }),
        )
        .await;
        assert!(out.is_error);
        assert!(out.text.contains("identical"), "{}", out.text);
    }

    #[tokio::test]
    async fn outside_cwd_rejected() {
        let cwd = TestDir::new();
        let outside_dir = TestDir::new();
        let outside_file = outside_dir.join("escape.txt");
        std::fs::write(&outside_file, "hello").expect("seed outside");
        let session = ToolState::for_session();
        let out = edit(
            &session,
            &cwd,
            json!({ "path": outside_file.to_str().unwrap(), "old_string": "hello", "new_string": "x" }),
        )
        .await;
        assert!(out.is_error);
        assert!(out.text.contains("outside the workspace"), "{}", out.text);
        assert_eq!(contents(&outside_file), "hello");
    }
}
