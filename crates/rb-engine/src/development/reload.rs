//! `selfdev_reload`: the tool a self-dev session's agent moves its daemon
//! onto a binary it built with. The call blocks: its turn parks once the
//! other calls of its batch are done, the daemon swaps, and the daemon that
//! runs afterwards writes the call's result and continues the turn. To the
//! provider the continuation is an ordinary next request with a tool
//! result. A rollback answers the call with an error instead.
use crate::Engine;
use crate::handoff::SelfdevRequest;
use anyhow::{Context, Result, ensure};
use rb_tools::{Concurrency, ToolCategory, ToolDescriptor, ToolPermissionSpec};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const TOOL_NAME: &str = "selfdev_reload";

/// The phase a parked call's display carries until the swap ends.
const PARKED: &str = "parked";

/// The tool, made for each turn of a session with self-dev rights.
pub(crate) struct ReloadTool {
    engine: Arc<Engine>,
    descriptor: ToolDescriptor,
}

pub(crate) fn descriptor() -> ToolDescriptor {
    ToolDescriptor {
        name: TOOL_NAME.into(),
        description: "Move this daemon onto a rustbucket binary you built from this session's \
            workspace. Build first; the binary must be under the workspace's target directory. \
            The call waits until the new daemon runs, then returns its build, sha256 and how many \
            sessions it kept. If the new daemon fails to start, the previous one keeps running \
            and the call returns the error. Use this tool, never shell restart commands."
            .into(),
        input_schema: serde_json::json!({
            "type": "object", "properties": { "binary": {
                "type": "string", "description": "Path to the built rustbucket executable"
            } }, "required": ["binary"], "additionalProperties": false
        }),
        category: ToolCategory::Execute,
        permission: ToolPermissionSpec {
            category: ToolCategory::Execute,
            params: Vec::new(),
        },
        concurrency: Concurrency::Exclusive,
    }
}

impl ReloadTool {
    pub(crate) fn new(engine: Arc<Engine>) -> Self {
        Self {
            engine,
            descriptor: descriptor(),
        }
    }

    async fn request(
        &self,
        session_id: &str,
        call_id: &str,
        binary: PathBuf,
    ) -> Result<(u64, String)> {
        let grant = self.engine.sessions.selfdev(session_id).context(
            "this session has no self-dev rights: the owner gives them with `rustbucket --self-dev` \
             or `/selfdev on`",
        )?;
        let workspace = PathBuf::from(&grant.workspace);
        let (binary, sha256) = tokio::task::spawn_blocking(move || -> Result<(PathBuf, String)> {
            let binary = candidate_in(&workspace, &binary)?;
            let sha256 = file_sha256(&binary)?;
            Ok((binary, sha256))
        })
        .await??;
        let commit = head_commit(Path::new(&grant.workspace)).unwrap_or_else(|| "unknown".into());
        let host = self
            .engine
            .swap_host()
            .context("this daemon runs no swap host, so it cannot move to another binary")?;
        let generation = host
            .request_selfdev(SelfdevRequest {
                session_id: session_id.to_string(),
                call_id: call_id.to_string(),
                binary,
                sha256: sha256.clone(),
                provenance: format!("selfdev:{}@{commit}", grant.workspace),
            })
            .await?;
        Ok((generation, sha256))
    }
}

#[async_trait::async_trait]
impl rb_tools::Tool for ReloadTool {
    fn descriptor(&self) -> &rb_tools::ToolDescriptor {
        &self.descriptor
    }

    async fn run(
        &self,
        input: serde_json::Value,
        ctx: &rb_tools::ToolContext,
    ) -> rb_tools::ToolOutput {
        let Some(binary) = input.get("binary").and_then(|value| value.as_str()) else {
            return rb_tools::ToolOutput::error(
                "selfdev_reload requires the built executable path in binary",
            );
        };
        let path = PathBuf::from(binary);
        let path = if path.is_absolute() {
            path
        } else {
            ctx.cwd.join(path)
        };
        if ctx.tool_use_id.is_empty() {
            return rb_tools::ToolOutput::error("selfdev_reload runs only as a call of a turn");
        }
        match self.request(&ctx.session_id, &ctx.tool_use_id, path).await {
            Ok((generation, sha256)) => rb_tools::ToolOutput::ok(
                "The daemon swap is in progress; this call's result is written when it ends.",
            )
            .with_display(serde_json::json!({
                "source": "rustbucket",
                "kind": TOOL_NAME,
                "phase": PARKED,
                "generation": generation,
                "target_sha256": sha256,
            }))
            .parking_turn(),
            Err(error) => {
                rb_tools::ToolOutput::error(format!("Self-dev reload refused: {error:#}"))
            }
        }
    }
}

