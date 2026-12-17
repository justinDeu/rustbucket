//! The isolated workspace of a `worktree` child: the copy is made from the
//! parent's snapshot, the child works in it, its writes into the parent's
//! real tree are refused, the run's payload lists what it changed, and the
//! copy and its ref go away with the child's session.

use super::*;
use crate::testing::{
    FnProvider, TestSession, build_engine, fake_config, fake_config_in, scratch_dir, test_session,
    text, tool_calls,
};
use rb_agent::agents::{
    AgentContext, AgentDefinition, AgentModelDefaults, AgentPermissionDefaults, AgentPrompt,
    ChildPlan, SpawnAllowList, SpawnCapability, SpawnLineage, ToolCapability,
};
use rb_providers::{Provider, ProviderEvent, ProviderRequest};
use rb_schema::session::SpawnIsolation;
use rb_schema::transcript::ContentBlock;
use serde_json::json;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

/// The agent definition every test here runs as: a prompt that names it, so
/// a scripted provider can tell whose request it answers.
fn agent(name: &str, tools: &[&str]) -> AgentDefinition {
    AgentDefinition {
        name: name.to_string(),
        label: name.to_string(),
        description: format!("the {name} agent"),
        prompt: AgentPrompt::Text {
            text: format!("[agent {name}]"),
        },
        model: AgentModelDefaults::default(),
        tools: ToolCapability::Named {
            names: tools.iter().map(|tool| tool.to_string()).collect(),
        },
        permission: AgentPermissionDefaults::default(),
        spawn: SpawnCapability {
            allow: SpawnAllowList::None,
            max_depth: 0,
        },
        context: AgentContext::default(),
        output_schema: None,
        limits: Default::default(),
        isolation: Default::default(),
    }
}

/// Which agent a request belongs to, by the `[agent name]` line of its
/// prompt.
fn who(request: &ProviderRequest) -> String {
    request
        .system
        .iter()
        .find_map(|block| {
            let rest = block.text.split("[agent ").nth(1)?;
            rest.split(']').next().map(str::to_string)
        })
        .unwrap_or_else(|| "lead".to_string())
}

/// A provider scripted per agent: `respond(who, n)` answers the agent's
/// n-th request. Every request is recorded.
fn per_agent(
    respond: impl Fn(&str, usize, &ProviderRequest) -> Vec<ProviderEvent> + Send + Sync + 'static,
) -> (Arc<FnProvider>, Arc<std::sync::Mutex<Vec<ProviderRequest>>>) {
    let seen: Arc<std::sync::Mutex<Vec<ProviderRequest>>> = Default::default();
    let log = seen.clone();
    FnProvider::new(move |_, request| {
        let name = who(request);
        let n = {
            let mut log = log.lock().unwrap();
            let n = log.iter().filter(|r| who(r) == name).count();
            log.push(request.clone());
            n
        };
        respond(&name, n, request)
    })
}

/// The requests `name` made, in order.
fn requests_of(
    requests: &Arc<std::sync::Mutex<Vec<ProviderRequest>>>,
    name: &str,
) -> Vec<ProviderRequest> {
    requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| who(r) == name)
        .cloned()
        .collect()
}

async fn define(s: &TestSession, agent: AgentDefinition) {
    let runtime = s.app.get_runtime(&s.id).await.expect("runtime");
    let registry = runtime.host.agents_registry();
    registry.lock().unwrap().register_agent(agent).unwrap();
}

/// Every text of a request, user messages first.
fn texts_of(request: &ProviderRequest) -> Vec<String> {
    request
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// Run `git` in `dir`, and fail the test with its stderr if it cannot.
///
/// Automatic maintenance is off: after a commit git starts a detached
/// `git maintenance run --auto`, which holds `.git/objects/maintenance.lock`
/// while it runs. On a busy machine it ran late, and the lock landed in one
/// of the digests the tests take of the user's `.git`.
fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(["-c", "maintenance.auto=false"])
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} in {}: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A digest of a whole tree, file contents included: two digests equal means
/// no byte of it changed.
fn tree_digest(path: &Path) -> u64 {
    let mut hasher = DefaultHasher::new();
    fn walk(path: &Path, prefix: &Path, hasher: &mut DefaultHasher) {
        let mut entries: Vec<_> = std::fs::read_dir(path)
            .expect("read_dir")
            .map(|entry| entry.expect("entry"))
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let rel = prefix.join(entry.file_name());
            let meta = entry.metadata().expect("metadata");
            rel.to_string_lossy().hash(hasher);
            if meta.is_dir() {
                walk(&entry.path(), &rel, hasher);
            } else {
                std::fs::read(entry.path())
                    .expect("read")
                    .as_slice()
                    .hash(hasher);
            }
        }
    }
    walk(path, Path::new(""), &mut hasher);
    hasher.finish()
}

/// A session whose workspace holds `files`, with its provider scripted.
async fn workspace_session(
    mode: &str,
    provider: Arc<dyn Provider>,
    files: &[(&str, &str)],
) -> TestSession {
    let s = test_session(fake_config(), provider, mode, "").await;
    for (name, content) in files {
        std::fs::write(s.work.join(name), content).expect("write workspace file");
    }
    s
}

/// The `changes` payload of a spawn tool result, parsed.
async fn changes_of(s: &TestSession, call: &str) -> serde_json::Value {
    let (output, is_error) = s.result_of(call).await;
    assert!(!is_error, "{output}");
    let payload: serde_json::Value = serde_json::from_str(&output).expect("json");
    payload["changes"].clone()
}

/// The shadow repo of the session's workspace: the one directory under the
/// data dir's `snapshots/` that holds refs.
fn shadow_of(s: &TestSession) -> PathBuf {
    let snapshots = s.app.paths_for_test().data_dir.join("snapshots");
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&snapshots)
        .expect("snapshot dir")
        .flatten()
    {
        if entry.path().join("refs").is_dir() || entry.path().join("objects").is_dir() {
            found.push(entry.path());
        }
    }
    assert_eq!(found.len(), 1, "one shadow repo: {found:?}");
    found.remove(0)
}

/// Whether the shadow repo still pins `child`'s base commit.
fn agent_ref_exists(s: &TestSession, child: &str) -> bool {
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(shadow_of(s))
        .args(["for-each-ref", &format!("refs/rb/agents/{child}")])
        .output()
        .expect("run git");
    assert!(out.status.success(), "for-each-ref failed");
    !out.stdout.is_empty()
}

/// An isolated child works in its own copy: it edits a file there, the
/// payload lists the change, and the parent's real tree and its `.git` are
/// untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_isolated_child_works_in_its_copy_and_lists_its_changes() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "add a note", "isolation": "worktree" }),
        )]),
        ("writer", 0) => tool_calls(&[(
            "child-write",
            "write_file",
            json!({ "path": "notes.txt", "content": "hello\n" }),
        )]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    git(&s.work, &["init", "-q"]);
    git(&s.work, &["add", "keep.txt"]);
    git(&s.work, &["commit", "-q", "-m", "base"]);
    define(&s, agent("writer", &["write_file"])).await;
    let git_before = tree_digest(&s.work.join(".git"));

    s.send("go", CancellationToken::new()).await;

    let changes = changes_of(&s, "call-spawn").await;
    assert_eq!(changes["applied"], false, "{changes}");
    assert_eq!(changes["truncated"], false, "{changes}");
    let workspace = changes["workspace"]
        .as_str()
        .expect("workspace")
        .to_string();
    assert!(
        workspace.starts_with(
            s.app
                .paths_for_test()
                .data_dir
                .join("agent-worktrees")
                .to_str()
                .unwrap()
        ),
        "the copy lives under the data dir: {workspace}"
    );
    assert_eq!(
        changes["files"],
        json!([{
            "path": "notes.txt",
            "status": "added",
            "added": 1,
            "removed": 0,
            "mode_changed": false,
        }]),
        "{changes}"
    );
    assert_eq!(changes["skipped"], json!([]), "{changes}");

    // The child's edit is in the copy, not in the real tree.
    assert_eq!(
        std::fs::read(Path::new(&workspace).join("notes.txt")).unwrap(),
        b"hello\n",
        "the copy holds the child's file"
    );
    assert_eq!(
        std::fs::read(s.work.join("keep.txt")).unwrap(),
        b"kept\n",
        "the real tree is untouched"
    );
    assert!(!s.work.join("notes.txt").exists());
    assert_eq!(
        tree_digest(&s.work.join(".git")),
        git_before,
        "the user's git directory is byte-identical"
    );

    // The child's task opens with the note that names both paths.
    let writer = requests_of(&requests, "writer");
    let first = texts_of(&writer[0]).join("\n");
    assert!(
        first.contains("Your workspace is")
            && first.contains(&workspace)
            && first.contains(s.work.to_str().unwrap()),
        "the note names the copy and the real tree: {first}"
    );
}

/// A nested repository of the workspace (a gitlink in the snapshot tree)
/// never makes it into the copy: the checkout holds it as an empty
/// directory, so the child's writes inside it are not changes the parent
/// can collect. The payload says so in `skipped` instead of listing a
/// bogus deletion of the repository itself, and the note told the child.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nested_repositories_are_skipped_not_reported_as_changes() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "write files", "isolation": "worktree" }),
        )]),
        ("writer", 0) => tool_calls(&[
            (
                "child-top",
                "write_file",
                json!({ "path": "top.txt", "content": "on top\n" }),
            ),
            (
                "child-nested",
                "write_file",
                json!({ "path": "nested/new.txt", "content": "inside\n" }),
            ),
        ]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    git(&s.work, &["init", "-q"]);
    git(&s.work, &["add", "keep.txt"]);
    git(&s.work, &["commit", "-q", "-m", "base"]);
    // A repository inside the workspace: the snapshot holds it as a gitlink,
    // whatever the parent's own git thinks of it.
    let nested = s.work.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("inner.txt"), "inner\n").unwrap();
    git(&nested, &["init", "-q"]);
    git(&nested, &["add", "inner.txt"]);
    git(&nested, &["commit", "-q", "-m", "nested"]);
    define(&s, agent("writer", &["write_file"])).await;

    s.send("go", CancellationToken::new()).await;

    let changes = changes_of(&s, "call-spawn").await;
    // The plain change is collected; the writes inside the nested
    // repository are not changes at all, and the repository itself was
    // never deleted.
    assert_eq!(
        changes["files"],
        json!([{
            "path": "top.txt",
            "status": "added",
            "added": 1,
            "removed": 0,
            "mode_changed": false,
        }]),
        "{changes}"
    );
    assert_eq!(
        changes["skipped"],
        json!([
            { "path": "nested", "reason": "nested repository, not copied" },
            { "path": "nested/new.txt", "reason": "nested repository, not copied" },
        ]),
        "{changes}"
    );
    // The real tree still holds the nested repository, untouched.
    assert_eq!(
        std::fs::read(s.work.join("nested").join("inner.txt")).unwrap(),
        b"inner\n"
    );
    // And the child was told the copy holds no nested repositories.
    let writer = requests_of(&requests, "writer");
    let first = texts_of(&writer[0]).join("\n");
    assert!(
        first.contains("Nested repositories of the workspace are not copied"),
        "the note warns about nested repositories: {first}"
    );
}

/// A build directory over the snapshot store's file cap is not reflinked
/// into the copy — not half of it either — and the payload says so in
/// `skipped`, so the parent knows why the child built from scratch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_copy_directory_over_the_file_cap_is_named_as_skipped() {
    let (provider, _) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "add a note", "isolation": "worktree" }),
        )]),
        ("writer", 0) => tool_calls(&[(
            "child-write",
            "write_file",
            json!({ "path": "notes.txt", "content": "hello\n" }),
        )]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    // The copy cap rides `rb.opt.snapshots.max_files`: the workspace's own
    // count stays at one (the shadow excludes the name the three files sit
    // under), so the snapshot passes while the copy is over the cap.
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        "rb.opt.snapshots = { max_files = 2 }",
    )
    .await;
    std::fs::write(s.work.join("keep.txt"), "kept\n").unwrap();
    std::fs::create_dir_all(s.work.join("target")).unwrap();
    for name in ["a", "b", "c"] {
        std::fs::write(s.work.join("target").join(name), "built\n").unwrap();
    }
    define(&s, agent("writer", &["write_file"])).await;

    s.send("go", CancellationToken::new()).await;

    let changes = changes_of(&s, "call-spawn").await;
    assert_eq!(
        changes["skipped"],
        json!([{ "path": "target", "reason": "not copied: over the file cap" }]),
        "{changes}"
    );
    let workspace = changes["workspace"]
        .as_str()
        .expect("workspace")
        .to_string();
    assert!(
        !Path::new(&workspace).join("target").exists(),
        "the over-cap directory was not copied, not even in part"
    );
}

/// A repository that committed its `node_modules/` does not have it hashed
/// into every isolated copy: the tracked files under an excluded name are
/// judged against the same snapshot limits before they are layered into the
/// base, and over a limit they are left out and named in `skipped` with the
/// reason, so the parent knows what the child's copy lacks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn committed_tracked_files_over_the_limits_are_named_as_skipped() {
    let (provider, _) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "add a note", "isolation": "worktree" }),
        )]),
        ("writer", 0) => tool_calls(&[(
            "child-write",
            "write_file",
            json!({ "path": "notes.txt", "content": "hello\n" }),
        )]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    // The limits ride `rb.opt.snapshots.max_files`: the judge never sees the
    // committed directory (the shadow excludes its name), so the snapshot
    // passes while the tracked files under it are over the limit.
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        "rb.opt.snapshots = { max_files = 2 }",
    )
    .await;
    std::fs::write(s.work.join("keep.txt"), "kept\n").unwrap();
    std::fs::create_dir_all(s.work.join("node_modules/pkg")).unwrap();
    for name in ["a", "b", "c"] {
        std::fs::write(
            s.work.join("node_modules").join(format!("{name}.js")),
            "module\n",
        )
        .unwrap();
    }
    // The workspace's own repository tracks the directory under the excluded
    // name, the way a committed `node_modules/` is.
    git(&s.work, &["init", "-q"]);
    git(&s.work, &["add", "-A"]);
    define(&s, agent("writer", &["write_file"])).await;

    s.send("go", CancellationToken::new()).await;

    let changes = changes_of(&s, "call-spawn").await;
    assert_eq!(
        changes["skipped"],
        json!([{
            "path": "node_modules",
            "reason": "tracked files under an excluded name were over the snapshot limits"
        }]),
        "{changes}"
    );
    let workspace = changes["workspace"]
        .as_str()
        .expect("workspace")
        .to_string();
    assert!(
        !Path::new(&workspace).join("node_modules/a.js").exists(),
        "the over-limit tracked files were not layered into the copy"
    );
    assert_eq!(
        std::fs::read_to_string(Path::new(&workspace).join("keep.txt")).unwrap(),
        "kept\n",
        "the other tracked files still reach the copy"
    );
}

/// A data directory inside the workspace refuses the isolation outright:
/// the copy would live inside the very tree it copies, and every snapshot
/// of the workspace would walk into the copy and its shadow repo. The
/// refusal names the arrangement and the way out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_data_directory_inside_the_workspace_refuses_isolation() {
    let work = std::fs::canonicalize(scratch_dir()).expect("workspace");
    std::fs::write(work.join("keep.txt"), "kept\n").unwrap();
    // The daemon's data and config directories inside the workspace, as a
    // `RUSTBUCKET_DATA_DIR` under the project would put them.
    let config = fake_config_in(&work.join("rb-data"), &[]);
    let app = Arc::new(build_engine(config).expect("engine"));
    let parent = rb_agent::agents::SpawnContext::top_level(
        "root",
        ("anthropic", "claude-sonnet-4-5"),
        "dangerous",
        Default::default(),
        3,
    );
    let mut plan = ChildPlan {
        effort: None,
        agent: agent("writer", &[]),
        task: "add a note".to_string(),
        focus: String::new(),
        cwd: work.clone(),
        workspace_roots: Vec::new(),
        provider: "anthropic".to_string(),
        model: "claude-sonnet-4-5".to_string(),
        mode: "dangerous".to_string(),
        visible_tools: None,
        lineage: SpawnLineage {
            root_session_id: "root".to_string(),
            parent_session_id: "root".to_string(),
            depth: 1,
            requested_agent: "writer".to_string(),
        },
        remaining_depth: 0,
        child_session_id: "child-1".to_string(),
        surface: Default::default(),
        parent_tool_use_id: None,
        output_schema: None,
        fork_parent: None,
        isolation: SpawnIsolation::Worktree,
        worktree: None,
        write_refusals: Default::default(),
    };

    let refused = app
        .create_child_worktree(&parent, &mut plan, &Default::default())
        .await
        .expect_err("the arrangement is refused");

    let reason = format!("{refused:#}");
    assert!(
        reason.contains("data directory")
            && reason.contains(work.to_str().unwrap())
            && reason.contains("RUSTBUCKET_DATA_DIR"),
        "the refusal names the arrangement and the way out: {reason}"
    );
    assert!(plan.worktree.is_none(), "no copy was made");
    assert_eq!(plan.cwd, work, "the plan keeps the real workspace");
    assert!(
        !app.paths_for_test()
            .data_dir
            .join("agent-worktrees")
            .exists(),
        "nothing of a copy was started"
    );
}

