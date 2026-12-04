use crate::file_support::{
    NO_DIGEST, diff_created, diff_files, digest, display_payload, marker_text,
    normalize_path_alias, path_arg,
};
use crate::limits::{MAX_EDIT_FILE_BYTES, MAX_WRITE_BYTES};
use crate::{
    Concurrency, PermissionParamSpec, ReadRecord, Tool, ToolCategory, ToolContext, ToolDescriptor,
    ToolOutput, ToolPermissionSpec, scope,
};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::path::Path;
use tokio::io::AsyncWriteExt;

pub struct WriteFileTool {
    descriptor: ToolDescriptor,
}

impl WriteFileTool {
    pub fn new() -> Self {
        let descriptor = ToolDescriptor {
            name: "write_file".to_string(),
            description: "Create a file, or overwrite or append to one. An existing file must be \
                read first in this session and unchanged since. To change part of a file, \
                use edit_file."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string"
                    },
                    "content": {
                        "type": "string"
                    },
                    "append": {
                        "type": "boolean"
                    }
                },
                "required": ["path", "content"]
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

impl Default for WriteFileTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for WriteFileTool {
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

    /// The diff of an overwrite or an append to a file the model has read.
    /// A new file has none: the card shows its content.
    fn preview_with_context(&self, args: &Value, ctx: &ToolContext) -> Option<String> {
        let path = path_arg(args)?;
        let content = args.get("content")?.as_str()?;
        let append = args.get("append").and_then(Value::as_bool).unwrap_or(false);
        if content.len() > MAX_WRITE_BYTES {
            return None;
        }
        let abs_path = scope::resolve_parent(path, &ctx.cwd, ctx.roots.write_roots()).ok()?;
        abs_path.symlink_metadata().ok()?;
        let canonical = abs_path.canonicalize().ok()?;
        let cache = ctx.state.read_cache();
        let record = cache.try_lock().ok()?.get(&canonical).copied()?;
        let old = read_existing(&canonical, ctx).ok()?;
        if old.digest != record.sha256 {
            return None;
        }
        let before = old.text?;
        let after = if append {
            format!("{before}{content}")
        } else {
            content.to_string()
        };
        if before == after {
            return None;
        }
        Some(marker_text(&diff_files(
            &abs_path.display().to_string(),
            &before,
            &after,
        )))
    }
}

/// The file a write is about to replace or extend.
struct Existing {
    /// The content, or `None` when the file is too big to diff or is not
    /// UTF-8 text.
    text: Option<String>,
    /// SHA-256 of the bytes now on disk. A file too big to read in full has
    /// [`NO_DIGEST`] and is judged by its mtime instead.
    digest: [u8; 32],
    mtime: Option<std::time::SystemTime>,
}

fn read_existing(canonical: &Path, ctx: &ToolContext) -> Result<Existing> {
    // Symlink escape check. Canonicalize cwd first so symlinked components in
    // cwd (e.g. macOS /tmp -> /private/tmp) don't make an in-scope path look
    // like an escape.
    let cwd = &ctx.cwd;
    let canonical_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    if !scope::inside(canonical, &canonical_cwd, ctx.roots.write_roots()) {
        return Err(anyhow!(scope::outside_workspace_message(canonical)));
    }
    let meta = std::fs::metadata(canonical)
        .map_err(|e| anyhow!("could not stat {}: {}", canonical.display(), e))?;
    let mtime = meta.modified().ok();
    if meta.len() > MAX_EDIT_FILE_BYTES {
        return Ok(Existing {
            text: None,
            digest: NO_DIGEST,
            mtime,
        });
    }
    let bytes = std::fs::read(canonical)?;
    let digest = digest(&bytes);
    Ok(Existing {
        text: String::from_utf8(bytes).ok(),
        digest,
        mtime,
    })
}

impl WriteFileTool {
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let read_cache = ctx.state.read_cache();
        let cwd = &ctx.cwd;
        let path_str = path_arg(&args)
            .ok_or_else(|| anyhow!("write_file tool requires {{\"path\": \"...\"}}"))?;