/// `binary`, canonical, when it is a regular file under `workspace`'s
/// `target` directory: the build output of the session's own checkout.
pub(crate) fn candidate_in(workspace: &Path, binary: &Path) -> Result<PathBuf> {
    let target = std::fs::canonicalize(workspace.join("target")).with_context(|| {
        format!(
            "{} has no target directory yet; build the binary first",
            workspace.display()
        )
    })?;
    let binary = std::fs::canonicalize(binary)
        .with_context(|| format!("no such binary: {}", binary.display()))?;
    ensure!(
        binary.starts_with(&target),
        "{} is not under {}: a reload takes only a binary this session's workspace built",
        binary.display(),
        target.display()
    );
    let metadata = std::fs::metadata(&binary)?;
    ensure!(metadata.is_file(), "{} is not a file", binary.display());
    Ok(binary)
}

pub(crate) fn file_sha256(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// The commit `workspace` has checked out, short, read from its git files:
/// no process runs for it. A worktree's `.git` file is followed.
pub(crate) fn head_commit(workspace: &Path) -> Option<String> {
    let dot = workspace.join(".git");
    let git_dir = if dot.is_dir() {
        dot
    } else {
        let text = std::fs::read_to_string(&dot).ok()?;
        let path = PathBuf::from(text.strip_prefix("gitdir:")?.trim());
        if path.is_absolute() {
            path
        } else {
            workspace.join(path)
        }
    };
    let common = std::fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .map(|text| {
            let path = PathBuf::from(text.trim());
            if path.is_absolute() {
                path
            } else {
                git_dir.join(path)
            }
        })
        .unwrap_or_else(|| git_dir.clone());
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    let full = match head.strip_prefix("ref:") {
        None => head.to_string(),
        Some(reference) => {
            let reference = reference.trim();
            match std::fs::read_to_string(git_dir.join(reference))
                .or_else(|_| std::fs::read_to_string(common.join(reference)))
            {
                Ok(id) => id.trim().to_string(),
                Err(_) => {
                    let packed = std::fs::read_to_string(common.join("packed-refs")).ok()?;
                    packed.lines().find_map(|line| {
                        let (id, name) = line.split_once(' ')?;
                        (name == reference).then(|| id.to_string())
                    })?
                }
            }
        }
    };
    let short: String = full.chars().take(8).collect();
    (short.len() == 8 && short.bytes().all(|b| b.is_ascii_hexdigit())).then_some(short)
}

/// Write the parked call's real result: `text`, an error or not.
pub(crate) fn answer_parked(
    session: &mut rb_agent::session::SessionRecord,
    call_id: &str,
    text: &str,
    is_error: bool,
) {
    use rb_schema::transcript::ContentBlock;
    for block in session
        .messages
        .iter_mut()
        .flat_map(|message| &mut message.content)
    {
        let ContentBlock::ToolResult {
            tool_use_id,
            output,
            is_error: error,
            display,
            ..
        } = block
        else {
            continue;
        };
        if tool_use_id != call_id {
            continue;
        }
        *output = text.to_string();
        *error = is_error;
        if let Some(display) = display {
            display["phase"] = if is_error { "error" } else { "complete" }.into();
        }
    }
}

/// Resolve a parked receipt nobody answered before a provider request: the
/// session lost its park (a crash before it was saved), so the swap it waited
/// for did not happen for it. One tool call keeps exactly one result.
pub(crate) struct ReloadRequestGuard(pub(crate) Arc<rb_script::admission::Lifecycle>);

/// Whether a display `source` marks a harness notice.
fn is_harness_source(source: &serde_json::Value) -> bool {
    source == "rustbucket"
}

const NOT_COMMITTED: &str =
    "the daemon swap did not happen for this call; the previous daemon keeps running";

/// The calls of `session` whose reload receipt is still unanswered.
fn unanswered(session: &rb_agent::session::SessionRecord) -> Vec<String> {
    use rb_schema::transcript::ContentBlock;
    session
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                tool_name,
                display: Some(display),
                ..
            } if tool_name.as_deref() == Some(TOOL_NAME)
                && is_harness_source(&display["source"])
                && display["kind"] == TOOL_NAME
                && (display["phase"] == PARKED || display["phase"] == "pending") =>
            {
                Some(tool_use_id.clone())
            }
            _ => None,
        })
        .collect()
}

#[async_trait::async_trait]
impl rb_agent::turn::RequestGuard for ReloadRequestGuard {
    async fn before_request(
        &self,
        session: &mut rb_agent::session::SessionRecord,
        store: &dyn rb_agent::session::SessionLog,
    ) -> Result<()> {
        let calls = unanswered(session);
        if calls.is_empty() {
            return Ok(());
        }
        let failure = self.0.failure().clone();
        let text = format!(
            "Reload failed: {}",
            failure.as_deref().unwrap_or(NOT_COMMITTED)
        );
        let mut resolved = session.clone();
        for call in calls {
            answer_parked(&mut resolved, &call, &text, true);
        }
        store.save_replacement(&resolved).await?;
        *session = resolved;
        Ok(())
    }
}