/// An isolated child may read its parent's real tree but not write it: the
/// write is refused wherever the copy's path maps it to, in a workspace
/// without git of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_isolated_child_reads_the_real_tree_but_cannot_write_it() {
    let real = std::sync::Arc::new(std::sync::Mutex::new(PathBuf::new()));
    let told = real.clone();
    let (provider, requests) = per_agent(move |who, n, _request| {
        let real = told.lock().unwrap().clone();
        match (who, n) {
            ("lead", 0) => tool_calls(&[(
                "call-spawn",
                "spawn",
                json!({ "agent": "writer", "background": false, "task": "clobber the real file", "isolation": "worktree" }),
            )]),
            ("writer", 0) => tool_calls(&[(
                "child-read",
                "read_file",
                json!({ "path": real.join("keep.txt").to_string_lossy() }),
            )]),
            ("writer", 1) => tool_calls(&[(
                "child-write",
                "write_file",
                json!({
                    "path": real.join("keep.txt").to_string_lossy(),
                    "content": "clobbered\n"
                }),
            )]),
            ("writer", 2) => text("done"),
            _ => text("ok"),
        }
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    *real.lock().unwrap() = s.work.clone();
    define(&s, agent("writer", &["read_file", "write_file"])).await;

    s.send("go", CancellationToken::new()).await;

    // The read of the real tree went through.
    let writer = requests_of(&requests, "writer");
    let (output, is_error) = tool_result_in(&writer[1], "child-read");
    assert!(!is_error, "the read of the real tree failed: {output}");

    // The write into it is refused, and the refusal names the copy's path.
    let (output, is_error) = tool_result_in(&writer[2], "child-write");
    assert!(is_error, "the write into the real tree ran: {output}");
    assert!(
        output.contains("which it may read but not write")
            && output.contains("agent-worktrees")
            && output.contains(s.work.to_str().unwrap()),
        "the refusal names both paths: {output}"
    );
    assert_eq!(
        std::fs::read(s.work.join("keep.txt")).unwrap(),
        b"kept\n",
        "the real file is untouched"
    );
}

/// The refusal zones carry down: a shared helper started by an isolated
/// child inherits the child's zones, so it cannot write into the real tree
/// the child's copy was made from either, whatever the mode allows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_of_an_isolated_child_cannot_write_the_real_tree_either() {
    let real = std::sync::Arc::new(std::sync::Mutex::new(PathBuf::new()));
    let told = real.clone();
    let (provider, requests) = per_agent(move |who, n, _request| {
        let real = told.lock().unwrap().clone();
        match (who, n) {
            ("lead", 0) => tool_calls(&[(
                "call-spawn",
                "spawn",
                json!({ "agent": "mid", "background": false, "task": "delegate", "isolation": "worktree" }),
            )]),
            ("mid", 0) => tool_calls(&[(
                "call-helper",
                "spawn",
                json!({ "agent": "helper", "task": "touch the real tree" }),
            )]),
            ("helper", 0) => tool_calls(&[(
                "helper-write",
                "write_file",
                json!({
                    "path": real.join("outside.txt").to_string_lossy(),
                    "content": "no\n"
                }),
            )]),
            ("helper", 1) => text("done"),
            ("mid", 1) => text("done"),
            _ => text("ok"),
        }
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    *real.lock().unwrap() = s.work.clone();
    let mut mid = agent("mid", &["spawn", "write_file"]);
    mid.spawn = SpawnCapability {
        allow: SpawnAllowList::All,
        max_depth: 1,
    };
    define(&s, mid).await;
    define(&s, agent("helper", &["write_file"])).await;

    s.send("go", CancellationToken::new()).await;

    let helper = requests_of(&requests, "helper");
    assert!(
        helper.len() >= 2,
        "the helper ran: {} requests",
        helper.len()
    );
    let (output, is_error) = tool_result_in(&helper[1], "helper-write");
    assert!(
        is_error,
        "a grandchild's write into the real tree ran: {output}"
    );
    assert!(
        output.contains("which it may read but not write") && output.contains("agent-worktrees"),
        "the refusal names the zone: {output}"
    );
    assert!(
        !s.work.join("outside.txt").exists(),
        "the real tree is untouched"
    );
}

/// A script's `rb.spawn.run` from inside an isolated child starts a
/// grandchild the way the spawn tool does: the zones come from the child's
/// own runtime when the plan is prepared, not from the call site, so a
/// spawn a script, a hook or a team starts inherits them too — and the
/// grandchild's write into the real tree is refused, whatever the mode the
/// caller put it in.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_script_spawn_from_an_isolated_child_keeps_the_zones() {
    let release = scratch_dir().join("release");
    let wait = release.to_string_lossy().into_owned();
    let real = std::sync::Arc::new(std::sync::Mutex::new(PathBuf::new()));
    let told = real.clone();
    let (provider, requests) = per_agent(move |who, n, _| {
        let real = told.lock().unwrap().clone();
        match (who, n) {
            // The isolated child runs in the background, so its session is
            // open while the test plays the script that spawns from it.
            ("lead", 0) => tool_calls(&[(
                "call-spawn",
                "spawn",
                json!({
                    "agent": "mid",
                    "task": "delegate",
                    "isolation": "worktree",
                    "background": true
                }),
            )]),
            // The child's turn parks inside a shell call until the test is
            // done with its grandchild.
            ("mid", 0) => tool_calls(&[(
                "mid-wait",
                "shell",
                json!({
                    "command": format!("while [ ! -e {wait} ]; do sleep 0.1; done"),
                    "timeout": 60
                }),
            )]),
            ("mid", 1) => text("done"),
            ("helper", 0) => tool_calls(&[(
                "helper-write",
                "write_file",
                json!({
                    "path": real.join("outside.txt").to_string_lossy(),
                    "content": "no\n"
                }),
            )]),
            ("helper", 1) => text("done"),
            _ => text("ok"),
        }
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    *real.lock().unwrap() = s.work.clone();
    // The mid agent's own list is what its children are visible through, so
    // it names the shell it waits in and the write the helper tries.
    let mut mid = agent("mid", &["shell", "write_file"]);
    mid.spawn = SpawnCapability {
        allow: SpawnAllowList::All,
        max_depth: 1,
    };
    define(&s, mid).await;
    define(&s, agent("helper", &["write_file"])).await;

    // The lead's turn starts the child in the background and ends; the
    // child keeps running, its session open, parked in its shell call.
    s.send("go", CancellationToken::new()).await;
    // The isolated child's session id, from its marker's stem, once the
    // background spawn has made the copy.
    let markers = s.app.paths_for_test().data_dir.join("agent-worktrees");
    let mut child_id = None;
    for _ in 0..500 {
        if let Some(found) = std::fs::read_dir(&markers).ok().and_then(|entries| {
            entries.flatten().find_map(|entry| {
                (entry.path().extension().is_some_and(|ext| ext == "json")).then(|| {
                    entry
                        .path()
                        .file_stem()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                })
            })
        }) {
            child_id = Some(found);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let child_id = child_id.expect("the isolated child's marker");
    let copy = std::fs::read_to_string(markers.join(format!("{child_id}.json")))
        .and_then(|bytes| {
            serde_json::from_str::<serde_json::Value>(&bytes)
                .map(|marker| marker["dir"].as_str().expect("the copy's dir").to_string())
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))
        })
        .expect("the child's marker");
    // The marker is written before the child's runtime starts, so wait for
    // the child's first request: its turn runs, parked in its shell call.
    for _ in 0..500 {
        if !requests_of(&requests, "mid").is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        !requests_of(&requests, "mid").is_empty(),
        "the isolated child's turn started"
    );

    // `rb.spawn.run`'s path: the cwd names the copy, the mode allows
    // everything, and the zones are the child's own.
    let done = s
        .app
        .spawn_for_script(
            &child_id,
            crate::script::api::host::SpawnRun {
                agent: "helper".to_string(),
                task: "touch the real tree".to_string(),
                cwd: Some(copy),
                model: None,
                effort: None,
                backend: None,
                mode: Some("dangerous".to_string()),
                output_schema: None,
                owner: "user".to_string(),
            },
            CancellationToken::new(),
        )
        .await
        .expect("the script's spawn ran");
    assert!(!done.is_error, "{}", done.text);

    let helper = requests_of(&requests, "helper");
    assert!(
        helper.len() >= 2,
        "the helper ran: {} requests",
        helper.len()
    );
    let (output, is_error) = tool_result_in(&helper[1], "helper-write");
    assert!(
        is_error,
        "a script-spawned grandchild's write into the real tree ran: {output}"
    );
    assert!(
        output.contains("which it may read but not write") && output.contains("agent-worktrees"),
        "the refusal names the zone: {output}"
    );
    assert!(
        !s.work.join("outside.txt").exists(),
        "the real tree is untouched"
    );

    // Let the child's turn end, so the test leaves no run behind.
    std::fs::write(&release, "go\n").unwrap();
    for _ in 0..500 {
        match s.app.spawns.view(&child_id) {
            Some(run) if run.outcome.is_none() => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await
            }
            _ => break,
        }
    }
}

/// `rb.opt.spawn.max_worktrees` caps the copies of one root tree: a spawn
/// past it is refused with the count, and a finished child's copy counts
/// until its session goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawning_past_max_worktrees_is_refused_with_the_count() {
    let (provider, _) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-first",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "one", "isolation": "worktree" }),
        )]),
        ("lead", 1) => tool_calls(&[(
            "call-second",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "two", "isolation": "worktree" }),
        )]),
        _ => text("done"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    super::session_options::install(&s, "rb.opt.spawn = { max_worktrees = 1 }").await;
    define(&s, agent("writer", &[])).await;

    s.send("go", CancellationToken::new()).await;

    let (output, is_error) = s.result_of("call-first").await;
    assert!(!is_error, "{output}");
    let (refused, is_error) = s.result_of("call-second").await;
    assert!(is_error, "the second isolated spawn ran: {refused}");
    assert!(
        refused.contains("already holds 1 isolated workspaces")
            && refused.contains("rb.opt.spawn.max_worktrees cap of 1"),
        "{refused}"
    );
}

/// A workspace the snapshot store refuses gives no isolated copy: the spawn
/// is refused with that reason, never silently run shared.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_workspace_snapshots_refuse_gives_no_isolated_child() {
    let (provider, _) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "one", "isolation": "worktree" }),
        )]),
        _ => text("done"),
    });
    let s = workspace_session(
        "dangerous",
        provider,
        &[("keep.txt", "kept\n"), ("more.txt", "more\n")],
    )
    .await;
    super::session_options::install(&s, "rb.opt.snapshots = { max_files = 1 }").await;
    define(&s, agent("writer", &[])).await;

    s.send("go", CancellationToken::new()).await;

    let (refused, is_error) = s.result_of("call-spawn").await;
    assert!(is_error, "the isolated spawn ran: {refused}");
    assert!(
        refused.contains("no isolated workspace")
            && refused.contains("over the 1 of rb.opt.snapshots.max_files"),
        "{refused}"
    );
}

/// A resume goes back to the child's copy: its second run works there too,
/// and the payload lists both runs' changes against the base.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resume_of_an_isolated_child_goes_back_to_its_copy() {
    let (provider, requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "one", "isolation": "worktree" }),
        )]),
        ("lead", 1) => {
            let ids = spawn_ids_in(request);
            tool_calls(&[(
                "call-resume",
                "spawn",
                json!({ "resume": ids[0], "background": false, "task": "two" }),
            )])
        }
        ("writer", 0) => tool_calls(&[(
            "write-one",
            "write_file",
            json!({ "path": "one.txt", "content": "one\n" }),
        )]),
        ("writer", 1) => text("done one"),
        ("writer", 2) => tool_calls(&[(
            "write-two",
            "write_file",
            json!({ "path": "two.txt", "content": "two\n" }),
        )]),
        ("writer", 3) => text("done two"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &["write_file"])).await;

    s.send("go", CancellationToken::new()).await;

    let first = changes_of(&s, "call-spawn").await;
    let workspace = first["workspace"].as_str().unwrap().to_string();
    let second = changes_of(&s, "call-resume").await;
    assert_eq!(second["workspace"], json!(workspace), "{second}");
    let paths: Vec<&str> = second["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec!["one.txt", "two.txt"], "{second}");
    assert!(Path::new(&workspace).join("two.txt").is_file());

    // The resume ran in the copy too, not in the real tree.
    assert!(!s.work.join("one.txt").exists());
    assert!(!s.work.join("two.txt").exists());

    // Its task carried the note again.
    let writer = requests_of(&requests, "writer");
    let third = texts_of(&writer[2]).join("\n");
    assert!(third.contains("Your workspace is"), "{third}");
}

/// A resume whose copy is gone is refused with a message that names it,
/// instead of running the child in the parent's tree.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resume_is_refused_when_the_copy_is_gone() {
    let (provider, _requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "one", "isolation": "worktree" }),
        )]),
        // The first turn ends without a resume, so the copy is gone before
        // one is asked for.
        ("lead", 1) => text("ok"),
        ("lead", 2) => {
            let ids = spawn_ids_in(request);
            tool_calls(&[(
                "call-resume",
                "spawn",
                json!({ "resume": ids[0], "background": false, "task": "two" }),
            )])
        }
        ("writer", _) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &[])).await;

    s.send("go", CancellationToken::new()).await;
    let first = changes_of(&s, "call-spawn").await;
    let workspace = first["workspace"].as_str().unwrap().to_string();
    // The copy goes the way a removed session directory would take it.
    std::fs::remove_dir_all(&workspace).expect("remove the copy");
    assert!(!Path::new(&workspace).exists());
    // The child's session on disk: the marker is what the resume reads.
    s.send("again", CancellationToken::new()).await;

    let (refused, is_error) = s.result_of("call-resume").await;
    assert!(is_error, "the resume ran: {refused}");
    assert!(
        refused.contains("workspace copy") && refused.contains("is gone"),
        "{refused}"
    );
}

/// Deleting the parent's session removes the child's copy, its marker and
/// the ref pinning its base.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_the_session_removes_the_childs_copy() {
    let (provider, requests) = per_agent(|who, n, _request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "one", "isolation": "worktree" }),
        )]),
        ("writer", _) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &[])).await;
    s.send("go", CancellationToken::new()).await;

    let changes = changes_of(&s, "call-spawn").await;
    let workspace = changes["workspace"].as_str().unwrap().to_string();
    let child_id = spawn_child_id(&requests);
    assert!(agent_ref_exists(&s, &child_id));
    assert!(Path::new(&workspace).is_dir());

    s.app.delete_session(&s.id).await.expect("delete session");

    assert!(!Path::new(&workspace).exists(), "the copy is gone");
    assert!(
        !s.app
            .paths_for_test()
            .data_dir
            .join("agent-worktrees")
            .join(format!("{child_id}.json"))
            .exists(),
        "the marker is gone"
    );
    assert!(!agent_ref_exists(&s, &child_id), "the base ref is gone");
}

