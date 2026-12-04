//! `rb.fs` from Lua: every function against a real directory, and the scopes
//! a plugin's manifest gives it (plugins 6.3).

use super::test_support::*;
use rb_testing::TestDir;
use serde_json::{Value, json};
use std::sync::Arc;

fn setup() -> (TestDir, Arc<crate::script::LuaHost>) {
    let dir = TestDir::new();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::create_dir_all(root.join("work")).unwrap();
    let host = host_in(&root.join("data"), &root.join("work"));
    (dir, host)
}

fn root(dir: &TestDir) -> std::path::PathBuf {
    std::fs::canonicalize(dir.path()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_user_reads_and_writes_files_and_relative_paths_start_in_the_session_directory() {
    let (dir, host) = setup();
    let got = ok(
        &host,
        "user",
        r#"
        rb.fs.write("a.txt", "one\n")
        rb.fs.append("a.txt", "two\n")
        rb.fs.write("sub/deep/b.txt", "x", { mkdir = true })
        rb.fs.mkdir("made/more")
        return {
          rb.fs.read("a.txt"),
          rb.fs.exists("a.txt"), rb.fs.exists("nope"), rb.fs.exists("made/more"),
          rb.fs.read("sub/deep/b.txt"),
          rb.fs.sha256("a.txt"),
        }
        "#,
    )
    .await;
    assert_eq!(got[0], json!("one\ntwo\n"));
    assert_eq!(got[1], json!(true));
    assert_eq!(got[2], json!(false));
    assert_eq!(got[3], json!(true));
    assert_eq!(got[4], json!("x"));
    assert_eq!(
        std::fs::read_to_string(root(&dir).join("work/a.txt")).unwrap(),
        "one\ntwo\n"
    );
    assert_eq!(got[5].as_str().unwrap().len(), 64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sha256_is_the_hash_of_the_content() {
    let (_dir, host) = setup();
    // The hash of the three bytes "abc".
    let got = ok(
        &host,
        "user",
        r#"rb.fs.write("abc", "abc") return rb.fs.sha256("abc")"#,
    )
    .await;
    assert_eq!(
        got,
        json!("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_raises_over_max_bytes_and_write_is_atomic() {
    let (dir, host) = setup();
    let error = refused(
        &host,
        "user",
        r#"rb.fs.write("big", string.rep("x", 100)) return rb.fs.read("big", { max_bytes = 10 })"#,
    )
    .await;
    assert!(error.contains("100 bytes, over max_bytes (10)"), "{error}");
    ok(&host, "user", r#"rb.fs.write("f", "new")"#).await;
    // No temporary file is left beside the target.
    let names: Vec<String> = std::fs::read_dir(root(&dir).join("work"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names.iter().all(|name| !name.ends_with(".tmp")),
        "{names:?}"
    );
    // Without `atomic` it writes in place; a missing directory is an error.
    ok(
        &host,
        "user",
        r#"rb.fs.write("g", "plain", { atomic = false })"#,
    )
    .await;
    let error = refused(&host, "user", r#"rb.fs.write("no/such/dir/f", "x")"#).await;
    assert!(error.contains("rb.fs.write:"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn realpath_follows_links_and_is_nil_for_nothing() {
    let (dir, host) = setup();
    std::fs::write(root(&dir).join("work/a.txt"), "x").unwrap();
    std::os::unix::fs::symlink("a.txt", root(&dir).join("work/link")).unwrap();
    let got = ok(
        &host,
        "user",
        r#"return { rb.fs.realpath("link"), rb.fs.realpath("a.txt"), rb.fs.realpath("missing") == nil }"#,
    )
    .await;
    let real = got[0].as_str().unwrap();
    assert!(real.ends_with("/work/a.txt"), "{real}");
    assert_eq!(got[0], got[1]);
    assert_eq!(got[2], json!(true));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stat_list_rename_and_remove_describe_and_change_the_tree() {
    let (dir, host) = setup();
    std::os::unix::fs::symlink("a.txt", root(&dir).join("work/link")).unwrap();
    let got = ok(
        &host,
        "user",
        r#"
        rb.fs.write("a.txt", "12345")
        rb.fs.mkdir("d")
        local file, dir, link = rb.fs.stat("a.txt"), rb.fs.stat("d"), rb.fs.stat("link")
        local listing = {}
        for _, e in ipairs(rb.fs.list(".")) do listing[#listing + 1] = e.name .. ":" .. e.kind end
        rb.fs.rename("a.txt", "d/b.txt")
        local moved = rb.fs.exists("d/b.txt") and not rb.fs.exists("a.txt")
        rb.fs.remove("d/b.txt")
        rb.fs.remove("link")
        rb.fs.mkdir("tree/x/y")
        rb.fs.write("tree/x/y/f", "1")
        local nonrecursive = pcall(rb.fs.remove, "tree")
        rb.fs.remove("tree", { recursive = true })
        return {
          file.kind, file.size, file.mtime > 1e9, file.mtime_ns > 1e18, file.mode > 0,
          dir.kind, link.kind, rb.fs.stat("missing") == nil,
          listing, moved, nonrecursive, rb.fs.exists("tree"),
        }
        "#,
    )
    .await;
    assert_eq!(
        got,
        json!([
            "file",
            5,
            true,
            true,
            true,
            "dir",
            "symlink",
            true,
            ["a.txt:file", "d:dir", "link:symlink"],
            true,
            false,
            false
        ])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn glob_finds_files_by_pattern_and_honors_hidden_and_gitignore() {
    let (dir, host) = setup();
    let work = root(&dir).join("work");
    for path in [
        "a.rs",
        "src/b.rs",
        "src/deep/c.rs",
        "src/d.txt",
        ".hidden/e.rs",
        "target/f.rs",
    ] {
        let full = work.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, "x").unwrap();
    }
    std::fs::write(work.join(".gitignore"), "target/\n").unwrap();
    let got = ok(
        &host,
        "user",
        r#"
        return {
          rb.fs.glob("*.rs"),
          rb.fs.glob("src/**/*.rs"),
          rb.fs.glob("*.rs", { hidden = true }),
          rb.fs.glob("*.rs", { gitignore = false }),
          rb.fs.glob("*.rs", { max = 2 }),
          rb.fs.glob("*.txt", { cwd = "src" }),
        }
        "#,
    )
    .await;
    assert_eq!(got[0], json!(["a.rs", "src/b.rs", "src/deep/c.rs"]));
    assert_eq!(got[1], json!(["src/b.rs", "src/deep/c.rs"]));
    assert_eq!(
        got[2],
        json!([".hidden/e.rs", "a.rs", "src/b.rs", "src/deep/c.rs"])
    );
    assert_eq!(
        got[3],
        json!(["a.rs", "src/b.rs", "src/deep/c.rs", "target/f.rs"])
    );
    assert_eq!(got[4].as_array().unwrap().len(), 2);
    assert_eq!(got[5], json!(["d.txt"]));
}

const EVERY_CALL: [(&str, &str); 12] = [
    ("rb.fs.read", r#"rb.fs.read("/tmp/x")"#),
    ("rb.fs.write", r#"rb.fs.write("/tmp/x", "y")"#),
    ("rb.fs.append", r#"rb.fs.append("/tmp/x", "y")"#),
    ("rb.fs.exists", r#"rb.fs.exists("/tmp/x")"#),
    ("rb.fs.stat", r#"rb.fs.stat("/tmp/x")"#),
    ("rb.fs.realpath", r#"rb.fs.realpath("/tmp/x")"#),
    ("rb.fs.list", r#"rb.fs.list("/tmp")"#),
    ("rb.fs.glob", r#"rb.fs.glob("*", { cwd = "/tmp" })"#),
    ("rb.fs.mkdir", r#"rb.fs.mkdir("/tmp/x")"#),
    ("rb.fs.remove", r#"rb.fs.remove("/tmp/x")"#),
    ("rb.fs.rename", r#"rb.fs.rename("/tmp/x", "/tmp/y")"#),
    ("rb.fs.sha256", r#"rb.fs.sha256("/tmp/x")"#),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_without_the_capability_is_refused_by_every_function() {
    let (_dir, host) = setup();
    plugins(&host, &[("bare", json!({}), json!([]))]);
    for (name, code) in EVERY_CALL {
        let error = refused(&host, "plugin:bare", code).await;
        assert!(
            error.contains(&format!("{name}: plugin bare does not declare the fs.")),
            "{name}: {error}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_may_read_where_only_reading_is_declared() {
    let (dir, host) = setup();
    let work = root(&dir).join("work");
    std::fs::write(work.join("f"), "data").unwrap();
    plugins(
        &host,
        &[(
            "reader",
            json!({ "fs": { "read": ["$cwd"], "write": [] } }),
            json!([]),
        )],
    );
    assert_eq!(
        ok(&host, "plugin:reader", r#"return rb.fs.read("f")"#).await,
        json!("data")
    );
    let error = refused(&host, "plugin:reader", r#"rb.fs.write("f", "x")"#).await;
    assert!(
        error.contains("rb.fs.write: plugin reader does not declare the fs.write capability"),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_is_held_to_its_scopes_through_dots_and_symlinks() {
    let (dir, host) = setup();
    let base = root(&dir);
    std::fs::create_dir_all(base.join("outside")).unwrap();
    std::fs::write(base.join("outside/secret"), "s3cret").unwrap();
    std::os::unix::fs::symlink(base.join("outside"), base.join("work/escape")).unwrap();
    plugins(
        &host,
        &[(
            "scoped",
            json!({ "fs": { "read": ["$cwd", "$data"], "write": ["$data"] } }),
            json!([]),
        )],
    );
    // Inside the scope.
    std::fs::write(base.join("work/in"), "ok").unwrap();
    assert_eq!(
        ok(&host, "plugin:scoped", r#"return rb.fs.read("in")"#).await,
        json!("ok")
    );
    // `$data` is the plugin's own directory under the data dir.
    ok(
        &host,
        "plugin:scoped",
        &format!(
            r#"rb.fs.write("{}/plugin-data/scoped/own", "mine", {{ mkdir = true }})"#,
            base.join("data").display()
        ),
    )
    .await;
    // Outside it: a plain path, a `..` walk and a symlink out.
    for code in [
        format!(r#"return rb.fs.read("{}/outside/secret")"#, base.display()),
        r#"return rb.fs.read("../outside/secret")"#.to_string(),
        r#"return rb.fs.read("escape/secret")"#.to_string(),
        r#"rb.fs.write("w", "x")"#.to_string(),
        format!(
            r#"rb.fs.write("{}/data/plugin-data/other/f", "x", {{ mkdir = true }})"#,
            base.display()
        ),
    ] {
        let error = refused(&host, "plugin:scoped", &code).await;
        assert!(error.contains("may not"), "{code}: {error}");
        assert!(error.contains("covers it"), "{code}: {error}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rename_needs_write_scope_for_both_paths() {
    let (dir, host) = setup();
    let base = root(&dir);
    std::fs::create_dir_all(base.join("a")).unwrap();
    std::fs::create_dir_all(base.join("b")).unwrap();
    std::fs::write(base.join("a/f"), "x").unwrap();
    plugins(
        &host,
        &[(
            "mover",
            json!({ "fs": { "read": [], "write": [format!("{}/a", base.display())] } }),
            json!([]),
        )],
    );
    let error = refused(
        &host,
        "plugin:mover",
        &format!(r#"rb.fs.rename("{0}/a/f", "{0}/b/f")"#, base.display()),
    )
    .await;
    assert!(error.contains("may not write"), "{error}");
    ok(
        &host,
        "plugin:mover",
        &format!(r#"rb.fs.rename("{0}/a/f", "{0}/a/g")"#, base.display()),
    )
    .await;
    assert!(base.join("a/g").is_file());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_takes_a_link_and_not_what_it_points_at() {
    let (dir, host) = setup();
    let base = root(&dir);
    std::fs::write(base.join("outside"), "keep").unwrap();
    std::os::unix::fs::symlink(base.join("outside"), base.join("work/link")).unwrap();
    plugins(
        &host,
        &[(
            "cleaner",
            json!({ "fs": { "read": [], "write": [format!("{}/work", base.display())] } }),
            json!([]),
        )],
    );
    ok(
        &host,
        "plugin:cleaner",
        &format!(r#"rb.fs.remove("{}/work/link")"#, base.display()),
    )
    .await;
    assert!(!base.join("work/link").exists());
    assert_eq!(
        std::fs::read_to_string(base.join("outside")).unwrap(),
        "keep"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_option_is_named() {
    let (_dir, host) = setup();
    for (code, needle) in [
        (r#"rb.fs.read("x", { max = 1 })"#, "unknown option"),
        (
            r#"rb.fs.write("x", "y", { atomic = "yes" })"#,
            "option atomic must be a boolean",
        ),
        (r#"rb.fs.read("")"#, "the path is empty"),
    ] {
        let error = refused(&host, "user", code).await;
        assert!(error.contains(needle), "{code}: {error}");
    }
    let _ = Value::Null;
}

// plugins 1.2: `$cwd` is the working directory and the directories added to
// the workspace. A directory added for reading only is not one to write.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cwd_covers_the_directories_added_to_the_workspace() {
    use crate::script::SessionDir;
    let (dir, host) = setup();
    let base = root(&dir);
    for sub in ["shared", "reference", "elsewhere"] {
        std::fs::create_dir_all(base.join(sub)).unwrap();
        std::fs::write(base.join(sub).join("f"), sub).unwrap();
    }
    plugins(
        &host,
        &[(
            "scoped",
            json!({ "fs": { "read": ["$cwd"], "write": ["$cwd"] } }),
            json!([]),
        )],
    );
    let read = |sub: &str| format!(r#"return rb.fs.read("{}/{sub}/f")"#, base.display());
    let before = refused(&host, "plugin:scoped", &read("shared")).await;
    assert!(before.contains("covers it"), "{before}");

    // `/add-dir shared`, and a read-only root `reference`.
    host.set_session_dirs(
        "s1",
        vec![
            SessionDir {
                path: base.join("work"),
                writable: true,
            },
            SessionDir {
                path: base.join("shared"),
                writable: true,
            },
            SessionDir {
                path: base.join("reference"),
                writable: false,
            },
        ],
    );
    assert_eq!(
        ok(&host, "plugin:scoped", &read("shared")).await,
        json!("shared")
    );
    assert_eq!(
        ok(&host, "plugin:scoped", &read("reference")).await,
        json!("reference")
    );
    let write = |sub: &str| format!(r#"rb.fs.write("{}/{sub}/g", "x")"#, base.display());
    ok(&host, "plugin:scoped", &write("shared")).await;
    let error = refused(&host, "plugin:scoped", &write("reference")).await;
    assert!(error.contains("covers it"), "{error}");
    let error = refused(&host, "plugin:scoped", &read("elsewhere")).await;
    assert!(error.contains("covers it"), "{error}");
    assert_eq!(
        ok(
            &host,
            "plugin:scoped",
            r#"return rb.fs.read("../shared/f")"#
        )
        .await,
        json!("shared")
    );

    // A session the host was not told of keeps the VM's own directory.
    let other = run_as(&host, "plugin:scoped", "s2", &read("shared"))
        .await
        .unwrap_err()
        .to_string();
    assert!(other.contains("covers it"), "{other}");
}
