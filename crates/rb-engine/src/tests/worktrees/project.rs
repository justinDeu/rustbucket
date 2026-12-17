//! A real Git checkout belongs to the project. Shadow snapshot operations
//! must never take its index, alter its refs or discard local work.
use super::*;
use std::fs;

const ENABLE: &str = "rb.opt.spawn = { isolation = { project_worktrees = true } }";

fn commit_base(root: &Path) {
    git(root, &["init", "-q"]);
    fs::write(root.join("keep.txt"), "base\n").unwrap();
    fs::write(root.join(".gitignore"), "build/\n").unwrap();
    git(root, &["add", "keep.txt", ".gitignore"]);
    git(root, &["commit", "-qm", "base"]);
}

fn start() -> Vec<ProviderEvent> {
    tool_calls(&[(
        "begin",
        "spawn",
        json!({
            "agent":"writer","background": false, "task":"add notes","isolation":"project_worktree"
        }),
    )])
}

fn resume(request: &ProviderRequest) -> Vec<ProviderEvent> {
    tool_calls(&[(
        "again",
        "spawn",
        json!({
            "resume":spawn_ids_in(request)[0],"background": false, "task":"finish"
        }),
    )])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn project_worktree_is_a_branch_from_head_and_resumes_without_staging() {
    use std::os::unix::fs::PermissionsExt;
    let parent = Arc::new(std::sync::OnceLock::<PathBuf>::new());
    let path = parent.clone();
    let (provider, requests) = per_agent(move |who, n, request| match (who, n) {
        ("lead", 0) => start(),
        ("lead", 2) => resume(request),
        ("writer", 0) => tool_calls(&[(
            "outside",
            "write_file",
            json!({
                "path":path.get().unwrap().join("keep.txt"),"content":"overwrite"
            }),
        )]),
        ("writer", 1) => tool_calls(&[(
            "write",
            "write_file",
            json!({"path":"one.txt","content":"one\n"}),
        )]),
        ("writer", 3) => tool_calls(&[(
            "more",
            "write_file",
            json!({"path":"two.txt","content":"two\n"}),
        )]),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[]).await;
    parent.set(s.work.clone()).unwrap();
    super::super::session_options::install(&s, ENABLE).await;
    define(&s, agent("writer", &["write_file"])).await;
    commit_base(&s.work);
    let base = git_line(&s.work, &["rev-parse", "HEAD"]);
    let branch = git_line(&s.work, &["branch", "--show-current"]);
    fs::write(s.work.join("keep.txt"), "staged\n").unwrap();
    git(&s.work, &["add", "keep.txt"]);
    fs::write(s.work.join("keep.txt"), "unstaged\n").unwrap();
    fs::write(s.work.join("private.txt"), "untracked\n").unwrap();
    let hook = s.work.join(".git/hooks/post-checkout");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, "#!/bin/sh\necho incorrect > checkout-hook-ran\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let index = fs::read(s.work.join(".git/index")).unwrap();

    s.send("start", CancellationToken::new()).await;
    let first = changes_of(&s, "begin").await;
    let id = spawn_child_id(&requests);
    let child_branch = format!("rustbucket/{id}");
    assert_eq!(first["branch"], child_branch);
    assert_eq!(first["base_commit"], base);
    assert_eq!(first["files"][0]["path"], "one.txt");
    let dir = Path::new(first["workspace"].as_str().unwrap());
    assert_eq!(git_line(dir, &["branch", "--show-current"]), child_branch);
    assert_eq!(git_line(&s.work, &["rev-parse", &child_branch]), base);
    assert_eq!(fs::read(dir.join("keep.txt")).unwrap(), b"base\n");
    assert!(!dir.join("private.txt").exists());
    assert!(!dir.join("checkout-hook-ran").exists());
    assert_eq!(git_line(dir, &["diff", "--cached", "--name-only"]), "");
    let writer = requests_of(&requests, "writer");
    assert!(texts_of(&writer[0]).join("\n").contains(&child_branch));
    let (error, refused) = tool_result_in(&writer[1], "outside");
    assert!(
        refused && error.contains("which it may read but not write"),
        "{error}"
    );
    git(dir, &["add", "one.txt"]);
    git(dir, &["commit", "-qm", "task"]);
    let tip = git_line(dir, &["rev-parse", "HEAD"]);
    assert_ne!(tip, base);
    fs::write(dir.join("keep.txt"), "ready to commit\n").unwrap();
    git(dir, &["add", "keep.txt"]);
    fs::write(dir.join("keep.txt"), "later edit\n").unwrap();
    s.send("continue", CancellationToken::new()).await;
    let second = changes_of(&s, "again").await;
    assert_eq!(second["workspace"], first["workspace"]);
    assert_eq!(second["branch"], first["branch"]);
    assert_eq!(second["base_commit"], base);
    let listed = s.app.list_child_changes(&s.id, &id).await.unwrap();
    let files: Vec<_> = listed.files.iter().map(|file| file.path.as_str()).collect();
    assert_eq!(files, ["keep.txt", "one.txt", "two.txt"]);
    assert_eq!(listed.files[0].added, Some(1));
    assert_eq!(listed.files[1].status, "added");
    assert_eq!(git_line(dir, &["show", ":keep.txt"]), "ready to commit");
    assert_eq!(
        git_line(dir, &["diff", "--cached", "--name-only"]),
        "keep.txt"
    );
    for discard in [false, true] {
        let err = s
            .app
            .apply_child_changes(&s.id, &id, None, discard, "")
            .await
            .unwrap_err();
        assert!(err.to_string().contains(&child_branch), "{err}");
    }
    assert_eq!(fs::read(s.work.join(".git/index")).unwrap(), index);
    assert_eq!(git_line(&s.work, &["branch", "--show-current"]), branch);
    assert_eq!(git_line(&s.work, &["rev-parse", "HEAD"]), base);
    assert_eq!(fs::read(s.work.join("keep.txt")).unwrap(), b"unstaged\n");
    assert!(!s.work.join("one.txt").exists());

    s.app.delete_session(&s.id).await.unwrap();
    assert_eq!(git_line(&s.work, &["rev-parse", &child_branch]), tip);
    assert_eq!(fs::read(dir.join("two.txt")).unwrap(), b"two\n");
    assert_eq!(fs::read(dir.join("keep.txt")).unwrap(), b"later edit\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_worktree_removes_only_clean_checkouts_and_keeps_branches() {
    for ignored in [false, true] {
        let (provider, _) = per_agent(|who, n, _| match (who, n) {
            ("lead", 0) => start(),
            _ => text("ok"),
        });
        let s = workspace_session("regular", provider, &[]).await;
        super::super::session_options::install(&s, ENABLE).await;
        define(&s, agent("writer", &[])).await;
        commit_base(&s.work);
        s.send("start", CancellationToken::new()).await;
        let changes = changes_of(&s, "begin").await;
        let dir = Path::new(changes["workspace"].as_str().unwrap());
        let branch = changes["branch"].as_str().unwrap();
        if ignored {
            fs::create_dir(dir.join("build")).unwrap();
            fs::write(dir.join("build/keep"), "precious").unwrap();
        }
        s.app.delete_session(&s.id).await.unwrap();
        assert_eq!(dir.exists(), ignored);
        assert_eq!(
            git_line(&s.work, &["rev-parse", branch]),
            changes["base_commit"]
        );
        if ignored {
            assert_eq!(fs::read(dir.join("build/keep")).unwrap(), b"precious");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_worktree_refuses_a_switched_branch_on_resume_and_cleanup() {
    let (provider, _) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => start(),
        ("lead", 2) => resume(request),
        _ => text("ok"),
    });
    let s = workspace_session("dangerous", provider, &[]).await;
    super::super::session_options::install(&s, ENABLE).await;
    define(&s, agent("writer", &[])).await;
    commit_base(&s.work);
    s.send("start", CancellationToken::new()).await;
    let changes = changes_of(&s, "begin").await;
    let dir = Path::new(changes["workspace"].as_str().unwrap());
    git(dir, &["switch", "-qc", "mine"]);
    s.send("resume", CancellationToken::new()).await;
    let (output, failed) = s.result_of("again").await;
    assert!(failed && output.contains("changed branches"), "{output}");
    s.app.delete_session(&s.id).await.unwrap();
    assert_eq!(git_line(dir, &["branch", "--show-current"]), "mine");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_worktree_requires_explicit_opt_in_write_authority_and_a_commit() {
    for (mode, settings, repo, reason) in [
        ("dangerous", "", true, "isolation"),
        ("plan", ENABLE, true, "cannot create"),
        ("regular", ENABLE, false, "Git checkout with a commit"),
    ] {
        let (provider, requests) = per_agent(|who, n, _| match (who, n) {
            ("lead", 0) => start(),
            _ => text("ok"),
        });
        let s = workspace_session(mode, provider, &[]).await;
        super::super::session_options::install(&s, settings).await;
        define(&s, agent("writer", &[])).await;
        if repo {
            commit_base(&s.work);
        } else {
            git(&s.work, &["init", "-q"]);
        }
        let before = tree_digest(&s.work.join(".git"));
        s.send("start", CancellationToken::new()).await;
        let (output, failed) = s.result_of("begin").await;
        assert!(failed && output.contains(reason), "{mode}: {output}");
        assert!(requests_of(&requests, "writer").is_empty());
        assert_eq!(tree_digest(&s.work.join(".git")), before);
        assert!(worktree_entries(&s).is_empty());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_worktree_accepts_linked_roots_and_preserves_hidden_edits() {
    use rb_tools::project_worktree::ProjectWorktree;
    let dir = rb_testing::TestDir::new();
    let source = dir.join("original");
    let parent = dir.join("linked parent");
    let child = dir.join("child");
    fs::create_dir(&source).unwrap();
    commit_base(&source);
    git(
        &source,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            parent.to_str().unwrap(),
            "HEAD",
        ],
    );
    let sub = parent.join("subfolder");
    fs::create_dir(&sub).unwrap();
    let exec = rb_tools::exec::Exec::local();
    let error = ProjectWorktree::create(&exec, &sub, &child, "sub")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("repository root"), "{error}");
    assert!(!child.exists());
    let (project, base) = ProjectWorktree::create(&exec, &parent, &child, "linked")
        .await
        .unwrap();
    assert_eq!(git_line(&source, &["rev-parse", "rustbucket/linked"]), base);
    git(&child, &["update-index", "--assume-unchanged", "keep.txt"]);
    fs::write(child.join("keep.txt"), "private edits").unwrap();
    assert!(project.remove_clean(&exec, &parent, &child).await.is_err());
    assert_eq!(fs::read(child.join("keep.txt")).unwrap(), b"private edits");
}