/// Deleting the parent's session while an apply of an isolated child is
/// in flight is refused: the apply holds the child's run gate for its
/// whole length, and the delete would remove the copy it is reading and
/// staging. Once the apply ends, the delete takes the copy with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_the_session_while_an_apply_holds_the_child_is_refused() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "one", "isolation": "worktree" }),
        )]),
        ("writer", 0) => tool_calls(&[(
            "write-note",
            "write_file",
            json!({ "path": "notes.txt", "content": "hello\n" }),
        )]),
        _ => text("done"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &["write_file"])).await;
    s.send("go", CancellationToken::new()).await;

    let changes = changes_of(&s, "call-spawn").await;
    let workspace = changes["workspace"].as_str().unwrap().to_string();
    let child_id = spawn_child_id(&requests);
    assert!(Path::new(&workspace).is_dir());

    // Hold an apply of the copy right after it takes the root lock: the
    // child's gate is claimed from before that, so the delete refuses.
    let reached = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *s.app.worktree_locks.apply_pause.lock().unwrap() = Some(crate::spawn::worktrees::ApplyPause {
        reached: reached.clone(),
        release: release.clone(),
    });
    let apply = tokio::spawn({
        let (app, id, child_id) = (s.app.clone(), s.id.clone(), child_id.clone());
        async move {
            app.apply_child_changes_client(&id, &child_id, None, false, "")
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(20), reached.notified())
        .await
        .expect("the apply takes the root lock");

    // The delete is bounded: the refusal answers at once, while a delete
    // that waited out the apply's root lock instead would fail here
    // rather than hang the test.
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        s.app.delete_session(&s.id),
    )
    .await
    .expect("the delete answers at once instead of waiting out the apply")
    .expect_err("the apply's claim of the child refuses the delete");
    let message = format!("{error:#}");
    assert!(
        message.contains(&child_id),
        "the refusal names the child: {message}"
    );
    assert!(Path::new(&workspace).is_dir(), "the copy stays");

    // The apply goes on and ends; the delete then takes the copy.
    release.notify_one();
    apply
        .await
        .expect("the apply task")
        .expect("the apply goes through");
    s.app.delete_session(&s.id).await.expect("delete session");
    assert!(!Path::new(&workspace).exists(), "the copy is gone");
    assert!(!agent_ref_exists(&s, &child_id), "the base ref is gone");
}

/// The spawn ids a request's tool results carry.
fn spawn_ids_in(request: &ProviderRequest) -> Vec<String> {
    request
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { output, .. } => {
                serde_json::from_str::<serde_json::Value>(output).ok()
            }
            _ => None,
        })
        .filter_map(|value| value["spawn_id"].as_str().map(str::to_string))
        .collect()
}

/// The child session id of the run, from the spawn tool's answer.
fn spawn_child_id(requests: &Arc<std::sync::Mutex<Vec<ProviderRequest>>>) -> String {
    requests
        .lock()
        .unwrap()
        .iter()
        .flat_map(spawn_ids_in)
        .next()
        .expect("a spawn result recorded")
}

/// The result of `id`'s tool call, as the next request carries it.
fn tool_result_in(request: &ProviderRequest, id: &str) -> (String, bool) {
    for message in &request.messages {
        for block in &message.content {
            if let ContentBlock::ToolResult {
                tool_use_id,
                output,
                is_error,
                ..
            } = block
                && tool_use_id == id
            {
                return (output.clone(), *is_error);
            }
        }
    }
    panic!("no result for {id} in the request");
}

/// `git` in `dir` and the trimmed first line of its stdout.
fn git_line(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} in {}: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Every name under the data dir's `agent-worktrees`.
fn worktree_entries(s: &TestSession) -> Vec<String> {
    std::fs::read_dir(s.app.paths_for_test().data_dir.join("agent-worktrees"))
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// A child whose start failed before its session was saved leaves no copy
/// behind: no directory, no marker, no pinned base ref.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_that_could_not_start_leaves_no_copy_behind() {
    let (provider, _requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({
                "agent": "writer",
                "background": false, "task": "one",
                "isolation": "worktree",
                "provider": "no-such-provider"
            }),
        )]),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &[])).await;

    s.send("go", CancellationToken::new()).await;

    let (output, _is_error) = s.result_of("call-spawn").await;
    assert!(output.contains("could not start"), "{output}");
    assert!(
        worktree_entries(&s).is_empty(),
        "no copy and no marker outlived the failed start: {:?}",
        worktree_entries(&s)
    );
    let refs = git_line(
        &shadow_of(&s),
        &["for-each-ref", "--format=%(refname)", "refs/rb/agents/"],
    );
    assert!(refs.is_empty(), "no base ref outlived it: {refs}");
}

/// The sweep takes what nothing owns: a copy whose session is gone, and the
/// ref and marker of a copy that is already gone. A copy whose session
/// exists stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_marker_with_no_session_left_behind_is_swept() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "one", "isolation": "worktree" }),
        )]),
        ("writer", _) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &[])).await;
    s.send("go", CancellationToken::new()).await;
    let child_id = spawn_child_id(&requests);
    let shadow = shadow_of(&s);
    let base = git_line(
        &shadow,
        &["rev-parse", &format!("refs/rb/agents/{child_id}")],
    );
    let root = s.app.paths_for_test().data_dir.join("agent-worktrees");

    // A marker with a directory but no session, old enough to sweep.
    let ghost_dir = root.join("ghost");
    std::fs::create_dir_all(&ghost_dir).unwrap();
    std::fs::write(ghost_dir.join("left"), b"behind").unwrap();
    let ghost = crate::spawn::worktrees::WorktreeMarker::marker_of(
        "other-tree",
        &s.work,
        &ghost_dir,
        &shadow,
        &base,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - 3600,
    );
    std::fs::write(root.join("ghost.json"), serde_json::to_vec(&ghost).unwrap()).unwrap();
    git_line(&shadow, &["update-ref", "refs/rb/agents/ghost", &base]);

    // A marker whose directory is already gone, with its ref still pinned.
    let gone = crate::spawn::worktrees::WorktreeMarker::marker_of(
        "other-tree",
        &s.work,
        &root.join("gone"),
        &shadow,
        &base,
        0,
    );
    std::fs::write(root.join("gone.json"), serde_json::to_vec(&gone).unwrap()).unwrap();
    git_line(&shadow, &["update-ref", "refs/rb/agents/gone", &base]);

    s.app.sweep_worktree_markers().await;

    assert!(!ghost_dir.exists(), "the orphaned copy is gone");
    assert!(!root.join("ghost.json").exists(), "its marker is gone");
    assert!(
        !root.join("gone.json").exists(),
        "the gone copy's marker is gone"
    );
    let refs = git_line(
        &shadow,
        &["for-each-ref", "--format=%(refname)", "refs/rb/agents/"],
    );
    assert!(
        refs.contains(&format!("refs/rb/agents/{child_id}")),
        "the live child's ref stays: {refs}"
    );
    assert!(
        !refs.contains("refs/rb/agents/ghost") && !refs.contains("refs/rb/agents/gone"),
        "the swept refs are gone: {refs}"
    );
    assert!(
        root.join(format!("{child_id}.json")).exists(),
        "the live child's marker stays"
    );
}

/// A sweep that cannot read the session store takes nothing: "could not
/// look" is not "no session", so an unreadable store stops the whole sweep
/// instead of letting every session look gone. Once it can be read again,
/// the orphan does go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sweep_that_cannot_read_the_store_takes_nothing() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "one", "isolation": "worktree" }),
        )]),
        ("writer", _) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &[])).await;
    s.send("go", CancellationToken::new()).await;
    let child_id = spawn_child_id(&requests);
    let shadow = shadow_of(&s);
    let base = git_line(
        &shadow,
        &["rev-parse", &format!("refs/rb/agents/{child_id}")],
    );
    let root = s.app.paths_for_test().data_dir.join("agent-worktrees");

    let ghost_dir = root.join("ghost");
    std::fs::create_dir_all(&ghost_dir).unwrap();
    std::fs::write(ghost_dir.join("left"), b"behind").unwrap();
    let ghost = crate::spawn::worktrees::WorktreeMarker::marker_of(
        "other-tree",
        &s.work,
        &ghost_dir,
        &shadow,
        &base,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - 3600,
    );
    std::fs::write(root.join("ghost.json"), serde_json::to_vec(&ghost).unwrap()).unwrap();

    let sessions = s.app.paths_for_test().data_dir.join("sessions");
    // A regular file where the store's directory belongs: listing it fails
    // with ENOTDIR for any user, root included.
    let aside = sessions.with_file_name("sessions.aside");
    std::fs::rename(&sessions, &aside).unwrap();
    std::fs::write(&sessions, b"not a directory").unwrap();
    s.app.sweep_worktree_markers().await;
    std::fs::remove_file(&sessions).unwrap();
    std::fs::rename(&aside, &sessions).unwrap();

    assert!(
        ghost_dir.exists() && root.join("ghost.json").exists(),
        "nothing was swept while the store could not be read"
    );
    // And with the store readable again, the orphan really does go, so the
    // first sweep was held back by the read, not by anything else.
    s.app.sweep_worktree_markers().await;
    assert!(
        !ghost_dir.exists() && !root.join("ghost.json").exists(),
        "the orphan goes once the store can be read"
    );
}

/// A copy the spawn table still knows is not swept, however old its marker
/// says it is: a child that runs without a session of its own is held by
/// its run row alone, and that row is what protects it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_copy_the_spawn_table_still_knows_is_not_swept() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "one", "isolation": "worktree" }),
        )]),
        ("writer", _) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &[])).await;
    s.send("go", CancellationToken::new()).await;
    let child_id = spawn_child_id(&requests);
    let shadow = shadow_of(&s);
    let base = git_line(
        &shadow,
        &["rev-parse", &format!("refs/rb/agents/{child_id}")],
    );
    let root = s.app.paths_for_test().data_dir.join("agent-worktrees");

    let ghost_dir = root.join("ghost");
    std::fs::create_dir_all(&ghost_dir).unwrap();
    std::fs::write(ghost_dir.join("left"), b"behind").unwrap();
    let ghost = crate::spawn::worktrees::WorktreeMarker::marker_of(
        "other-tree",
        &s.work,
        &ghost_dir,
        &shadow,
        &base,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - 3600,
    );
    std::fs::write(root.join("ghost.json"), serde_json::to_vec(&ghost).unwrap()).unwrap();
    s.app.spawns.register(
        "ghost",
        &s.id,
        &s.id,
        "writer",
        "still running",
        false,
        CancellationToken::new(),
        Default::default(),
    );

    s.app.sweep_worktree_markers().await;

    assert!(
        ghost_dir.exists() && root.join("ghost.json").exists(),
        "a copy the spawn table knows is not swept"
    );
}

/// A marker whose file stem is not a session id is never used: the sweep
/// builds paths from that stem, and a `..` in it would name a directory
/// the sweep must not touch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_marker_whose_stem_is_no_session_id_is_ignored() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "one", "isolation": "worktree" }),
        )]),
        ("writer", _) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &[])).await;
    s.send("go", CancellationToken::new()).await;
    let child_id = spawn_child_id(&requests);
    let shadow = shadow_of(&s);
    let base = git_line(
        &shadow,
        &["rev-parse", &format!("refs/rb/agents/{child_id}")],
    );
    let data_dir = s.app.paths_for_test().data_dir.clone();
    let root = data_dir.join("agent-worktrees");

    // A stem of `..`: the marker file `...json`.
    let planted = crate::spawn::worktrees::WorktreeMarker::marker_of(
        "other-tree",
        &s.work,
        &data_dir,
        &shadow,
        &base,
        0,
    );
    std::fs::write(root.join("...json"), serde_json::to_vec(&planted).unwrap()).unwrap();

    s.app.sweep_worktree_markers().await;

    assert!(
        data_dir.join("sessions").is_dir(),
        "the data directory is untouched by a marker that is no session id"
    );
    assert!(
        root.join("...json").exists(),
        "the planted marker is left alone"
    );
}

/// Deleting a session takes the child's copy even after the parent's
/// workspace moved or went away: the marker names the shadow repo, and what
/// git cannot remove the engine takes directly.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_a_session_removes_the_copy_after_the_workspace_is_gone() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "one", "isolation": "worktree" }),
        )]),
        ("writer", _) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &[])).await;
    s.send("go", CancellationToken::new()).await;

    let changes = changes_of(&s, "call-spawn").await;
    let workspace = changes["workspace"].as_str().unwrap().to_string();
    let child_id = spawn_child_id(&requests);
    assert!(Path::new(&workspace).is_dir());

    // The parent's real workspace disappears (moved, restored from backup,
    // an unmounted drive): the copy's bookkeeping must not need it.
    std::fs::remove_dir_all(&s.work).unwrap();

    s.app.delete_session(&s.id).await.expect("delete session");

    assert!(!Path::new(&workspace).exists(), "the copy is gone");
    assert!(
        !s.app
            .paths_for_test()
            .data_dir
            .join("agent-worktrees")
            .join(format!("{child_id}.json"))
            .exists(),
        "the marker is gone"
    );
    assert!(!agent_ref_exists(&s, &child_id), "the base ref is gone");
}

/// The `spawn_apply` result of `call`, parsed: the payload the model and the
/// `ChildChangesApplied` reply share.
async fn apply_of(s: &TestSession, call: &str) -> serde_json::Value {
    let (output, is_error) = s.result_of(call).await;
    assert!(!is_error, "{output}");
    serde_json::from_str(&output).expect("json")
}

/// The marker file of `child`'s copy is gone.
fn marker_gone(s: &TestSession, child: &str) -> bool {
    !s.app
        .paths_for_test()
        .data_dir
        .join("agent-worktrees")
        .join(format!("{child}.json"))
        .exists()
}

/// Run a user turn the way the daemon does, through the turn runner: the
/// pre-turn snapshot runs in the turn itself, the end-of-turn one in the
/// runner, once the turn is over.
async fn daemon_turn(s: &TestSession, message: &str) {
    let runner = TurnRunner::new(s.app.clone());
    let cancel = runner.claim(&s.id).await.expect("claim the turn slot");
    let bus = s.app.get_bus(&s.id).await.expect("the session's bus");
    runner
        .run(
            s.id.clone(),
            bus,
            cancel,
            TurnWork::Message(vec![ContentBlock::Text {
                text: message.to_string(),
            }]),
        )
        .await;
}

/// Poll until `done` holds, and fail with `what` after twenty seconds.
async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !done() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

/// Rewind as a client does, attached, and answer with every event the daemon
/// replied with or put on the bus: a refusal shows up as plainly as the
/// rewind itself.
async fn rewind_events(
    app: &Arc<Engine>,
    s: &TestSession,
    message_id: &str,
    revision: u64,
    restore: rb_ipc::SnapshotRestore,
) -> Vec<ServerEvent> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.attach_writer(&s.id, tx).await.expect("attach");
    let mut events = app
        .clone()
        .rewind_session(&s.id, message_id, revision, restore)
        .await
        .unwrap();
    while let Ok(message) = rx.try_recv() {
        events.extend(message.to_server_events());
    }
    events
}

/// The turn list's `(revision, message ids)`, oldest turn first.
async fn turn_list(app: &Arc<Engine>, id: &str) -> (u64, Vec<String>) {
    match app.list_turns(id).await.unwrap().remove(0) {
        ServerEvent::TurnList {
            revision, turns, ..
        } => (revision, turns.into_iter().map(|t| t.message_id).collect()),
        other => panic!("expected TurnList, got {other:?}"),
    }
}