/// Reject a swap request that cannot go ahead, for the host to report.
pub fn refuse(message: impl Into<String>) -> anyhow::Error {
    let message = message.into();
    anyhow::Error::from(crate::handoff::HandoffRefusal::new(
        crate::handoff::HandoffBlocker::Refused,
        message,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};

    fn parked() -> rb_agent::session::SessionRecord {
        let mut session = rb_agent::session::SessionRecord::new("test", "test", ".");
        session.messages.push(TranscriptMessage::new(Role::Tool, vec![ContentBlock::ToolResult {
            tool_use_id: "reload-1".into(), output: "in progress".into(),
            is_error: false, tool_name: Some(TOOL_NAME.into()), input: None,
            display: Some(serde_json::json!({"source":"rustbucket", "kind":TOOL_NAME, "phase":PARKED, "generation":7, "target_sha256":"candidate"})),
            modified_by: Vec::new(), cleared_at: None, images: Vec::new(),
        }]));
        session
    }

    #[test]
    fn a_parked_call_is_answered_in_place() {
        for is_error in [false, true] {
            let mut session = parked();
            answer_parked(&mut session, "reload-1", "the outcome", is_error);
            assert_eq!(session.messages.len(), 1);
            let ContentBlock::ToolResult {
                is_error: error,
                output,
                display,
                ..
            } = &session.messages[0].content[0]
            else {
                panic!("result")
            };
            assert_eq!(*error, is_error);
            assert_eq!(output, "the outcome");
            assert_eq!(
                display.as_ref().unwrap()["phase"],
                if is_error { "error" } else { "complete" }
            );
            assert!(unanswered(&session).is_empty());
        }
    }

    #[tokio::test]
    async fn the_request_guard_answers_a_lost_park_with_the_recorded_failure() {
        let dir = rb_testing::TestDir::new();
        let store = rb_agent::session::store::SessionStore::new(dir.path().to_path_buf());
        let lifecycle = Arc::new(rb_script::admission::Lifecycle::default());
        *lifecycle.failure() = Some("the new daemon did not start".into());
        let guard = ReloadRequestGuard(lifecycle);
        let mut plain = rb_agent::session::SessionRecord::new("test", "test", ".");
        plain.messages.push(TranscriptMessage::user_text("hello"));
        let before = plain.clone();
        rb_agent::turn::RequestGuard::before_request(&guard, &mut plain, &store)
            .await
            .unwrap();
        assert_eq!(plain.messages, before.messages);
        let mut session = parked();
        store.save_durable(&session).await.unwrap();
        rb_agent::turn::RequestGuard::before_request(&guard, &mut session, &store)
            .await
            .unwrap();
        let saved = store.peek(&session.id).await.unwrap();
        let ContentBlock::ToolResult {
            output, is_error, ..
        } = &saved.messages[0].content[0]
        else {
            panic!("result")
        };
        assert!(*is_error);
        assert!(output.contains("did not start"), "{output}");
    }

    #[test]
    fn a_candidate_must_be_a_file_under_the_workspace_target() {
        let dir = rb_testing::TestDir::new();
        let workspace = dir.join("checkout");
        std::fs::create_dir_all(workspace.join("target/debug")).unwrap();
        std::fs::write(workspace.join("target/debug/rustbucket"), b"bin").unwrap();
        std::fs::write(dir.join("elsewhere"), b"bin").unwrap();
        assert!(candidate_in(&workspace, &workspace.join("target/debug/rustbucket")).is_ok());
        let outside = candidate_in(&workspace, &dir.join("elsewhere")).unwrap_err();
        assert!(outside.to_string().contains("is not under"), "{outside}");
        // A path that climbs out through `..` is judged where it lands.
        let climbing = workspace.join("target/../../elsewhere");
        assert!(candidate_in(&workspace, &climbing).is_err());
        // A directory is not a binary.
        assert!(candidate_in(&workspace, &workspace.join("target/debug")).is_err());
    }

    #[test]
    fn the_head_commit_is_read_from_the_git_files() {
        let dir = rb_testing::TestDir::new();
        let git = dir.join(".git");
        std::fs::create_dir_all(git.join("refs/heads")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            git.join("refs/heads/main"),
            "b077d6651234567890abcdef1234567890abcdef\n",
        )
        .unwrap();
        assert_eq!(head_commit(&dir).as_deref(), Some("b077d665"));
        std::fs::remove_file(git.join("refs/heads/main")).unwrap();
        std::fs::write(
            git.join("packed-refs"),
            "# pack-refs\nabcdef0123456789abcdef0123456789abcdef01 refs/heads/main\n",
        )
        .unwrap();
        assert_eq!(head_commit(&dir).as_deref(), Some("abcdef01"));
        // A worktree: `.git` is a file naming the worktree's git dir.
        let tree = dir.join("tree");
        std::fs::create_dir_all(git.join("worktrees/tree")).unwrap();
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(
            tree.join(".git"),
            format!("gitdir: {}\n", git.join("worktrees/tree").display()),
        )
        .unwrap();
        std::fs::write(git.join("worktrees/tree/commondir"), "../..\n").unwrap();
        std::fs::write(
            git.join("worktrees/tree/HEAD"),
            "1234567890abcdef1234567890abcdef12345678\n",
        )
        .unwrap();
        assert_eq!(head_commit(&tree).as_deref(), Some("12345678"));
    }
}