        let content = args
            .get("content")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("write_file tool requires {{\"content\": \"...\"}}"))?;

        let append = args
            .get("append")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let content_bytes = content.as_bytes();
        if content_bytes.len() > MAX_WRITE_BYTES {
            return Err(anyhow!(
                "content too large: {} bytes (max {})",
                content_bytes.len(),
                MAX_WRITE_BYTES
            ));
        }

        // An isolated child never writes into its parent's real workspace,
        // even where a root would allow it: the gate refuses the call first,
        // and this holds the line when it is not in the path.
        if let Some(reason) = ctx.roots.write_refusal_for(path_str, cwd) {
            return Err(anyhow!(reason));
        }

        // Resolve the parent directory within the workspace. The file itself
        // may not exist yet, so we canonicalize the parent and join the
        // filename.
        // The plan file's directory is made on the first write of the plan.
        ctx.roots
            .make_plan_dir_for(path_str, cwd)
            .map_err(|e| anyhow!("cannot make the plan directory: {e}"))?;
        let abs_path = scope::resolve_parent(path_str, cwd, ctx.roots.write_roots())?;

        // Handle existing paths: enforce the cwd-escape check,
        // read-before-write, and freshness. Gate on symlink_metadata rather
        // than exists(): exists() follows symlinks and returns false for a
        // dangling symlink, which would let a final-component symlink pointing
        // outside cwd (target not yet existing) skip this block. The write
        // would then follow the link and create a file outside cwd.
        // symlink_metadata does not follow links, so it is ok for any symlink
        // regardless of whether its target exists. For a dangling escape
        // symlink, canonicalize() below fails and the write is rejected.
        let mut existing: Option<Existing> = None;
        if abs_path.symlink_metadata().is_ok() {
            let canonical_path = abs_path.canonicalize()?;
            let old = read_existing(&canonical_path, ctx)?;
            let record = read_cache
                .lock()
                .await
                .get(&canonical_path)
                .copied()
                .ok_or_else(|| {
                    anyhow!(
                        "must read file before writing: {}",
                        canonical_path.display()
                    )
                })?;
            // A file too big to hash is judged by its mtime. Any other is
            // judged by its content, so a touch is not a change.
            let changed = if old.text.is_none() && old.digest == NO_DIGEST {
                old.mtime != Some(record.mtime)
            } else {
                old.digest != record.sha256
            };
            if changed {
                return Err(anyhow!(
                    "file changed since last read; read it again: {}",
                    canonical_path.display()
                ));
            }
            existing = Some(old);
        }

        let byte_count = content_bytes.len();

        if append {
            let mut file = tokio::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(&abs_path)
                .await?;
            file.write_all(content_bytes).await?;
            // tokio::fs::File doesn't flush on drop, so an immediate read can
            // race the OS write-back. Force the bytes out before returning.
            file.flush().await?;
        } else {
            tokio::fs::write(&abs_path, content_bytes).await?;
        }

        // The file as it is now, when that is known without reading it back.
        let after: Option<String> = match (&existing, append) {
            (None, _) | (Some(_), false) => Some(content.to_string()),
            (Some(old), true) => old.text.as_ref().map(|old| format!("{old}{content}")),
        };

        // Refresh the cache entry so subsequent writes in the same session
        // (without an intervening read) still work.
        if let Ok(canonical_path) = abs_path.canonicalize() {
            let mtime = std::fs::metadata(&canonical_path).and_then(|m| m.modified());
            let mut cache = read_cache.lock().await;
            match (mtime, &after) {
                (Ok(mtime), Some(after)) => {
                    cache.insert(canonical_path, ReadRecord::of(mtime, after.as_bytes()));
                }
                // The new content is not known (an append to a file too big
                // to read), so the next write waits for a read.
                _ => {
                    cache.remove(&canonical_path);
                }
            }
        }