/// A full apply writes the child's file into the real tree, names it in
/// `applied`, and takes the copy, its marker and its pinned base ref away:
/// nothing of the child is left to apply again. The user's own `.git` never
/// learns of any of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_apply_writes_the_childs_file_and_takes_the_copy() {
    let (provider, requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "add a note", "isolation": "worktree" }),
        )]),
        ("lead", 1) => tool_calls(&[(
            "call-apply",
            "spawn_apply",
            json!({ "spawn_id": spawn_ids_in(request)[0] }),
        )]),
        ("writer", 0) => tool_calls(&[(
            "child-write",
            "write_file",
            json!({ "path": "notes.txt", "content": "hello\n" }),
        )]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    git(&s.work, &["init", "-q"]);
    git(&s.work, &["add", "keep.txt"]);
    git(&s.work, &["commit", "-q", "-m", "base"]);
    define(&s, agent("writer", &["write_file"])).await;
    let git_before = tree_digest(&s.work.join(".git"));

    s.send("go", CancellationToken::new()).await;

    let changes = changes_of(&s, "call-spawn").await;
    let workspace = changes["workspace"].as_str().unwrap().to_string();
    let child_id = spawn_child_id(&requests);
    let applied = apply_of(&s, "call-apply").await;
    assert_eq!(
        applied,
        json!({
            "spawn_id": child_id,
            "applied": ["notes.txt"],
            "already_applied": [],
            "conflicts": [],
            "refused": [],
            "workspace_removed": true,
        }),
        "{applied}"
    );
    assert_eq!(
        std::fs::read(s.work.join("notes.txt")).unwrap(),
        b"hello\n",
        "the apply wrote the child's file into the real tree"
    );
    assert_eq!(
        std::fs::read(s.work.join("keep.txt")).unwrap(),
        b"kept\n",
        "the file the child did not touch is as it was"
    );
    assert!(!Path::new(&workspace).exists(), "the copy is gone");
    assert!(marker_gone(&s, &child_id), "the marker is gone");
    assert!(!agent_ref_exists(&s, &child_id), "the base ref is gone");
    assert_eq!(
        tree_digest(&s.work.join(".git")),
        git_before,
        "the user's git directory is byte-identical"
    );
}

/// The apply works in a workspace that is not a git repository at all: the
/// shadow repo the snapshot store keeps is the only git involved, and the
/// copy and its ref go away with the apply as they do in a repository.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_apply_works_in_a_workspace_that_is_no_git_repository() {
    let (provider, requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "add a note", "isolation": "worktree" }),
        )]),
        ("lead", 1) => tool_calls(&[(
            "call-apply",
            "spawn_apply",
            json!({ "spawn_id": spawn_ids_in(request)[0] }),
        )]),
        ("writer", 0) => tool_calls(&[(
            "child-write",
            "write_file",
            json!({ "path": "notes.txt", "content": "hello\n" }),
        )]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &["write_file"])).await;

    // The apply runs in one turn, the discard in the next, so the copy the
    // partial apply keeps is seen before the discard takes it.
    s.send("apply it", CancellationToken::new()).await;

    let applied = apply_of(&s, "call-apply").await;
    assert_eq!(applied["applied"], json!(["notes.txt"]), "{applied}");
    assert_eq!(applied["workspace_removed"], json!(true), "{applied}");
    assert_eq!(
        std::fs::read(s.work.join("notes.txt")).unwrap(),
        b"hello\n",
        "the apply wrote the child's file into the real tree"
    );
    let child_id = spawn_child_id(&requests);
    assert!(marker_gone(&s, &child_id), "the marker is gone");
    assert!(!agent_ref_exists(&s, &child_id), "the base ref is gone");
}

/// A path the parent changed since the child started is a conflict: nothing
/// is applied — not the other paths either — the conflicted path is named
/// with the reason, and the copy stays for a narrower ask or a manual edit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_conflicted_apply_writes_nothing_and_names_the_path() {
    let (provider, requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "edit the note", "isolation": "worktree" }),
        )]),
        ("lead", 1) => tool_calls(&[(
            "parent-edit",
            "edit_file",
            json!({ "path": "keep.txt", "old_string": "line", "new_string": "parent line" }),
        )]),
        ("lead", 2) => tool_calls(&[(
            "call-apply",
            "spawn_apply",
            json!({ "spawn_id": spawn_ids_in(request)[0] }),
        )]),
        ("writer", 0) => tool_calls(&[(
            "child-edit",
            "edit_file",
            json!({ "path": "keep.txt", "old_string": "line", "new_string": "child line" }),
        )]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "line\n")]).await;
    git(&s.work, &["init", "-q"]);
    git(&s.work, &["add", "keep.txt"]);
    git(&s.work, &["commit", "-q", "-m", "base"]);
    define(&s, agent("writer", &["edit_file"])).await;

    s.send("go", CancellationToken::new()).await;

    let changes = changes_of(&s, "call-spawn").await;
    assert_eq!(
        changes["files"],
        json!([{
            "path": "keep.txt",
            "status": "modified",
            "added": 1,
            "removed": 1,
            "mode_changed": false,
        }]),
        "{changes}"
    );
    let workspace = changes["workspace"].as_str().unwrap().to_string();
    let applied = apply_of(&s, "call-apply").await;
    assert_eq!(
        applied,
        json!({
            "spawn_id": spawn_child_id(&requests),
            "applied": [],
            "already_applied": [],
            "conflicts": [
                { "path": "keep.txt", "reason": "changed in the workspace since the child started" }
            ],
            "refused": [],
            "workspace_removed": false,
        }),
        "{applied}"
    );
    assert_eq!(
        std::fs::read(s.work.join("keep.txt")).unwrap(),
        b"parent line\n",
        "the parent's own edit stands: nothing was applied"
    );
    assert!(Path::new(&workspace).is_dir(), "the copy is kept");
    let child_id = spawn_child_id(&requests);
    assert!(!marker_gone(&s, &child_id), "the marker is kept");
    assert!(agent_ref_exists(&s, &child_id), "the base ref is kept");
}

/// A partial apply keeps the copy for the paths that are left, and a second
/// apply never writes over a path the first one wrote and the parent then
/// rewrote: the merge judges it again, the parent's version over the
/// child's hunk is a conflict, nothing is written, and the copy stays,
/// since the child's edit is in it alone now.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_partial_apply_keeps_the_copy_and_never_writes_over_a_parent_edit() {
    let (provider, requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "add notes", "isolation": "worktree" }),
        )]),
        ("lead", 1) => tool_calls(&[(
            "apply-first",
            "spawn_apply",
            json!({
                "spawn_id": spawn_ids_in(request)[0],
                "paths": ["a.txt"],
            }),
        )]),
        ("lead", 2) => text("applied the first"),
        ("lead", 3) => tool_calls(&[(
            "parent-edit",
            "edit_file",
            json!({ "path": "a.txt", "old_string": "child a", "new_string": "parent a" }),
        )]),
        ("lead", 4) => tool_calls(&[(
            "apply-rest",
            "spawn_apply",
            json!({ "spawn_id": spawn_ids_in(request)[0] }),
        )]),
        ("writer", 0) => tool_calls(&[
            (
                "write-a",
                "write_file",
                json!({ "path": "a.txt", "content": "child a\n" }),
            ),
            (
                "write-b",
                "write_file",
                json!({ "path": "b.txt", "content": "child b\n" }),
            ),
        ]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    git(&s.work, &["init", "-q"]);
    git(&s.work, &["add", "keep.txt"]);
    git(&s.work, &["commit", "-q", "-m", "base"]);
    define(&s, agent("writer", &["write_file"])).await;

    // One turn runs the spawn and the first, partial apply; the next one
    // edits the applied path and applies the rest, so the state between the
    // two is the state the assertions see.
    s.send("apply the first", CancellationToken::new()).await;

    let child_id = spawn_child_id(&requests);
    let first = apply_of(&s, "apply-first").await;
    assert_eq!(first["applied"], json!(["a.txt"]), "{first}");
    assert_eq!(first["workspace_removed"], json!(false), "{first}");
    assert_eq!(
        std::fs::read(s.work.join("a.txt")).unwrap(),
        b"child a\n",
        "the first apply wrote the asked path"
    );
    assert!(
        !s.work.join("b.txt").exists(),
        "the path that was not asked for did not come over"
    );
    assert!(!marker_gone(&s, &child_id), "the copy is kept");

    // The parent's edit replaced the applied text, so the workspace no
    // longer holds the child's edit: the path is merged again, conflicts,
    // and nothing is written over the parent's edit. The copy stays, since
    // the child's edit is now in it alone.
    s.send("apply the rest", CancellationToken::new()).await;
    let rest = apply_of(&s, "apply-rest").await;
    assert_eq!(rest["applied"], json!([]), "{rest}");
    assert_eq!(rest["already_applied"], json!([]), "{rest}");
    assert_eq!(
        rest["conflicts"],
        json!([{ "path": "a.txt", "reason": "changed in the workspace since the child started" }]),
        "{rest}"
    );
    assert_eq!(rest["workspace_removed"], json!(false), "{rest}");
    assert_eq!(
        std::fs::read(s.work.join("a.txt")).unwrap(),
        b"parent a\n",
        "the parent's own edit of the applied path stands"
    );
    assert!(!marker_gone(&s, &child_id), "the copy is kept");
}

/// A discard removes the child's copy, its marker and its base ref, and
/// writes nothing into the workspace — the child's file never appears in the
/// real tree, and the user's `.git` is as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_discard_removes_the_copy_without_applying_anything() {
    let (provider, requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "add a note", "isolation": "worktree" }),
        )]),
        ("lead", 1) => tool_calls(&[(
            "call-discard",
            "spawn_apply",
            json!({ "spawn_id": spawn_ids_in(request)[0], "discard": true }),
        )]),
        ("writer", 0) => tool_calls(&[(
            "child-write",
            "write_file",
            json!({ "path": "notes.txt", "content": "hello\n" }),
        )]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    git(&s.work, &["init", "-q"]);
    git(&s.work, &["add", "keep.txt"]);
    git(&s.work, &["commit", "-q", "-m", "base"]);
    define(&s, agent("writer", &["write_file"])).await;
    let git_before = tree_digest(&s.work.join(".git"));

    s.send("go", CancellationToken::new()).await;

    let changes = changes_of(&s, "call-spawn").await;
    let workspace = changes["workspace"].as_str().unwrap().to_string();
    let discarded = apply_of(&s, "call-discard").await;
    assert_eq!(
        discarded,
        json!({
            "spawn_id": spawn_child_id(&requests),
            "applied": [],
            "already_applied": [],
            "conflicts": [],
            "refused": [],
            "workspace_removed": true,
        }),
        "{discarded}"
    );
    assert!(
        !s.work.join("notes.txt").exists(),
        "the discarded change never reached the real tree"
    );
    assert!(!Path::new(&workspace).exists(), "the copy is gone");
    let child_id = spawn_child_id(&requests);
    assert!(marker_gone(&s, &child_id), "the marker is gone");
    assert!(!agent_ref_exists(&s, &child_id), "the base ref is gone");
    assert_eq!(
        tree_digest(&s.work.join(".git")),
        git_before,
        "the user's git directory is byte-identical"
    );
}

/// A client's apply and discard settle the roster row — an apply marks the
/// changes applied, a discard leaves nothing to show — and each pushes the
/// roster again, so a client's `unapplied` badge goes with the answer
/// without polling.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_apply_and_a_discard_settle_the_roster_row_and_push_it() {
    let (provider, _) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[
            (
                "call-first",
                "spawn",
                json!({ "agent": "writer", "background": false, "task": "add a note", "isolation": "worktree" }),
            ),
            (
                "call-second",
                "spawn",
                json!({ "agent": "scriber", "background": false, "task": "add another", "isolation": "worktree" }),
            ),
        ]),
        // The two children run at once, so they write different files: a
        // shared write of the isolated child's file could land in the
        // parent's tree before the copy's base is taken, and the copy
        // would then hold no change of its own.
        ("writer", 0) => tool_calls(&[(
            "child-write",
            "write_file",
            json!({ "path": "notes.txt", "content": "hello\n" }),
        )]),
        ("scriber", 0) => tool_calls(&[(
            "child-write",
            "write_file",
            json!({ "path": "shared.txt", "content": "hello\n" }),
        )]),
        ("writer", 1) | ("scriber", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &["write_file"])).await;
    define(&s, agent("scriber", &["write_file"])).await;

    s.send("go", CancellationToken::new()).await;

    // Two finished isolated children, each with one unapplied change.
    let roster = s.app.spawns.roster_of(&s.id);
    assert_eq!(roster.len(), 2, "{roster:?}");
    for row in &roster {
        let changes = row.changes.as_ref().expect("the row carries the counts");
        assert_eq!(changes.files, 1, "{row:?}");
        assert_eq!(changes.added, 1);
        assert!(!changes.applied, "nothing is applied yet");
    }
    // The rows come in the order the children finished, which the two
    // running at once do not fix: each run is named by its agent, the one
    // that wrote the file the apply expects.
    let run_of = |agent: &str| {
        roster
            .iter()
            .find(|row| row.agent == agent)
            .unwrap_or_else(|| panic!("no row for {agent}: {roster:?}"))
            .run_id
            .clone()
    };
    let (first, second) = (run_of("writer"), run_of("scriber"));

    // A client attached to the session hears the settled roster.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    s.app.attach_writer(&s.id, tx).await.expect("attach");

    let applied = s
        .app
        .apply_child_changes_client(&s.id, &first, None, false, "act-apply")
        .await
        .expect("apply");
    assert_eq!(
        applied.applied,
        vec!["notes.txt".to_string()],
        "{applied:?}"
    );
    let row = roster_row_of(&s, &first);
    assert!(
        row.changes.as_ref().is_some_and(|changes| changes.applied),
        "the apply settles the row: {row:?}"
    );
    assert_run_list_pushed(&mut rx, &first, |row| {
        row.changes.as_ref().is_some_and(|changes| changes.applied)
    });

    // A discard empties the row: nothing of the copy is left to show, and
    // the row still says where the child ran.
    let discarded = s
        .app
        .apply_child_changes_client(&s.id, &second, None, true, "act-discard")
        .await
        .expect("discard");
    assert!(discarded.workspace_removed, "{discarded:?}");
    let row = roster_row_of(&s, &second);
    assert!(
        row.changes.is_none(),
        "the discard empties the row: {row:?}"
    );
    assert_eq!(
        row.isolation.as_deref(),
        Some("worktree"),
        "the row keeps where the child ran: {row:?}"
    );
    assert_run_list_pushed(&mut rx, &second, |row| row.changes.is_none());
}

/// The roster row of `run_id`, alone.
fn roster_row_of(s: &TestSession, run_id: &str) -> rb_ipc::RunInfo {
    let rows: Vec<_> = s
        .app
        .spawns
        .roster_of(&s.id)
        .into_iter()
        .filter(|row| row.run_id == run_id)
        .collect();
    assert_eq!(rows.len(), 1, "one row for {run_id}");
    rows.into_iter().next().unwrap()
}

/// Whether a `RunList` the bus carried holds `run_id` with a row `ok`
/// accepts. Drains what has arrived; the engine sends before it replies.
fn assert_run_list_pushed(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Arc<rb_ipc::ServerMessage>>,
    run_id: &str,
    ok: impl Fn(&rb_ipc::RunInfo) -> bool,
) {
    let mut seen = Vec::new();
    while let Ok(message) = rx.try_recv() {
        seen.extend(message.to_server_events());
    }
    let pushed = seen.iter().any(|event| match event {
        ServerEvent::RunList { runs } => runs.iter().any(|row| row.run_id == run_id && ok(row)),
        _ => false,
    });
    assert!(
        pushed,
        "no RunList settled {run_id}; saw {} other events",
        seen.len()
    );
}

/// `ListChildChanges` answers the files of an isolated child's copy — the
/// counts the roster row carries are the summary of this list — and says
/// why not for a shared-workspace child, whose changes are the parent's
/// tree already, and for a copy that is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn listing_a_childs_changes_names_the_files_or_why_not() {
    let (provider, _) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[
            (
                "call-iso",
                "spawn",
                json!({ "agent": "writer", "background": false, "task": "add a note", "isolation": "worktree" }),
            ),
            (
                "call-shared",
                "spawn",
                json!({ "agent": "scriber", "background": false, "task": "add another" }),
            ),
        ]),
        // The two children run at once, so they write different files: a
        // shared write of the isolated child's file could land in the
        // parent's tree before the copy's base is taken, and the copy
        // would then hold no change of its own.
        ("writer", 0) => tool_calls(&[(
            "child-write",
            "write_file",
            json!({ "path": "notes.txt", "content": "hello\n" }),
        )]),
        ("scriber", 0) => tool_calls(&[(
            "child-write",
            "write_file",
            json!({ "path": "shared.txt", "content": "hello\n" }),
        )]),
        ("writer", 1) | ("scriber", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &["write_file"])).await;
    define(&s, agent("scriber", &["write_file"])).await;

    s.send("go", CancellationToken::new()).await;

    let roster = s.app.spawns.roster_of(&s.id);
    assert_eq!(roster.len(), 2, "{roster:?}");
    let iso = roster
        .iter()
        .find(|row| row.isolation.is_some())
        .expect("the isolated child")
        .run_id
        .clone();
    let shared = roster
        .iter()
        .find(|row| row.isolation.is_none())
        .expect("the shared child")
        .run_id
        .clone();

    // The list behind the row's counts.
    let listed = s.app.list_child_changes(&s.id, &iso).await.expect("listed");
    assert_eq!(listed.spawn_id, iso);
    assert_eq!(
        listed.files,
        vec![rb_ipc::ChildFileChange {
            path: "notes.txt".to_string(),
            status: "added".to_string(),
            added: Some(1),
            removed: Some(0),
        }],
        "{listed:?}"
    );
    assert!(listed.skipped.is_empty(), "{listed:?}");
    assert!(!listed.truncated, "{listed:?}");
    assert!(!listed.applied, "{listed:?}");
    assert!(
        listed.workspace.starts_with(
            s.app
                .paths_for_test()
                .data_dir
                .join("agent-worktrees")
                .to_str()
                .unwrap()
        ),
        "the list names the copy: {}",
        listed.workspace
    );

    // A shared-workspace child has no copy: its changes are the tree's.
    let error = s
        .app
        .list_child_changes(&s.id, &shared)
        .await
        .expect_err("a shared child has no copy");
    assert!(
        error
            .to_string()
            .contains("has no isolated workspace to list"),
        "{error}"
    );

    // A copy that is gone says so: the marker stayed, the directory left.
    std::fs::remove_dir_all(&listed.workspace).unwrap();
    let error = s
        .app
        .list_child_changes(&s.id, &iso)
        .await
        .expect_err("the copy is gone");
    assert!(error.to_string().contains("is gone"), "{error}");
}

/// A protected path in the child's diff is refused by name and nothing else
/// suffers for it: the ordinary paths apply, the refused one is explained —
/// the parent reads it in the child's copy and applies it by hand — and the
/// copy is kept, because the refused path is still unapplied.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_apply_refuses_a_protected_path_and_applies_the_rest() {
    let (provider, requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "add notes", "isolation": "worktree" }),
        )]),
        ("lead", 1) => tool_calls(&[(
            "call-apply",
            "spawn_apply",
            json!({ "spawn_id": spawn_ids_in(request)[0] }),
        )]),
        ("lead", 2) => text("applied"),
        ("lead", 3) => tool_calls(&[(
            "call-discard",
            "spawn_apply",
            json!({ "spawn_id": spawn_ids_in(request)[0], "discard": true }),
        )]),
        ("writer", 0) => tool_calls(&[
            (
                "write-note",
                "write_file",
                json!({ "path": "notes.txt", "content": "hello\n" }),
            ),
            (
                "write-protected",
                "write_file",
                json!({ "path": "CLAUDE.md", "content": "# mine\n" }),
            ),
        ]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &["write_file"])).await;

    // The apply runs in one turn, the discard in the next, so the copy the
    // partial apply keeps is seen before the discard takes it.
    s.send("apply it", CancellationToken::new()).await;

    let applied = apply_of(&s, "call-apply").await;
    assert_eq!(applied["applied"], json!(["notes.txt"]), "{applied}");
    assert_eq!(
        applied["refused"],
        json!([{
            "path": "CLAUDE.md",
            "reason": "protected path: read it in the child's workspace and apply it \
                       yourself with edit_file",
        }]),
        "{applied}"
    );
    assert_eq!(applied["workspace_removed"], json!(false), "{applied}");
    assert_eq!(
        std::fs::read(s.work.join("notes.txt")).unwrap(),
        b"hello\n",
        "the ordinary path came over"
    );
    assert!(
        !s.work.join("CLAUDE.md").exists(),
        "the protected path did not"
    );
    let child_id = spawn_child_id(&requests);
    assert!(!marker_gone(&s, &child_id), "the copy is kept");
    // A discard still takes what is left.
    s.send("clean up", CancellationToken::new()).await;
    let discarded = apply_of(&s, "call-discard").await;
    assert_eq!(discarded["workspace_removed"], json!(true), "{discarded}");
    assert!(marker_gone(&s, &child_id), "the copy is gone");
}

/// A symlink the child made is judged by where it points, not only by the
/// path it stands at: a link to a file outside the workspace's writable
/// roots would put every later write through that path outside the tree,
/// so the apply refuses it by name and writes no link at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_apply_refuses_a_symlink_by_its_target() {
    let release = scratch_dir().join("release");
    let wait = release.to_string_lossy().into_owned();
    let outside = scratch_dir().join("secret.txt");
    std::fs::write(&outside, b"secret\n").unwrap();
    let target = outside.to_string_lossy().into_owned();
    let (provider, requests) = per_agent(move |who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({
                "agent": "writer",
                "task": "link a note",
                "background": true,
                "isolation": "worktree"
            }),
        )]),
        ("lead", 1) => text("ok"),
        ("writer", 0) => tool_calls(&[(
            "make-link",
            "shell",
            json!({
                "command": format!(
                    "ln -s {target} notes.txt && while [ ! -e {wait} ]; do sleep 0.1; done"
                ),
                "timeout": 60
            }),
        )]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &["shell"])).await;

    s.send("go", CancellationToken::new()).await;

    let child_id = spawn_child_id(&requests);
    until("the isolated background child to be running", || {
        s.app
            .spawns
            .runs_of(&s.id)
            .iter()
            .any(|run| run.background && run.outcome.is_none())
    })
    .await;
    std::fs::write(&release, b"done\n").unwrap();
    until("the isolated background child to end", || {
        s.app
            .spawns
            .runs_of(&s.id)
            .iter()
            .all(|run| run.outcome.is_some())
    })
    .await;

    let changes = s
        .app
        .clone()
        .apply_child_changes(&s.id, &child_id, None, false, "")
        .await
        .expect("the apply answers");
    let canonical = std::fs::canonicalize(&outside).unwrap();
    assert_eq!(changes.applied, Vec::<String>::new(), "{changes:?}");
    assert_eq!(changes.refused.len(), 1, "{changes:?}");
    assert_eq!(changes.refused[0].path, "notes.txt", "{changes:?}");
    assert_eq!(
        changes.refused[0].reason,
        format!(
            "symlink to {}: its target is outside the workspace's writable roots.",
            canonical.display()
        ),
        "{changes:?}"
    );
    assert!(!changes.workspace_removed, "{changes:?}");
    assert!(
        s.work.join("notes.txt").symlink_metadata().is_err(),
        "no link was written into the workspace"
    );
    assert!(!marker_gone(&s, &child_id), "the copy is kept");
}

/// Two links of one apply that escape together: `c -> .` and
/// `b -> c/../secret`. Read lexically, `b` lands on the workspace's own
/// `secret`; the kernel follows `c` back to the workspace and `..` climbs
/// out of it. The apply refuses both, by name, and writes no link.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_apply_refuses_links_that_escape_through_each_other() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "link things", "isolation": "worktree" }),
        )]),
        ("writer", 0) => tool_calls(&[(
            "make-links",
            "shell",
            json!({ "command": "ln -s . c && ln -s c/../secret b", "timeout": 60 }),
        )]),
        _ => text("done"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &["shell"])).await;
    s.send("go", CancellationToken::new()).await;
    let child_id = spawn_child_id(&requests);

    let changes = s
        .app
        .clone()
        .apply_child_changes(&s.id, &child_id, None, false, "")
        .await
        .expect("the apply answers");
    assert_eq!(changes.applied, Vec::<String>::new(), "{changes:?}");
    let refused: Vec<&str> = changes.refused.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(refused, ["b", "c"], "{changes:?}");
    for name in ["b", "c"] {
        assert!(
            s.work.join(name).symlink_metadata().is_err(),
            "no link {name} was written into the workspace"
        );
    }
    assert!(!marker_gone(&s, &child_id), "the copy is kept");
}

/// The child retargets `a/b/tools` from `p/q` to `../../c`; the workspace
/// holds `links` beside it. The apply's answer, and the session.
async fn retarget_tools(links: &[(&str, &str)]) -> (crate::AppliedChanges, TestSession) {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "retarget a link", "isolation": "worktree" }),
        )]),
        ("writer", 0) => tool_calls(&[(
            "retarget",
            "shell",
            json!({ "command": "ln -sfn ../../c a/b/tools", "timeout": 60 }),
        )]),
        _ => text("done"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    std::fs::create_dir_all(s.work.join("a/b/p/q")).unwrap();
    std::fs::create_dir_all(s.work.join("c")).unwrap();
    std::os::unix::fs::symlink("p/q", s.work.join("a/b/tools")).unwrap();
    for (at, target) in links {
        std::os::unix::fs::symlink(target, s.work.join(at)).unwrap();
    }
    define(&s, agent("writer", &["shell"])).await;
    s.send("go", CancellationToken::new()).await;
    let child_id = spawn_child_id(&requests);
    let changes = s
        .app
        .clone()
        .apply_child_changes(&s.id, &child_id, None, false, "")
        .await
        .expect("the apply answers");
    (changes, s)
}

/// The workspace's `a/b/tools` still points where it did.
fn tools_untouched(s: &TestSession) {
    assert_eq!(
        std::fs::read_link(s.work.join("a/b/tools")).unwrap(),
        Path::new("p/q"),
        "the link was not retargeted"
    );
}

/// A link the child retargets moves a link the user already has: the
/// child's `a/b/tools -> ../../c` lands inside the workspace and passes on
/// its own, but `a/b/cfg -> tools/../../x`, which lands on `a/b/x` today,
/// would climb out of the workspace once `tools` points at `c`. The apply
/// refuses the retarget and names the link it would move.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_apply_refuses_a_retarget_that_moves_an_existing_link_out() {
    let (changes, s) = retarget_tools(&[("a/b/cfg", "tools/../../x")]).await;
    tools_untouched(&s);
    assert_eq!(changes.applied, Vec::<String>::new(), "{changes:?}");
    assert_eq!(changes.refused.len(), 1, "{changes:?}");
    assert_eq!(changes.refused[0].path, "a/b/tools", "{changes:?}");
    let reason = &changes.refused[0].reason;
    assert!(
        reason.contains("\"a/b/cfg\"") && reason.contains("outside the workspace's writable"),
        "{reason}"
    );
}

/// The moved link need not name the retargeted one: `k -> y/tools/../../../x`
/// reaches `a/b/tools` only through the link `y -> a/b`. Its chain is
/// resolved, not its text, and the retarget that would send it out of the
/// workspace is refused for it. Without the link through `tools`, the same
/// retarget applies.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_apply_refuses_a_retarget_that_moves_a_chained_link_out() {
    let (changes, s) = retarget_tools(&[("y", "a/b"), ("k", "y/tools/../../../x")]).await;
    tools_untouched(&s);
    assert_eq!(changes.applied, Vec::<String>::new(), "{changes:?}");
    assert_eq!(changes.refused.len(), 1, "{changes:?}");
    let reason = &changes.refused[0].reason;
    assert!(
        reason.contains("\"k\"") && reason.contains("outside the workspace's writable"),
        "{reason}"
    );

    let (changes, s) = retarget_tools(&[("y", "a/b")]).await;
    assert_eq!(changes.refused, Vec::new(), "{changes:?}");
    assert_eq!(changes.applied, ["a/b/tools"], "{changes:?}");
    assert_eq!(
        std::fs::read_link(s.work.join("a/b/tools")).unwrap(),
        Path::new("../../c")
    );
}

/// A shared-workspace background child blocks a rewind that restores files:
/// it works in the very tree the rewind would write, so the rewind is
/// refused and the message names the child to cancel. Once it has ended, the
/// same rewind goes through.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rewind_is_refused_while_a_shared_background_child_runs() {
    let release = scratch_dir().join("release");
    let wait = release.to_string_lossy().into_owned();
    let (provider, _) = per_agent(move |who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "task": "add a note", "background": true }),
        )]),
        ("writer", 0) => tool_calls(&[(
            "child-wait",
            "shell",
            json!({ "command": format!("while [ ! -e {wait} ]; do sleep 0.1; done"), "timeout": 60 }),
        )]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &["shell"])).await;

    s.send("go", CancellationToken::new()).await;

    until("the background child to be running", || {
        s.app
            .spawns
            .runs_of(&s.id)
            .iter()
            .any(|run| run.outcome.is_none())
    })
    .await;
    let (revision, turns) = turn_list(&s.app, &s.id).await;
    let events = rewind_events(
        &s.app,
        &s,
        &turns[0],
        revision,
        rb_ipc::SnapshotRestore::Both,
    )
    .await;
    // The child is live while the rewind runs, so each change of its activity
    // or usage (message start, tool-use start and stop, usage) puts a
    // `RunList` on the bus, at times only the child's speed decides. That
    // chatter says nothing about the rewind. Filtering it out is what makes
    // this deterministic, and no wait on the child's progress could: the
    // rewind must still answer with the refusal and nothing else.
    let events: Vec<ServerEvent> = events
        .into_iter()
        .filter(|event| !matches!(event, ServerEvent::RunList { .. }))
        .collect();
    match events.as_slice() {
        [ServerEvent::HistoryRefused { message, .. }] => {
            assert!(
                message.contains("add-a-note") && message.contains("spawn_cancel"),
                "the refusal names the child to cancel: {message}"
            );
        }
        other => panic!("the rewind was not refused: {other:?}"),
    }
    assert!(
        s.app
            .spawns
            .runs_of(&s.id)
            .iter()
            .any(|run| run.outcome.is_none()),
        "the refusal left the shared child running"
    );

    // The child ends, the notice it leaves may run one more turn in the
    // session, and once that too is over the rewind goes through.
    std::fs::write(&release, b"done\n").unwrap();
    until("the background child to end", || {
        s.app
            .spawns
            .runs_of(&s.id)
            .iter()
            .all(|run| run.outcome.is_some())
    })
    .await;
    // The child's end leaves a notice that may start one more turn, and a
    // sample can land in the gap between the turns, so a refusal that says
    // a turn runs is waited out and the rewind tried again, not failed.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let events = loop {
        while s.app.turn_running(&s.id) {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for the session to be idle again"
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let (revision, turns) = turn_list(&s.app, &s.id).await;
        let events = rewind_events(
            &s.app,
            &s,
            &turns[0],
            revision,
            rb_ipc::SnapshotRestore::Both,
        )
        .await;
        let busy = events.iter().any(|event| {
            matches!(event, ServerEvent::HistoryRefused { message, .. }
                if message.contains("a turn is running"))
        });
        if !busy || std::time::Instant::now() > deadline {
            break events;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    };
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ServerEvent::SessionRewound { .. })),
        "the rewind went through once the child ended: {events:?}"
    );
}

/// An isolated background child works in a copy under the data directory, so
/// a rewind that restores files does not race it: the rewind goes through
/// while the child is still running.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rewind_is_allowed_while_an_isolated_background_child_runs() {
    let release = scratch_dir().join("release");
    let wait = release.to_string_lossy().into_owned();
    let (provider, _) = per_agent(move |who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({
                "agent": "writer",
                "task": "add a note",
                "isolation": "worktree",
                "background": true
            }),
        )]),
        ("writer", 0) => tool_calls(&[(
            "child-wait",
            "shell",
            json!({ "command": format!("while [ ! -e {wait} ]; do sleep 0.1; done"), "timeout": 60 }),
        )]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        "rb.opt.snapshots = { enabled = true }",
    )
    .await;
    std::fs::write(s.work.join("keep.txt"), "kept\n").unwrap();
    define(&s, agent("writer", &["shell"])).await;

    s.send("go", CancellationToken::new()).await;

    until("the background child to be running", || {
        s.app
            .spawns
            .runs_of(&s.id)
            .iter()
            .any(|run| run.outcome.is_none())
    })
    .await;
    let (revision, turns) = turn_list(&s.app, &s.id).await;
    let events = rewind_events(
        &s.app,
        &s,
        &turns[0],
        revision,
        rb_ipc::SnapshotRestore::Both,
    )
    .await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ServerEvent::SessionRewound { .. })),
        "the rewind went through with an isolated child running: {events:?}"
    );

    std::fs::write(&release, b"done\n").unwrap();
    until("the background child to end", || {
        s.app
            .spawns
            .runs_of(&s.id)
            .iter()
            .all(|run| run.outcome.is_some())
    })
    .await;
}