        let shown = abs_path.display().to_string();
        let (summary, diff) = match (&existing, &after) {
            (None, _) => (
                format!("wrote {byte_count} bytes to {shown}"),
                Some(diff_created(&shown, content)),
            ),
            (Some(old), Some(after)) => match &old.text {
                Some(before) => {
                    let diff = diff_files(&shown, before, after);
                    let (added, removed) = diff.counts();
                    let counts = if added + removed == 0 {
                        "no change".to_string()
                    } else if append {
                        format!("+{added} lines")
                    } else {
                        format!("+{added} -{removed} lines")
                    };
                    let verb = if append { "appended" } else { "wrote" };
                    (
                        format!("{verb} {byte_count} bytes to {shown} ({counts})"),
                        Some(diff),
                    )
                }
                None => (format!("wrote {byte_count} bytes to {shown}"), None),
            },
            (Some(_), None) => (format!("wrote {byte_count} bytes to {shown}"), None),
        };
        let output = ToolOutput::ok(summary);
        Ok(match diff.as_ref().and_then(display_payload) {
            Some(display) => output.with_display(display),
            None => output,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolState;
    use crate::read_file::ReadFileTool;
    use crate::test_util::in_session;
    use rb_testing::TestDir;
    use serde_json::json;

    fn make_tools() -> (ReadFileTool, WriteFileTool) {
        (ReadFileTool::new(), WriteFileTool::new())
    }

    #[tokio::test]
    async fn test_new_file_no_prior_read_succeeds() {
        let cwd = TestDir::new();
        let session = ToolState::for_session();
        let (_, write_tool) = make_tools();
        let target = cwd.join("newfile.txt");

        let result = write_tool
            .run(
                json!({ "path": target.to_str().unwrap(), "content": "brand new" }),
                &in_session(&cwd, &session),
            )
            .await
            .into_result();

        assert!(result.is_ok(), "expected ok, got: {:?}", result);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "brand new");

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn test_overwrite_after_read_succeeds() {
        let cwd = TestDir::new();
        let target = cwd.join("hello.txt");
        std::fs::write(&target, "original").expect("seed file");

        let session = ToolState::for_session();
        let (read_tool, write_tool) = make_tools();

        read_tool
            .run(
                json!({ "path": target.to_str().unwrap() }),
                &in_session(&cwd, &session),
            )
            .await
            .into_result()
            .expect("read");

        let result = write_tool
            .run(
                json!({ "path": target.to_str().unwrap(), "content": "replaced" }),
                &in_session(&cwd, &session),
            )
            .await
            .into_result();

        assert!(result.is_ok(), "expected ok, got: {:?}", result);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "replaced");

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn test_append_after_read_succeeds() {
        let cwd = TestDir::new();
        let target = cwd.join("appended.txt");
        std::fs::write(&target, "line1\n").expect("seed file");

        let session = ToolState::for_session();
        let (read_tool, write_tool) = make_tools();

        read_tool
            .run(
                json!({ "path": target.to_str().unwrap() }),
                &in_session(&cwd, &session),
            )
            .await
            .into_result()
            .expect("read");

        let result = write_tool
            .run(
                json!({
                    "path": target.to_str().unwrap(),
                    "content": "line2\n",
                    "append": true
                }),
                &in_session(&cwd, &session),
            )
            .await
            .into_result();

        assert!(result.is_ok(), "expected ok, got: {:?}", result);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "line1\nline2\n");

        let _ = std::fs::remove_dir_all(&cwd);
    }

    // The read cache was one for the whole daemon, so a read in one session
    // let another session overwrite the file unseen. Each session has its
    // own now.
    #[tokio::test]
    async fn a_read_in_another_session_does_not_allow_a_write() {
        let cwd = TestDir::new();
        let target = cwd.join("shared.txt");
        std::fs::write(&target, "original").expect("seed file");
        let (read_tool, write_tool) = make_tools();
        let reader = ToolState::for_session();
        let writer = ToolState::for_session();

        read_tool
            .run(
                json!({ "path": target.to_str().unwrap() }),
                &in_session(&cwd, &reader),
            )
            .await
            .into_result()
            .expect("read");
        let msg = write_tool
            .run(
                json!({ "path": target.to_str().unwrap(), "content": "replaced" }),
                &in_session(&cwd, &writer),
            )
            .await
            .into_result()
            .expect_err("the writer never read the file");
        assert!(
            msg.to_string().contains("must read file before writing"),
            "{msg}"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "original");

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn test_existing_file_without_prior_read_rejected() {
        let cwd = TestDir::new();
        let target = cwd.join("existing.txt");
        std::fs::write(&target, "do not touch").expect("seed file");

        let session = ToolState::for_session();
        let (_, write_tool) = make_tools();

        let result = write_tool
            .run(
                json!({ "path": target.to_str().unwrap(), "content": "overwrite attempt" }),
                &in_session(&cwd, &session),
            )
            .await
            .into_result();

        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("must read file before writing"),
            "unexpected error: {msg}"
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn test_stale_file_rejected() {
        let cwd = TestDir::new();
        let target = cwd.join("stale.txt");
        std::fs::write(&target, "v1").expect("seed file");

        let session = ToolState::for_session();
        let (read_tool, write_tool) = make_tools();

        read_tool
            .run(
                json!({ "path": target.to_str().unwrap() }),
                &in_session(&cwd, &session),
            )
            .await
            .into_result()
            .expect("read");

        // Mutate the file out-of-band. Sleep to ensure mtime differs on
        // filesystems with 1-second resolution.
        #[expect(
            clippy::disallowed_methods,
            reason = "ratchet: a test sleeps instead of waiting on a signal"
        )]
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(&target, "v2-external-change").expect("mutate");

        let result = write_tool
            .run(
                json!({ "path": target.to_str().unwrap(), "content": "v3" }),
                &in_session(&cwd, &session),
            )
            .await
            .into_result();

        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("file changed since last read"),
            "unexpected error: {msg}"
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn test_path_outside_cwd_rejected() {
        let cwd = TestDir::new();
        let session = ToolState::for_session();
        let (_, write_tool) = make_tools();
        // A path whose parent resolves outside cwd.
        let outside = cwd.join("../outside_escape.txt");

        let result = write_tool
            .run(
                json!({ "path": outside.to_str().unwrap(), "content": "should fail" }),
                &in_session(&cwd, &session),
            )
            .await
            .into_result();

        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("outside the workspace"),
            "unexpected error: {msg}"
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }

    // Regression: a dangling symlink whose final component points outside
    // cwd must be rejected. Previously the escape check was gated on
    // `abs_path.exists()`, which follows symlinks and returns false for a
    // dangling link, so the check was skipped and `tokio::fs::write` then
    // followed the link and wrote the outside target into existence.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_dangling_symlink_escape_rejected() {
        use std::os::unix::fs::symlink;

        let cwd = TestDir::new();
        // A sibling directory outside cwd used as the (not-yet-existing)
        // symlink target, making the in-cwd link dangling.
        let outside = TestDir::new();
        let target = outside.join("escaped.txt");
        let link = cwd.join("link.txt");
        // Clear any state left by a prior (e.g. panicked) run so the test is
        // re-runnable from a dirty temp dir.
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&target);
        symlink(&target, &link).expect("create dangling symlink");
        assert!(!target.exists(), "test precondition: target must be absent");

        let session = ToolState::for_session();
        let (_, write_tool) = make_tools();

        let result = write_tool
            .run(
                json!({ "path": link.to_str().unwrap(), "content": "escaped" }),
                &in_session(&cwd, &session),
            )
            .await
            .into_result();

        assert!(
            result.is_err(),
            "write via dangling escape symlink must be rejected, got: {:?}",
            result
        );
        assert!(
            !target.exists(),
            "dangling symlink must not have written outside cwd"
        );

        let _ = std::fs::remove_dir_all(&cwd);
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// The first write of the plan makes its directory. Any other path in a
    /// directory that is not there is still refused.
    #[tokio::test]
    async fn the_plan_file_gets_its_directory_and_no_other_path_does() {
        let cwd = TestDir::new();
        let plans = cwd.join("data").join("plans").join("s1");
        let (_, write_tool) = make_tools();
        let mut ctx = ToolContext::new(&cwd);
        ctx.roots = ctx
            .roots
            .with_plan_file(&crate::plan::PlanFile::new(plans.join("plan.md")));

        let other = plans.join("notes.md");
        let refused = write_tool
            .run(
                json!({ "path": other.to_str().unwrap(), "content": "x" }),
                &ctx,
            )
            .await
            .into_result();
        assert!(refused.is_err());
        assert!(!plans.exists());

        let plan = plans.join("plan.md");
        write_tool
            .run(
                json!({ "path": plan.to_str().unwrap(), "content": "the plan" }),
                &ctx,
            )
            .await
            .into_result()
            .expect("the plan file is written");
        assert_eq!(std::fs::read_to_string(&plan).unwrap(), "the plan");

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn test_nonexistent_parent_rejected() {
        let cwd = TestDir::new();
        let session = ToolState::for_session();
        let (_, write_tool) = make_tools();
        let missing = cwd.join("no_such_dir/file.txt");

        let result = write_tool
            .run(
                json!({ "path": missing.to_str().unwrap(), "content": "nope" }),
                &in_session(&cwd, &session),
            )
            .await
            .into_result();

        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("parent directory does not exist"),
            "unexpected error: {msg}"
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn test_bare_filename_in_cwd_succeeds() {
        let cwd = TestDir::new();
        let session = ToolState::for_session();
        let (_, write_tool) = make_tools();

        let result = write_tool
            .run(
                json!({ "path": "foo.txt", "content": "hello" }),
                &in_session(&cwd, &session),
            )
            .await
            .into_result();

        assert!(result.is_ok(), "expected ok, got: {:?}", result);
        assert_eq!(
            std::fs::read_to_string(cwd.join("foo.txt")).unwrap(),
            "hello"
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn test_dotslash_filename_in_cwd_succeeds() {
        let cwd = TestDir::new();
        let session = ToolState::for_session();
        let (_, write_tool) = make_tools();

        let result = write_tool
            .run(
                json!({ "path": "./bar.txt", "content": "world" }),
                &in_session(&cwd, &session),
            )
            .await
            .into_result();

        assert!(result.is_ok(), "expected ok, got: {:?}", result);
        assert_eq!(
            std::fs::read_to_string(cwd.join("bar.txt")).unwrap(),
            "world"
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn test_content_too_large_rejected() {
        let cwd = TestDir::new();
        let session = ToolState::for_session();
        let (_, write_tool) = make_tools();
        let big = "x".repeat(MAX_WRITE_BYTES + 1);
        let target = cwd.join("big.txt");

        let result = write_tool
            .run(
                json!({ "path": target.to_str().unwrap(), "content": big }),
                &in_session(&cwd, &session),
            )
            .await
            .into_result();

        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("content too large"), "unexpected error: {msg}");

        let _ = std::fs::remove_dir_all(&cwd);
    }

    async fn run_write(session: &ToolState, cwd: &Path, args: serde_json::Value) -> ToolOutput {
        WriteFileTool::new()
            .run(args, &in_session(cwd, session))
            .await
    }

    #[tokio::test]
    async fn an_overwrite_reports_lines_added_and_removed_and_carries_the_diff() {
        let cwd = TestDir::new();
        let target = cwd.join("a.txt");
        std::fs::write(&target, "one\ntwo\nthree\n").unwrap();
        let session = ToolState::for_session();
        let (read_tool, _) = make_tools();
        read_tool
            .run(json!({ "path": "a.txt" }), &in_session(&cwd, &session))
            .await
            .into_result()
            .expect("read");

        let out = run_write(
            &session,
            &cwd,
            json!({ "path": "a.txt", "content": "one\n2\n3\nfour\n" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("(+3 -2 lines)"), "{}", out.text);
        assert!(out.text.contains("wrote 13 bytes to"), "{}", out.text);
        let diff: rb_schema::tool::FileDiff =
            serde_json::from_value(out.display.expect("display")["diff"][0].clone()).unwrap();
        assert_eq!(diff.kind, rb_schema::tool::DiffKind::Modified);
        assert_eq!(diff.counts(), (3, 2));
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "one\n2\n3\nfour\n"
        );
    }

    #[tokio::test]
    async fn an_identical_overwrite_says_no_change() {
        let cwd = TestDir::new();
        std::fs::write(cwd.join("a.txt"), "same\n").unwrap();
        let session = ToolState::for_session();
        let (read_tool, _) = make_tools();
        read_tool
            .run(json!({ "path": "a.txt" }), &in_session(&cwd, &session))
            .await
            .into_result()
            .expect("read");
        let out = run_write(
            &session,
            &cwd,
            json!({ "path": "a.txt", "content": "same\n" }),
        )
        .await;
        assert!(out.text.contains("(no change)"), "{}", out.text);
    }

    #[tokio::test]
    async fn a_new_file_carries_a_created_diff_and_an_append_carries_the_added_lines() {
        let cwd = TestDir::new();
        let session = ToolState::for_session();
        let out = run_write(
            &session,
            &cwd,
            json!({ "path": "new.txt", "content": "a\nb\n" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.starts_with("wrote 4 bytes to"), "{}", out.text);
        let diff = &out.display.expect("display")["diff"][0];
        assert_eq!(diff["kind"], "created");
        assert_eq!(diff["hunks"][0]["lines"].as_array().unwrap().len(), 2);

        // The write left the model holding the whole file, so an append needs
        // no read first.
        let out = run_write(
            &session,
            &cwd,
            json!({ "path": "new.txt", "content": "c\n", "append": true }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("appended 2 bytes to"), "{}", out.text);
        assert!(out.text.contains("(+1 lines)"), "{}", out.text);
        assert_eq!(
            std::fs::read_to_string(cwd.join("new.txt")).unwrap(),
            "a\nb\nc\n"
        );
    }

    // Regression: a write needed a read of the whole file, and read_file
    // shows at most 2000 lines, so a longer file could never be appended to
    // or rewritten. The hash of the last read judges freshness instead.
    #[tokio::test]
    async fn a_file_over_one_page_can_be_appended_to_and_overwritten_after_a_read() {
        let cwd = TestDir::new();
        let target = cwd.join("CHANGELOG.md");
        let body: String = (1..=2500).map(|n| format!("entry {n}\n")).collect();
        std::fs::write(&target, &body).unwrap();
        let session = ToolState::for_session();
        let (read_tool, _) = make_tools();
        let page = read_tool
            .run(
                json!({ "path": "CHANGELOG.md" }),
                &in_session(&cwd, &session),
            )
            .await
            .into_result()
            .expect("read");
        assert!(page.contains("[showing lines 1-2000 of 2500"), "{page}");

        let out = run_write(
            &session,
            &cwd,
            json!({ "path": "CHANGELOG.md", "content": "entry 2501\n", "append": true }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("(+1 lines)"), "{}", out.text);
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            format!("{body}entry 2501\n")
        );

        // A page from the middle is a read too.
        read_tool
            .run(
                json!({ "path": "CHANGELOG.md", "offset": 2400, "limit": 5 }),
                &in_session(&cwd, &session),
            )
            .await
            .into_result()
            .expect("read");
        let out = run_write(
            &session,
            &cwd,
            json!({ "path": "CHANGELOG.md", "content": "short\n" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("-2501 lines"), "{}", out.text);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "short\n");
    }

    #[tokio::test]
    async fn a_file_with_one_long_line_can_be_overwritten_after_a_read() {
        let cwd = TestDir::new();
        let target = cwd.join("data.json");
        std::fs::write(&target, format!("{{\"k\":\"{}\"}}", "x".repeat(5000))).unwrap();
        let session = ToolState::for_session();
        let (read_tool, _) = make_tools();
        let page = read_tool
            .run(json!({ "path": "data.json" }), &in_session(&cwd, &session))
            .await
            .into_result()
            .expect("read");
        assert!(page.contains("were cut"), "{page}");
        let out = run_write(
            &session,
            &cwd,
            json!({ "path": "data.json", "content": "{}" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{}");
    }

    #[tokio::test]
    async fn a_page_of_a_file_that_then_changed_does_not_allow_a_write() {
        let cwd = TestDir::new();
        let target = cwd.join("a.txt");
        std::fs::write(&target, "1\n2\n3\n").unwrap();
        let session = ToolState::for_session();
        let (read_tool, _) = make_tools();
        read_tool
            .run(
                json!({ "path": "a.txt", "offset": 2, "limit": 1 }),
                &in_session(&cwd, &session),
            )
            .await
            .into_result()
            .expect("read");
        std::fs::write(&target, "1\n2\n3\n4\n").unwrap();
        let out = run_write(&session, &cwd, json!({ "path": "a.txt", "content": "x" })).await;
        assert!(out.is_error);
        assert!(out.text.contains("changed since last read"), "{}", out.text);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "1\n2\n3\n4\n");
    }

    #[tokio::test]
    async fn file_path_is_an_alias_of_path() {
        let cwd = TestDir::new();
        let session = ToolState::for_session();
        let out = run_write(
            &session,
            &cwd,
            json!({ "file_path": "a.txt", "content": "hi" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(std::fs::read_to_string(cwd.join("a.txt")).unwrap(), "hi");
        let mut args = json!({ "file_path": "a.txt", "content": "x" });
        WriteFileTool::new().normalize_input(&mut args);
        assert_eq!(args, json!({ "path": "a.txt", "content": "x" }));
    }

    #[tokio::test]
    async fn a_touch_without_a_content_change_does_not_block_an_overwrite() {
        let cwd = TestDir::new();
        let target = cwd.join("a.txt");
        std::fs::write(&target, "same\n").unwrap();
        let session = ToolState::for_session();
        let (read_tool, _) = make_tools();
        read_tool
            .run(json!({ "path": "a.txt" }), &in_session(&cwd, &session))
            .await
            .into_result()
            .expect("read");
        std::fs::write(&target, "same\n").unwrap();
        let out = run_write(
            &session,
            &cwd,
            json!({ "path": "a.txt", "content": "new\n" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
    }

    #[tokio::test]
    async fn the_preview_of_an_overwrite_is_its_diff_and_a_call_that_would_fail_has_none() {
        let cwd = TestDir::new();
        let target = cwd.join("a.txt");
        std::fs::write(&target, "one\ntwo\n").unwrap();
        let session = ToolState::for_session();
        let tool = WriteFileTool::new();
        let args = json!({ "path": "a.txt", "content": "one\nTWO\n" });
        let ctx = in_session(&cwd, &session);

        // Not read yet: run would refuse, so there is no preview.
        assert!(tool.preview_with_context(&args, &ctx).is_none());

        let (read_tool, _) = make_tools();
        read_tool
            .run(json!({ "path": "a.txt" }), &ctx)
            .await
            .into_result()
            .expect("read");
        let preview = tool.preview_with_context(&args, &ctx).expect("preview");
        assert!(preview.starts_with("@@edit_file@@\n"), "{preview}");
        assert!(preview.contains("+1 -1"), "{preview}");
        assert!(
            preview.contains("-2\ttwo") && preview.contains("+2\tTWO"),
            "{preview}"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "one\ntwo\n");

        // A new file has no diff, since the card shows its content.
        let new = json!({ "path": "fresh.txt", "content": "x" });
        assert!(tool.preview_with_context(&new, &ctx).is_none());
    }
}