/// An apply lands in the turn it ran in: the turn's bracket snapshot holds
/// the workspace as it was before it, so the rewind of that turn — what
/// `/undo` does — takes the applied file back out of the workspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_apply_lands_in_the_turns_snapshot_so_a_rewind_undoes_it() {
    let (provider, requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "add a note", "isolation": "worktree" }),
        )]),
        ("lead", 1) => text("spawned"),
        ("lead", 2) => tool_calls(&[(
            "call-apply",
            "spawn_apply",
            json!({ "spawn_id": spawn_ids_in(request)[0] }),
        )]),
        ("lead", 3) => text("applied"),
        ("writer", 0) => tool_calls(&[(
            "child-write",
            "write_file",
            json!({ "path": "notes.txt", "content": "hello\n" }),
        )]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        "rb.opt.snapshots = { enabled = true }",
    )
    .await;
    std::fs::write(s.work.join("keep.txt"), "kept\n").unwrap();
    git(&s.work, &["init", "-q"]);
    git(&s.work, &["add", "keep.txt"]);
    git(&s.work, &["commit", "-q", "-m", "base"]);
    define(&s, agent("writer", &["write_file"])).await;

    // Turn 1 spawns the child and ends; turn 2 applies, so the apply is a
    // change of turn 2 and the rewind of that turn is its undo.
    daemon_turn(&s, "spawn the child").await;
    assert!(
        !s.work.join("notes.txt").exists(),
        "the child's change is not in the real tree yet"
    );
    daemon_turn(&s, "apply it").await;
    assert_eq!(
        std::fs::read(s.work.join("notes.txt")).unwrap(),
        b"hello\n",
        "the apply wrote the child's file"
    );
    let applied = apply_of(&s, "call-apply").await;
    assert_eq!(applied["workspace_removed"], json!(true), "{applied}");
    let _ = spawn_child_id(&requests);

    let (revision, turns) = turn_list(&s.app, &s.id).await;
    assert_eq!(turns.len(), 2, "two turns ran");
    let events = rewind_events(
        &s.app,
        &s,
        &turns[1],
        revision,
        rb_ipc::SnapshotRestore::Both,
    )
    .await;
    let code = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::SessionRewound { code, .. } => code.clone(),
            _ => None,
        })
        .expect("the rewind happened");
    assert_eq!(code.removed, ["notes.txt"], "{code:?}");
    assert!(
        !s.work.join("notes.txt").exists(),
        "the applied file is gone with the turn"
    );
    assert_eq!(
        std::fs::read(s.work.join("keep.txt")).unwrap(),
        b"kept\n",
        "the untouched file stays"
    );
}

/// A rewind of the turn an apply ran in takes the applied files back out
/// of the workspace, so the marker must not keep claiming them as taken:
/// a path whose applied content no longer stands is one to apply again,
/// not one to answer "already applied" while the child's edit sits in no
/// tree at all — and when the rest is applied and the copy goes away, the
/// re-applied edit stays in the workspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rewound_apply_takes_its_paths_again() {
    let (provider, requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "write files", "isolation": "worktree" }),
        )]),
        ("lead", 1) => text("spawned"),
        ("lead", 2) => tool_calls(&[(
            "apply-first",
            "spawn_apply",
            json!({
                "spawn_id": spawn_ids_in(request)[0],
                "paths": ["a.txt"],
            }),
        )]),
        ("lead", 3) => text("applied the first"),
        ("lead", 4) => tool_calls(&[(
            "apply-again",
            "spawn_apply",
            json!({
                "spawn_id": spawn_ids_in(request)[0],
                "paths": ["a.txt"],
            }),
        )]),
        ("lead", 5) => text("applied it again"),
        ("lead", 6) => tool_calls(&[(
            "apply-rest",
            "spawn_apply",
            json!({ "spawn_id": spawn_ids_in(request)[0] }),
        )]),
        ("writer", 0) => tool_calls(&[
            (
                "write-a",
                "write_file",
                json!({ "path": "a.txt", "content": "child a\n" }),
            ),
            (
                "write-b",
                "write_file",
                json!({ "path": "b.txt", "content": "child b\n" }),
            ),
        ]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        "rb.opt.snapshots = { enabled = true }",
    )
    .await;
    std::fs::write(s.work.join("keep.txt"), "kept\n").unwrap();
    git(&s.work, &["init", "-q"]);
    git(&s.work, &["add", "keep.txt"]);
    git(&s.work, &["commit", "-q", "-m", "base"]);
    define(&s, agent("writer", &["write_file"])).await;

    // Turn 1 spawns the child; turn 2 applies one path of it.
    daemon_turn(&s, "spawn the child").await;
    let child_id = spawn_child_id(&requests);
    daemon_turn(&s, "apply the first").await;
    let first = apply_of(&s, "apply-first").await;
    assert_eq!(first["applied"], json!(["a.txt"]), "{first}");
    assert_eq!(first["workspace_removed"], json!(false), "{first}");

    // The rewind of the apply turn takes the applied file back out, and
    // the copy stays: the child's changes are still unapplied.
    let (revision, turns) = turn_list(&s.app, &s.id).await;
    rewind_events(
        &s.app,
        &s,
        &turns[1],
        revision,
        rb_ipc::SnapshotRestore::Both,
    )
    .await;
    assert!(!s.work.join("a.txt").exists(), "the rewind took the file");

    // The apply of the rewound path writes it again: it is not "already
    // applied", because what the first apply wrote no longer stands.
    daemon_turn(&s, "apply it again").await;
    let again = apply_of(&s, "apply-again").await;
    assert_eq!(again["already_applied"], json!([]), "{again}");
    assert_eq!(again["applied"], json!(["a.txt"]), "{again}");
    assert_eq!(
        std::fs::read(s.work.join("a.txt")).unwrap(),
        b"child a\n",
        "the rewound apply is taken again"
    );

    // The rest applies, the copy goes away with everything taken, and the
    // re-applied edit stays in the workspace.
    daemon_turn(&s, "apply the rest").await;
    let rest = apply_of(&s, "apply-rest").await;
    assert_eq!(rest["applied"], json!(["b.txt"]), "{rest}");
    assert_eq!(rest["already_applied"], json!(["a.txt"]), "{rest}");
    assert_eq!(rest["workspace_removed"], json!(true), "{rest}");
    assert!(marker_gone(&s, &child_id), "the copy is gone");
    assert_eq!(
        std::fs::read(s.work.join("a.txt")).unwrap(),
        b"child a\n",
        "the re-applied edit is not dropped with the copy"
    );
    assert_eq!(
        std::fs::read(s.work.join("b.txt")).unwrap(),
        b"child b\n",
        "the path that was left came over"
    );
}

/// Ten numbered lines with `edits` (line number, text) in place.
fn numbered(edits: &[(usize, &str)]) -> String {
    (1..=10)
        .map(|n| {
            let line = edits
                .iter()
                .find(|(at, _)| *at == n)
                .map(|(_, text)| text.to_string())
                .unwrap_or_else(|| n.to_string());
            format!("{line}\n")
        })
        .collect()
}

/// A lead that spawns a writer editing line 2 of `a.txt` and `c.txt` and
/// adding `b.txt`, then makes one `spawn_apply` call per later turn with
/// the paths `applies` names (`None`: every changed path), each answered
/// by the call id `apply-<turn>`.
fn three_file_lead(
    applies: Vec<Option<Vec<&'static str>>>,
) -> (Arc<FnProvider>, Arc<std::sync::Mutex<Vec<ProviderRequest>>>) {
    per_agent(move |who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "edit files", "isolation": "worktree" }),
        )]),
        ("lead", n) if n % 2 == 0 && n / 2 <= applies.len() => {
            let turn = n / 2;
            let mut input = json!({ "spawn_id": spawn_ids_in(request)[0] });
            if let Some(paths) = &applies[turn - 1] {
                input["paths"] = json!(paths);
            }
            tool_calls(&[(&format!("apply-{turn}"), "spawn_apply", input)])
        }
        ("writer", 0) => tool_calls(&[
            ("read-a", "read_file", json!({ "path": "a.txt" })),
            ("read-c", "read_file", json!({ "path": "c.txt" })),
        ]),
        ("writer", 1) => tool_calls(&[
            (
                "write-a",
                "write_file",
                json!({ "path": "a.txt", "content": numbered(&[(2, "child two")]) }),
            ),
            (
                "write-c",
                "write_file",
                json!({ "path": "c.txt", "content": numbered(&[(2, "child two")]) }),
            ),
            (
                "write-b",
                "write_file",
                json!({ "path": "b.txt", "content": "child b\n" }),
            ),
        ]),
        _ => text("ok"),
    })
}

/// A session over a workspace with `a.txt` and `c.txt` at ten numbered
/// lines, snapshots on, that knows the writer agent.
async fn three_file_session(provider: Arc<FnProvider>) -> TestSession {
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        "rb.opt.snapshots = { enabled = true }",
    )
    .await;
    std::fs::write(s.work.join("a.txt"), numbered(&[])).unwrap();
    std::fs::write(s.work.join("c.txt"), numbered(&[])).unwrap();
    define(&s, agent("writer", &["read_file", "write_file"])).await;
    s
}

/// A rewind of the turn that applied a path, then a parent edit of that
/// path: the workspace holds neither what the apply wrote nor what it
/// replaced, and the child's edit is in no tree but the copy. The next
/// apply merges the path again — the child's edit comes back beside the
/// parent's — instead of answering it "already applied" and then taking
/// the copy away with the child's edit in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_parent_edit_after_a_rewound_apply_does_not_drop_the_childs_edit() {
    let (provider, requests) = three_file_lead(vec![Some(vec!["a.txt"]), None]);
    let s = three_file_session(provider).await;

    daemon_turn(&s, "spawn the child").await;
    let child_id = spawn_child_id(&requests);
    daemon_turn(&s, "apply a").await;
    let first = apply_of(&s, "apply-1").await;
    assert_eq!(first["applied"], json!(["a.txt"]), "{first}");

    // The apply turn is rewound: a.txt is back at the base.
    let (revision, turns) = turn_list(&s.app, &s.id).await;
    rewind_events(
        &s.app,
        &s,
        &turns[1],
        revision,
        rb_ipc::SnapshotRestore::Both,
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(s.work.join("a.txt")).unwrap(),
        numbered(&[]),
        "the rewind took the applied edit back"
    );
    // The parent edits a.txt away from the line the child changed.
    std::fs::write(s.work.join("a.txt"), numbered(&[(9, "parent nine")])).unwrap();

    daemon_turn(&s, "apply the rest").await;
    let rest = apply_of(&s, "apply-2").await;
    assert_eq!(rest["already_applied"], json!([]), "{rest}");
    assert_eq!(rest["conflicts"], json!([]), "{rest}");
    assert_eq!(
        rest["applied"],
        json!(["a.txt", "b.txt", "c.txt"]),
        "{rest}"
    );
    assert_eq!(
        std::fs::read_to_string(s.work.join("a.txt")).unwrap(),
        numbered(&[(2, "child two"), (9, "parent nine")]),
        "the child's edit is applied again beside the parent's"
    );
    assert_eq!(rest["workspace_removed"], json!(true), "{rest}");
    assert!(marker_gone(&s, &child_id), "the copy is gone, nothing lost");
}

/// A parent edit made on purpose on top of an applied path. One away from
/// the child's hunk merges as a clean no-op: answered applied, the
/// parent's edit kept. One over the child's hunk conflicts: nothing of it
/// is written, the parent's edit stands, and the copy is kept, because the
/// child's edit is no longer in the workspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_parent_edit_on_top_of_an_applied_path_merges_or_conflicts() {
    let (provider, requests) = three_file_lead(vec![
        Some(vec!["a.txt", "c.txt"]),
        Some(vec!["a.txt", "b.txt"]),
        Some(vec!["c.txt"]),
    ]);
    let s = three_file_session(provider).await;

    daemon_turn(&s, "spawn the child").await;
    let child_id = spawn_child_id(&requests);
    daemon_turn(&s, "apply a and c").await;
    let first = apply_of(&s, "apply-1").await;
    assert_eq!(first["applied"], json!(["a.txt", "c.txt"]), "{first}");

    // a.txt is edited away from the child's line, c.txt on it.
    std::fs::write(
        s.work.join("a.txt"),
        numbered(&[(2, "child two"), (9, "parent nine")]),
    )
    .unwrap();
    std::fs::write(s.work.join("c.txt"), numbered(&[(2, "parent two")])).unwrap();

    daemon_turn(&s, "apply a and b").await;
    let second = apply_of(&s, "apply-2").await;
    // The written path first, then the one the merge found already there.
    assert_eq!(second["applied"], json!(["b.txt", "a.txt"]), "{second}");
    assert_eq!(second["already_applied"], json!([]), "{second}");
    assert_eq!(second["conflicts"], json!([]), "{second}");
    assert_eq!(
        std::fs::read_to_string(s.work.join("a.txt")).unwrap(),
        numbered(&[(2, "child two"), (9, "parent nine")]),
        "the parent's edit on top of the applied text is kept"
    );
    assert_eq!(second["workspace_removed"], json!(false), "{second}");

    daemon_turn(&s, "apply c").await;
    let third = apply_of(&s, "apply-3").await;
    assert_eq!(third["applied"], json!([]), "{third}");
    assert_eq!(third["already_applied"], json!([]), "{third}");
    assert_eq!(
        third["conflicts"],
        json!([{ "path": "c.txt", "reason": "changed in the workspace since the child started" }]),
        "{third}"
    );
    assert_eq!(
        std::fs::read_to_string(s.work.join("c.txt")).unwrap(),
        numbered(&[(2, "parent two")]),
        "the parent's edit over the child's hunk stands"
    );
    assert_eq!(third["workspace_removed"], json!(false), "{third}");
    assert!(!marker_gone(&s, &child_id), "the copy is kept for c.txt");
}

/// A path under a `.gitattributes` eol rule is written with CRLF, and its
/// blob is LF: the workspace's file is hashed the way git would hash it
/// for that path, so the applied write is recognised as standing and the
/// path is answered "already applied" instead of merged again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_applied_path_under_an_eol_rule_is_already_applied() {
    let (provider, requests) = three_file_lead(vec![Some(vec!["a.txt"]), None]);
    let s = three_file_session(provider).await;
    std::fs::write(s.work.join(".gitattributes"), "*.txt text eol=crlf\n").unwrap();
    std::fs::write(s.work.join("a.txt"), numbered(&[]).replace('\n', "\r\n")).unwrap();
    std::fs::write(s.work.join("c.txt"), numbered(&[]).replace('\n', "\r\n")).unwrap();

    daemon_turn(&s, "spawn the child").await;
    let child_id = spawn_child_id(&requests);
    daemon_turn(&s, "apply a").await;
    let first = apply_of(&s, "apply-1").await;
    assert_eq!(first["applied"], json!(["a.txt"]), "{first}");
    assert_eq!(
        std::fs::read_to_string(s.work.join("a.txt")).unwrap(),
        numbered(&[(2, "child two")]).replace('\n', "\r\n"),
        "the apply wrote the file the way the eol rule says"
    );

    daemon_turn(&s, "apply the rest").await;
    let rest = apply_of(&s, "apply-2").await;
    assert_eq!(rest["already_applied"], json!(["a.txt"]), "{rest}");
    assert_eq!(rest["applied"], json!(["b.txt", "c.txt"]), "{rest}");
    assert_eq!(rest["workspace_removed"], json!(true), "{rest}");
    assert!(marker_gone(&s, &child_id), "the copy is gone");
}

/// An apply is refused while a shared-workspace background child of the
/// session runs: its writes race the apply's in the same tree, which is
/// the same rule a code restore restores under. An isolated child works
/// in a copy and never blocks one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_apply_is_refused_while_a_shared_background_child_runs() {
    let release = scratch_dir().join("release");
    let wait = release.to_string_lossy().into_owned();
    let (provider, requests) = per_agent(move |who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "add a note", "isolation": "worktree" }),
        )]),
        ("lead", 1) => tool_calls(&[(
            "call-spawn-shared",
            "spawn",
            json!({ "agent": "parker", "task": "park it", "background": true }),
        )]),
        ("lead", 2) => text("ok"),
        ("writer", 0) => tool_calls(&[(
            "child-write",
            "write_file",
            json!({ "path": "notes.txt", "content": "hello\n" }),
        )]),
        ("writer", 1) => text("done"),
        ("parker", 0) => tool_calls(&[(
            "child-wait",
            "shell",
            json!({ "command": format!("while [ ! -e {wait} ]; do sleep 0.1; done"), "timeout": 60 }),
        )]),
        ("parker", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &["write_file"])).await;
    define(&s, agent("parker", &["shell"])).await;

    s.send("go", CancellationToken::new()).await;

    let child_id = spawn_child_id(&requests);
    until("the shared background child to be running", || {
        s.app
            .spawns
            .runs_of(&s.id)
            .iter()
            .any(|run| run.background && run.outcome.is_none())
    })
    .await;
    let error = s
        .app
        .clone()
        .apply_child_changes(&s.id, &child_id, None, false, "")
        .await
        .expect_err("the apply is refused while the shared child runs");
    let message = format!("{error:#}");
    assert!(
        message.contains("park-it") && message.contains("spawn_cancel"),
        "the refusal names the shared child to cancel: {message}"
    );
    assert!(
        !s.work.join("notes.txt").exists(),
        "nothing was applied by the refused call"
    );

    std::fs::write(&release, b"done\n").unwrap();
    until("the shared background child to end", || {
        s.app
            .spawns
            .runs_of(&s.id)
            .iter()
            .all(|run| run.outcome.is_some())
    })
    .await;
    let changes = s
        .app
        .clone()
        .apply_child_changes(&s.id, &child_id, None, false, "")
        .await
        .expect("the apply goes through once the shared child ends");
    assert_eq!(changes.applied, ["notes.txt"], "{changes:?}");
    assert_eq!(
        std::fs::read(s.work.join("notes.txt")).unwrap(),
        b"hello\n",
        "the apply wrote the child's file after the shared child ended"
    );
}

/// An apply or a discard of a child that is still running is refused: the
/// apply would take half-finished files, the discard would remove the copy
/// from under the run. Both go through once the run has an outcome.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_apply_and_a_discard_wait_for_the_child_to_finish() {
    let release = scratch_dir().join("release");
    let wait = release.to_string_lossy().into_owned();
    let (provider, requests) = per_agent(move |who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({
                "agent": "writer",
                "task": "add a note",
                "background": true,
                "isolation": "worktree"
            }),
        )]),
        ("lead", 1) => text("ok"),
        ("writer", 0) => tool_calls(&[
            (
                "child-write",
                "write_file",
                json!({ "path": "notes.txt", "content": "hello\n" }),
            ),
            (
                "child-wait",
                "shell",
                json!({ "command": format!("while [ ! -e {wait} ]; do sleep 0.1; done"), "timeout": 60 }),
            ),
        ]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &["write_file", "shell"])).await;

    s.send("go", CancellationToken::new()).await;

    let child_id = spawn_child_id(&requests);
    until("the isolated background child to be running", || {
        s.app
            .spawns
            .runs_of(&s.id)
            .iter()
            .any(|run| run.background && run.outcome.is_none())
    })
    .await;
    let copy = s
        .app
        .read_worktree_marker(&child_id)
        .expect("the isolated child has a copy")
        .dir;
    for discard in [false, true] {
        let error = s
            .app
            .clone()
            .apply_child_changes(&s.id, &child_id, None, discard, "")
            .await
            .expect_err("a running child's changes are not taken");
        let message = format!("{error:#}");
        assert!(
            message.contains("still running") && message.contains("spawn_cancel"),
            "the refusal says to wait or cancel: {message}"
        );
    }
    assert!(
        copy.is_dir(),
        "the refused calls left the child's copy in place"
    );
    assert!(!s.work.join("notes.txt").exists(), "nothing was applied");

    std::fs::write(&release, b"done\n").unwrap();
    until("the isolated background child to end", || {
        s.app
            .spawns
            .runs_of(&s.id)
            .iter()
            .all(|run| run.outcome.is_some())
    })
    .await;
    let changes = s
        .app
        .clone()
        .apply_child_changes(&s.id, &child_id, None, true, "")
        .await
        .expect("the discard goes through once the child ends");
    assert!(changes.workspace_removed, "{changes:?}");
    assert!(
        !copy.is_dir(),
        "the discard removed the copy after the child ended"
    );
    assert!(
        !s.work.join("notes.txt").exists(),
        "a discard applies nothing"
    );
}

/// An apply claims the child for its whole run, not just at the start of
/// it: a resume claims the same gate before its run shows in the roster,
/// and an apply that only checked the roster would read the copy while
/// the resumed child writes it. Whichever of the two claims first, the
/// other refuses.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_apply_refuses_a_child_a_resume_has_claimed() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "add a note", "isolation": "worktree" }),
        )]),
        ("lead", 1) => text("ok"),
        ("writer", 0) => tool_calls(&[(
            "write-note",
            "write_file",
            json!({ "path": "notes.txt", "content": "hello\n" }),
        )]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &["write_file"])).await;

    daemon_turn(&s, "spawn the child").await;
    let child_id = spawn_child_id(&requests);

    // The gate a resume takes between claiming the child and starting its
    // run: held here without a running run in the roster, which is the
    // window the old check-then-apply raced.
    let mut held = None;
    until("the run to release the child's gate", || {
        held = s.app.spawns.try_claim_child_run(&child_id);
        held.is_some()
    })
    .await;
    let error = s
        .app
        .clone()
        .apply_child_changes(&s.id, &child_id, None, false, "")
        .await
        .expect_err("an apply must not race the resume that claimed the child");
    let message = format!("{error:#}");
    assert!(
        message.contains("being resumed"),
        "the refusal names the claim: {message}"
    );
    assert!(
        !s.work.join("notes.txt").exists(),
        "the refused apply wrote nothing"
    );

    // The gate given back, the apply goes through.
    drop(held);
    let changes = s
        .app
        .clone()
        .apply_child_changes(&s.id, &child_id, None, false, "")
        .await
        .expect("the apply goes through once the child is free");
    assert_eq!(changes.applied, ["notes.txt"], "{changes:?}");
    assert_eq!(
        std::fs::read(s.work.join("notes.txt")).unwrap(),
        b"hello\n",
        "the apply wrote the child's file"
    );
}

/// A client's direct apply request passes no tool call the gate could
/// judge, so the engine judges it: plan mode refuses the apply like any
/// other write, and work of the session's that would race it — a running
/// job here — refuses it until it ends. With neither, the apply goes
/// through.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_apply_refuses_plan_mode_and_running_work() {
    let release = scratch_dir().join("release");
    let wait = release.to_string_lossy().into_owned();
    let (provider, requests) = per_agent(move |who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[
            (
                "start-job",
                "shell",
                json!({
                    "command": format!("while [ ! -e {wait} ]; do sleep 0.1; done"),
                    "run_in_background": true,
                    "timeout": 60
                }),
            ),
            (
                "call-spawn",
                "spawn",
                json!({ "agent": "writer", "background": false, "task": "add a note", "isolation": "worktree" }),
            ),
        ]),
        ("lead", 1) => text("ok"),
        ("writer", 0) => tool_calls(&[(
            "write-note",
            "write_file",
            json!({ "path": "notes.txt", "content": "hello\n" }),
        )]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &["write_file"])).await;

    s.send("go", CancellationToken::new()).await;
    let child_id = spawn_child_id(&requests);

    // The session's job is still running: the direct request refuses.
    let error = s
        .app
        .clone()
        .apply_child_changes_client(&s.id, &child_id, None, false, "")
        .await
        .expect_err("work in the workspace refuses the client apply");
    let message = format!("{error:#}");
    assert!(
        message.contains("work running"),
        "the refusal names the running work: {message}"
    );

    // The job ends, and the notice it leaves may run one more turn: an
    // apply that races it is retried, and plan mode is what refuses.
    std::fs::write(&release, b"done\n").unwrap();
    until("the session's job to end", || {
        s.app
            .job_snapshot(&s.id)
            .iter()
            .all(|job| job.status != rb_ipc::JobStatus::Running)
    })
    .await;
    s.app
        .set_permission_mode(&s.id, "plan".into())
        .await
        .expect("plan mode is set");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let message = loop {
        let error = s
            .app
            .clone()
            .apply_child_changes_client(&s.id, &child_id, None, false, "")
            .await
            .expect_err("plan mode refuses the client apply");
        let message = format!("{error:#}");
        assert!(
            std::time::Instant::now() < deadline,
            "timed out with: {message}"
        );
        if !message.contains("work running") {
            break message;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    };
    assert!(
        message.contains("plan mode"),
        "the refusal names plan mode: {message}"
    );

    // Back in a mode that writes, and idle, the apply goes through.
    s.app
        .set_permission_mode(&s.id, "dangerous".into())
        .await
        .expect("dangerous mode is set");
    let changes = loop {
        match s
            .app
            .clone()
            .apply_child_changes_client(&s.id, &child_id, None, false, "")
            .await
        {
            Ok(changes) => break changes,
            Err(error) => {
                let message = format!("{error:#}");
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out with: {message}"
                );
                assert!(
                    message.contains("work running"),
                    "an unexpected refusal: {message}"
                );
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    };
    assert_eq!(changes.applied, ["notes.txt"], "{changes:?}");
    assert_eq!(
        std::fs::read(s.work.join("notes.txt")).unwrap(),
        b"hello\n",
        "the client apply wrote the child's file"
    );
}

/// A client's apply re-checks plan mode under the root lock, beside its
/// re-check of running work: a session switched to plan mode while the
/// apply waited for the lock refuses it there, instead of writing the
/// workspace under a mode the first check — made before any lock — never
/// saw.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_apply_refuses_a_mode_change_made_while_it_waited() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "add a note", "isolation": "worktree" }),
        )]),
        ("writer", 0) => tool_calls(&[(
            "write-note",
            "write_file",
            json!({ "path": "notes.txt", "content": "hello\n" }),
        )]),
        _ => text("done"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &["write_file"])).await;
    daemon_turn(&s, "spawn the child").await;
    let child_id = spawn_child_id(&requests);

    // Hold the apply right after it takes the root lock, switch the
    // session to plan mode, and let it go: the mode it finds under the
    // lock is the one that decides.
    let reached = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *s.app.worktree_locks.apply_pause.lock().unwrap() = Some(crate::spawn::worktrees::ApplyPause {
        reached: reached.clone(),
        release: release.clone(),
    });
    let apply = tokio::spawn({
        let (app, id, child_id) = (s.app.clone(), s.id.clone(), child_id.clone());
        async move {
            app.apply_child_changes_client(&id, &child_id, None, false, "")
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(20), reached.notified())
        .await
        .expect("the apply takes the root lock");
    s.app
        .set_permission_mode(&s.id, "plan".into())
        .await
        .expect("plan mode is set");
    release.notify_one();

    let error = apply
        .await
        .expect("the apply task")
        .expect_err("plan mode set while the apply waited refuses it");
    assert!(
        format!("{error:#}").contains("plan mode"),
        "the refusal names plan mode: {error:#}"
    );
    assert!(
        !s.work.join("notes.txt").exists(),
        "nothing was applied to the workspace"
    );
}

/// A client apply and a turn that spawns an isolated child never wait on
/// each other forever. The turn holds the session's record for its whole
/// length and the spawn wants the tree's root lock; the apply holds that
/// lock while it works, so it must never want the record under it. Here the
/// apply is held right after it takes the root lock, a turn starts and
/// spawns an isolated child, and then the apply goes on: it sees the turn
/// and refuses, and the turn's spawn gets the lock. Both end well inside
/// the timeout, which fails the test instead of hanging it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_that_spawns_isolated_during_a_client_apply_finishes() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "add a note", "isolation": "worktree" }),
        )]),
        ("lead", 1) => text("spawned"),
        ("lead", 2) => tool_calls(&[(
            "call-spawn-again",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "add another", "isolation": "worktree" }),
        )]),
        ("lead", 3) => text("spawned again"),
        ("writer", 0) => tool_calls(&[(
            "write-note",
            "write_file",
            json!({ "path": "notes.txt", "content": "hello\n" }),
        )]),
        _ => text("done"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &["write_file"])).await;
    daemon_turn(&s, "spawn the child").await;
    let child_id = spawn_child_id(&requests);

    let reached = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *s.app.worktree_locks.apply_pause.lock().unwrap() = Some(crate::spawn::worktrees::ApplyPause {
        reached: reached.clone(),
        release: release.clone(),
    });
    let apply = tokio::spawn({
        let (app, id, child_id) = (s.app.clone(), s.id.clone(), child_id.clone());
        async move {
            app.apply_child_changes_client(&id, &child_id, None, false, "")
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(20), reached.notified())
        .await
        .expect("the apply takes the root lock");

    // The turn starts while the apply holds the root lock, and its model
    // asks for an isolated spawn.
    let turn = tokio::spawn({
        let (app, id) = (s.app.clone(), s.id.clone());
        async move {
            let runner = TurnRunner::new(app.clone());
            let cancel = runner.claim(&id).await.expect("claim the turn slot");
            let bus = app.get_bus(&id).await.expect("the session's bus");
            runner
                .run(
                    id,
                    bus,
                    cancel,
                    TurnWork::Message(vec![ContentBlock::Text {
                        text: "spawn another".to_string(),
                    }]),
                )
                .await;
        }
    });
    until("the turn to ask for the second spawn", || {
        requests_of(&requests, "lead").len() >= 3
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    release.notify_one();

    let both = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        (apply.await.expect("the apply task"), turn.await)
    })
    .await
    .expect("the apply and the turn both finish: no lock waits on the other");
    let (applied, turned) = both;
    turned.expect("the turn task");
    let error = applied.expect_err("the turn that started under the apply refuses it");
    assert!(
        format!("{error:#}").contains("work running"),
        "the refusal names the running work: {error:#}"
    );
    let lead = requests_of(&requests, "lead");
    let (output, is_error) = tool_result_in(&lead[3], "call-spawn-again");
    assert!(
        !is_error,
        "the turn's isolated spawn went through: {output}"
    );
    assert!(
        !marker_gone(&s, &child_id),
        "the refused apply kept the first child's copy"
    );
}

/// A path an apply already wrote is skipped only while the copy still holds
/// what went: the marker records the path with the blob it had, and a child
/// that resumed and re-edited moves the blob, so the next apply takes the
/// new content instead of silently dropping it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resumed_childs_new_edit_of_an_applied_path_comes_over() {
    let (provider, requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "add notes", "isolation": "worktree" }),
        )]),
        ("lead", 1) => tool_calls(&[(
            "apply-first",
            "spawn_apply",
            json!({
                "spawn_id": spawn_ids_in(request)[0],
                "paths": ["a.txt"],
            }),
        )]),
        ("lead", 2) => text("applied the first"),
        ("lead", 3) => tool_calls(&[(
            "apply-rest",
            "spawn_apply",
            json!({ "spawn_id": spawn_ids_in(request)[0] }),
        )]),
        ("writer", 0) => tool_calls(&[
            (
                "write-a",
                "write_file",
                json!({ "path": "a.txt", "content": "child a\n" }),
            ),
            (
                "write-b",
                "write_file",
                json!({ "path": "b.txt", "content": "child b\n" }),
            ),
        ]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &["write_file"])).await;

    // One turn runs the spawn and the partial apply; the next one applies
    // the rest after the copy moved under it.
    s.send("apply the first", CancellationToken::new()).await;

    let child_id = spawn_child_id(&requests);
    let workspace = changes_of(&s, "call-spawn").await["workspace"]
        .as_str()
        .unwrap()
        .to_string();
    let first = apply_of(&s, "apply-first").await;
    assert_eq!(first["applied"], json!(["a.txt"]), "{first}");
    assert_eq!(first["workspace_removed"], json!(false), "{first}");
    assert!(!marker_gone(&s, &child_id), "the copy is kept");

    // The child resumes and edits its a.txt again. A resumed child is just
    // another writer of the copy, so the edit is made where it would be.
    std::fs::write(Path::new(&workspace).join("a.txt"), "child a again\n").unwrap();

    s.send("apply the rest", CancellationToken::new()).await;
    let rest = apply_of(&s, "apply-rest").await;
    assert_eq!(rest["applied"], json!(["a.txt", "b.txt"]), "{rest}");
    assert_eq!(rest["already_applied"], json!([]), "{rest}");
    assert_eq!(rest["workspace_removed"], json!(true), "{rest}");
    assert_eq!(
        std::fs::read(s.work.join("a.txt")).unwrap(),
        b"child a again\n",
        "the resumed child's new edit of the applied path came over"
    );
    assert_eq!(
        std::fs::read(s.work.join("b.txt")).unwrap(),
        b"child b\n",
        "the path that was left all along came over"
    );
    assert!(marker_gone(&s, &child_id), "the copy is gone");
}

/// A path an apply wrote that the child then took back to the base is in
/// no list the apply answers from — the copy's diff no longer names it —
/// so nothing would move the revert and the completion check would take
/// the copy away with the workspace still holding the applied edit. The
/// apply names the path in `refused` and keeps the copy: the parent
/// decides, and no edit is lost either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_apply_names_a_path_the_child_took_back_to_the_base() {
    let (provider, requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "write files", "isolation": "worktree" }),
        )]),
        ("lead", 1) => tool_calls(&[(
            "apply-first",
            "spawn_apply",
            json!({
                "spawn_id": spawn_ids_in(request)[0],
                "paths": ["a.txt"],
            }),
        )]),
        ("lead", 2) => text("applied the first"),
        ("lead", 3) => tool_calls(&[(
            "apply-rest",
            "spawn_apply",
            json!({ "spawn_id": spawn_ids_in(request)[0] }),
        )]),
        ("lead", 4) => text("applied the rest"),
        ("lead", 5) => tool_calls(&[(
            "call-discard",
            "spawn_apply",
            json!({ "spawn_id": spawn_ids_in(request)[0], "discard": true }),
        )]),
        ("writer", 0) => tool_calls(&[
            ("read-a", "read_file", json!({ "path": "a.txt" })),
            (
                "write-a",
                "write_file",
                json!({ "path": "a.txt", "content": "child a\n" }),
            ),
            (
                "write-b",
                "write_file",
                json!({ "path": "b.txt", "content": "child b\n" }),
            ),
        ]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session(
        "dangerous",
        provider,
        &[("keep.txt", "kept\n"), ("a.txt", "base a\n")],
    )
    .await;
    define(&s, agent("writer", &["read_file", "write_file"])).await;

    // One turn runs the spawn and the partial apply.
    s.send("apply the first", CancellationToken::new()).await;
    let child_id = spawn_child_id(&requests);
    let workspace = changes_of(&s, "call-spawn").await["workspace"]
        .as_str()
        .unwrap()
        .to_string();
    let first = apply_of(&s, "apply-first").await;
    assert_eq!(first["applied"], json!(["a.txt"]), "{first}");
    assert_eq!(first["workspace_removed"], json!(false), "{first}");

    // The child takes its a.txt back to the base content: a resumed child
    // is just another writer of the copy.
    std::fs::write(Path::new(&workspace).join("a.txt"), "base a\n").unwrap();

    // The rest applies, the reverted path is named as a refusal, and the
    // copy stays: taking it away would leave the workspace holding the
    // applied edit with the child's revert in no tree at all.
    s.send("apply the rest", CancellationToken::new()).await;
    let rest = apply_of(&s, "apply-rest").await;
    assert_eq!(rest["applied"], json!(["b.txt"]), "{rest}");
    assert_eq!(
        rest["refused"],
        json!([{
            "path": "a.txt",
            "reason": "the child changed it back after the apply: the workspace still holds \
                       the applied edit. Read the copy and take the change back yourself, or \
                       discard the child",
        }]),
        "{rest}"
    );
    assert_eq!(rest["workspace_removed"], json!(false), "{rest}");
    assert_eq!(
        std::fs::read(s.work.join("a.txt")).unwrap(),
        b"child a\n",
        "the applied edit stands until the parent decides"
    );
    assert_eq!(
        std::fs::read(s.work.join("b.txt")).unwrap(),
        b"child b\n",
        "the path that was left all along came over"
    );
    assert!(!marker_gone(&s, &child_id), "the copy is kept");

    // A discard still takes what is left.
    s.send("clean up", CancellationToken::new()).await;
    let discarded = apply_of(&s, "call-discard").await;
    assert_eq!(discarded["workspace_removed"], json!(true), "{discarded}");
    assert!(marker_gone(&s, &child_id), "the copy is gone");
}

/// A path the parent already changed to the child's edit — the same change
/// made in both trees — has no entry in the merge's diff, so an apply that
/// answered only what it wrote would never name it: `applied` would be
/// empty, nothing would be refused, and the copy would linger with the
/// completion check failing forever. The apply answers it as applied with
/// no write of its own, so the marker records it and the copy completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_apply_answers_a_path_the_workspace_already_holds() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "edit a", "isolation": "worktree" }),
        )]),
        ("lead", 1) => text("ok"),
        ("writer", 0) => tool_calls(&[
            ("read-a", "read_file", json!({ "path": "a.txt" })),
            (
                "write-a",
                "write_file",
                json!({ "path": "a.txt", "content": "child a\n" }),
            ),
            ("rm-old", "shell", json!({ "command": "rm old.txt" })),
        ]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session(
        "dangerous",
        provider,
        &[("a.txt", "base a\n"), ("old.txt", "base old\n")],
    )
    .await;
    define(&s, agent("writer", &["read_file", "write_file", "shell"])).await;

    s.send("go", CancellationToken::new()).await;
    let child_id = spawn_child_id(&requests);

    // The parent makes the child's changes itself while the child ran:
    // both trees hold "child a\n" at a.txt against the base's "base a\n",
    // and both lack old.txt.
    std::fs::write(s.work.join("a.txt"), "child a\n").unwrap();
    std::fs::remove_file(s.work.join("old.txt")).unwrap();

    let changes = s
        .app
        .clone()
        .apply_child_changes(&s.id, &child_id, None, false, "")
        .await
        .expect("the apply answers");
    assert_eq!(
        changes.applied,
        vec!["a.txt".to_string(), "old.txt".to_string()],
        "{changes:?}"
    );
    assert_eq!(changes.already_applied, Vec::<String>::new(), "{changes:?}");
    assert!(changes.refused.is_empty(), "{changes:?}");
    assert!(changes.workspace_removed, "the copy completes: {changes:?}");
    assert_eq!(
        std::fs::read(s.work.join("a.txt")).unwrap(),
        b"child a\n",
        "the workspace keeps what both trees held"
    );
    assert!(
        s.work.join("old.txt").symlink_metadata().is_err(),
        "the deletion both trees had made stands"
    );
    assert!(marker_gone(&s, &child_id), "the copy is gone");
}

/// An apply finds the child after a daemon restart: the run table and the
/// roster are gone, and the saved sessions are the only record — the same
/// fallback a resume has. The marker, the copy and the shadow repo are on
/// disk under the data dir, so the apply works over a fresh engine on the
/// same data: by the child's session id, and by the alias its spawn
/// recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_apply_finds_the_child_after_a_daemon_restart() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "add a note", "isolation": "worktree" }),
        )]),
        ("lead", 1) => text("ok"),
        ("writer", 0) => tool_calls(&[
            (
                "child-notes",
                "write_file",
                json!({ "path": "notes.txt", "content": "hello\n" }),
            ),
            (
                "child-extra",
                "write_file",
                json!({ "path": "extra.txt", "content": "extra\n" }),
            ),
        ]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    // The data dir outlives the first engine: a second engine over the
    // same one is what a restart is.
    let dir = scratch_dir();
    let (app, parent_id, child_id, work) = {
        let s = test_session(
            fake_config_in(&dir, &["anthropic"]),
            provider,
            "dangerous",
            "",
        )
        .await;
        define(&s, agent("writer", &["write_file"])).await;
        s.send("go", CancellationToken::new()).await;
        (
            s.app.clone(),
            s.id.clone(),
            spawn_child_id(&requests),
            s.work.clone(),
        )
    };
    restart_daemon(app).await;

    let second =
        Arc::new(build_engine(fake_config_in(&dir, &["anthropic"])).expect("the second engine"));
    install_test_runtime(&second, &parent_id).await;

    // By the child's session id.
    let changes = second
        .clone()
        .apply_child_changes(
            &parent_id,
            &child_id,
            Some(vec!["notes.txt".into()]),
            false,
            "",
        )
        .await
        .expect("the apply finds the saved child by id");
    assert_eq!(changes.applied, ["notes.txt"], "{changes:?}");
    assert!(!changes.workspace_removed, "{changes:?}");
    assert_eq!(
        std::fs::read_to_string(work.join("notes.txt")).unwrap(),
        "hello\n"
    );

    // By the alias its spawn recorded.
    let changes = second
        .clone()
        .apply_child_changes(&parent_id, "add-a-note", None, false, "")
        .await
        .expect("the apply finds the saved child by alias");
    assert_eq!(changes.applied, ["extra.txt"], "{changes:?}");
    assert!(changes.workspace_removed, "{changes:?}");
    assert_eq!(
        std::fs::read_to_string(work.join("extra.txt")).unwrap(),
        "extra\n"
    );
}

/// A request that carries an action id owns one apply: a retry with the
/// same id gets the reply the first one produced, and the workspace is not
/// touched again. A failed apply forgets its id, so a retry of it runs for
/// real — only a reply is cached, never an error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_apply_with_a_repeated_action_id_reports_the_first_reply() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "write files", "isolation": "worktree" }),
        )]),
        ("lead", 1) => text("ok"),
        ("writer", 0) => tool_calls(&[
            (
                "write-a",
                "write_file",
                json!({ "path": "a.txt", "content": "child a\n" }),
            ),
            (
                "write-b",
                "write_file",
                json!({ "path": "b.txt", "content": "child b\n" }),
            ),
        ]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    define(&s, agent("writer", &["write_file"])).await;
    s.send("go", CancellationToken::new()).await;
    let child_id = spawn_child_id(&requests);

    // The first apply with this action id does the work and keeps the copy.
    let first = s
        .app
        .clone()
        .apply_child_changes(
            &s.id,
            &child_id,
            Some(vec!["a.txt".into()]),
            false,
            "apply-1",
        )
        .await
        .expect("the first apply runs");
    assert_eq!(first.applied, ["a.txt"], "{first:?}");
    assert!(!first.workspace_removed, "{first:?}");
    assert!(!marker_gone(&s, &child_id), "the copy is kept");

    // The retry with the same action id reports that reply, unchanged, and
    // applies nothing again.
    let retry = s
        .app
        .clone()
        .apply_child_changes(
            &s.id,
            &child_id,
            Some(vec!["a.txt".into()]),
            false,
            "apply-1",
        )
        .await
        .expect("the retry reports the first reply");
    assert_eq!(
        retry, first,
        "the retry is the first reply, not another apply"
    );
    assert!(!marker_gone(&s, &child_id), "the copy is still kept");

    // An apply that fails forgets its action id: the retry of it runs for
    // real, with the ask corrected.
    let error = s
        .app
        .clone()
        .apply_child_changes(
            &s.id,
            &child_id,
            Some(vec!["nope.txt".into()]),
            false,
            "apply-2",
        )
        .await
        .expect_err("the asked path was never changed");
    assert!(
        error.to_string().contains("did not change nope.txt"),
        "{error:#}"
    );
    let corrected = s
        .app
        .clone()
        .apply_child_changes(
            &s.id,
            &child_id,
            Some(vec!["b.txt".into()]),
            false,
            "apply-2",
        )
        .await
        .expect("the retried apply runs after the failure");
    assert_eq!(corrected.applied, ["b.txt"], "{corrected:?}");
    // Every changed path is taken now — a.txt by the first apply — so the
    // copy goes even though this ask named one path.
    assert!(corrected.workspace_removed, "{corrected:?}");
    assert!(marker_gone(&s, &child_id), "the copy is gone");
    assert_eq!(
        std::fs::read(s.work.join("a.txt")).unwrap(),
        b"child a\n",
        "the first apply's write stands"
    );
    assert_eq!(
        std::fs::read(s.work.join("b.txt")).unwrap(),
        b"child b\n",
        "the retried apply's write landed"
    );
}

/// The paths an apply is asked for are checked against what the child
/// changed: a path it never touched is an error naming it, and a path at or
/// under one the copy never covered — a nested repository of the workspace —
/// says so instead of silently applying nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_apply_refuses_a_path_the_child_never_changed_or_never_copied() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "write a file", "isolation": "worktree" }),
        )]),
        ("lead", 1) => text("ok"),
        ("writer", 0) => tool_calls(&[(
            "write-top",
            "write_file",
            json!({ "path": "top.txt", "content": "on top\n" }),
        )]),
        ("writer", 1) => text("done"),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[("keep.txt", "kept\n")]).await;
    git(&s.work, &["init", "-q"]);
    git(&s.work, &["add", "keep.txt"]);
    git(&s.work, &["commit", "-q", "-m", "base"]);
    // A repository inside the workspace: the copy holds it as an empty
    // directory, named in the changes payload's `skipped`.
    let nested = s.work.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("inner.txt"), "inner\n").unwrap();
    git(&nested, &["init", "-q"]);
    git(&nested, &["add", "inner.txt"]);
    git(&nested, &["commit", "-q", "-m", "nested"]);
    define(&s, agent("writer", &["write_file"])).await;
    s.send("go", CancellationToken::new()).await;
    let child_id = spawn_child_id(&requests);

    // A path at a skipped one.
    let error = s
        .app
        .clone()
        .apply_child_changes(&s.id, &child_id, Some(vec!["nested".into()]), false, "")
        .await
        .expect_err("the copy never held the nested repository");
    assert!(
        error.to_string().contains("never copied nested")
            && error.to_string().contains("nested repository, not copied"),
        "{error:#}"
    );
    // A path under a skipped one.
    let error = s
        .app
        .clone()
        .apply_child_changes(
            &s.id,
            &child_id,
            Some(vec!["nested/new.txt".into()]),
            false,
            "",
        )
        .await
        .expect_err("the copy never held anything under the nested repository");
    assert!(
        error.to_string().contains("never copied nested/new.txt"),
        "{error:#}"
    );
    // A path the child never changed at all, beside one it did: the error
    // names it, and nothing was applied.
    let error = s
        .app
        .clone()
        .apply_child_changes(
            &s.id,
            &child_id,
            Some(vec!["top.txt".into(), "nope.txt".into()]),
            false,
            "",
        )
        .await
        .expect_err("the child never changed nope.txt");
    assert!(
        error.to_string().contains("did not change nope.txt"),
        "{error:#}"
    );
    assert!(!s.work.join("top.txt").exists(), "nothing was applied");
    // The valid path alone still applies.
    let changes = s
        .app
        .clone()
        .apply_child_changes(&s.id, &child_id, Some(vec!["top.txt".into()]), false, "")
        .await
        .expect("the changed path applies");
    assert_eq!(changes.applied, ["top.txt"], "{changes:?}");
    assert!(changes.workspace_removed, "{changes:?}");
}

mod project;
