//! `rb.env`, `rb.path`, `rb.text` and `rb.store` from Lua: each function, and
//! what a plugin without the capability is refused.

use super::test_support::*;
use rb_testing::TestDir;
use serde_json::{Value, json};

fn host() -> (TestDir, std::sync::Arc<crate::script::LuaHost>) {
    let dir = TestDir::new();
    let host = host_in(dir.path(), dir.path());
    (dir, host)
}

// ---------------------------------------------------------------------------
// rb.env
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn env_get_reads_a_variable_for_the_user() {
    let (_dir, host) = host();
    let path = ok(&host, "user", r#"return rb.env.get("PATH")"#).await;
    assert_eq!(path, json!(std::env::var("PATH").unwrap()));
    let unset = ok(
        &host,
        "user",
        r#"return rb.env.get("RB_SURELY_NOT_SET_ANYWHERE")"#,
    )
    .await;
    assert_eq!(unset, Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn env_get_shows_a_plugin_only_the_variables_it_lists() {
    let (_dir, host) = host();
    plugins(
        &host,
        &[
            ("lists", json!({ "env": ["PATH"] }), json!([])),
            ("any", json!({ "env": true }), json!([])),
            ("none", json!({}), json!([])),
        ],
    );
    let code = r#"return { rb.env.get("PATH") ~= nil, rb.env.get("HOME") ~= nil }"#;
    assert_eq!(ok(&host, "plugin:lists", code).await, json!([true, false]));
    assert_eq!(ok(&host, "plugin:any", code).await, json!([true, true]));
    // No `env` capability at all is an error, not a silent nil.
    let error = refused(&host, "plugin:none", r#"return rb.env.get("PATH")"#).await;
    assert!(
        error.contains("rb.env.get: plugin none does not declare the env capability"),
        "{error}"
    );
}

// ---------------------------------------------------------------------------
// rb.path
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn path_functions_work_on_text() {
    let (_dir, host) = host();
    let got = ok(
        &host,
        "user",
        r#"
        return {
          rb.path.join("a", "b", "c.txt"),
          rb.path.join("a", "/abs"),
          rb.path.dirname("a/b/c.txt"),
          rb.path.basename("a/b/c.txt"),
          rb.path.ext("a/b/c.tar.gz"),
          rb.path.normalize("a/./b/../c//d"),
          rb.path.is_absolute("/x"),
          rb.path.is_absolute("x"),
          rb.path.relative("/a/b/c", "/a"),
          rb.path.relative("/a", "rel") == nil,
          rb.path.glob_match("src/**/*.rs", "src/a/b.rs"),
          rb.path.glob_match("*.rs", "a/b.rs"),
        }
        "#,
    )
    .await;
    assert_eq!(
        got,
        json!([
            "a/b/c.txt",
            "/abs",
            "a/b",
            "c.txt",
            "gz",
            "a/c/d",
            true,
            false,
            "b/c",
            true,
            true,
            false
        ])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn path_expand_replaces_a_leading_tilde_with_the_home_directory() {
    let (dir, host) = host();
    let home = dir.path().join("home");
    let got = ok(
        &host,
        "user",
        r#"return { rb.path.expand("~"), rb.path.expand("~/x/y"), rb.path.expand("a/~"), rb.path.expand("~other") }"#,
    )
    .await;
    let home = home.to_string_lossy();
    assert_eq!(got, json!([home, format!("{home}/x/y"), "a/~", "~other"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn path_glob_match_refuses_a_bad_pattern() {
    let (_dir, host) = host();
    let error = refused(&host, "user", r#"return rb.path.glob_match("[", "x")"#).await;
    assert!(error.contains("rb.path.glob_match:"), "{error}");
}

// ---------------------------------------------------------------------------
// rb.text
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_functions_measure_cut_wrap_and_diff() {
    let (_dir, host) = host();
    let got = ok(
        &host,
        "user",
        r#"
        return {
          rb.text.width("日本a"),
          rb.text.truncate("hello world", 8),
          rb.text.truncate("hello world", 8, "..."),
          rb.text.truncate("short", 8),
          rb.text.wrap("aaa bbb ccc", 7),
          rb.text.lines("a\nb\n"),
          rb.text.diff("a\nb\n", "a\nB\n", { context = 0, a_name = "x", b_name = "y" }),
          rb.text.diff("same\n", "same\n"),
        }
        "#,
    )
    .await;
    assert_eq!(got[0], json!(5));
    assert_eq!(got[1], json!("hello w\u{2026}"));
    assert_eq!(got[2], json!("hello..."));
    assert_eq!(got[3], json!("short"));
    assert_eq!(got[4], json!(["aaa bbb", "ccc"]));
    assert_eq!(got[5], json!(["a", "b"]));
    let diff = got[6].as_str().unwrap();
    assert!(diff.starts_with("--- x\n+++ y\n"), "{diff}");
    assert!(diff.contains("-b\n+B\n"), "{diff}");
    assert_eq!(got[7], json!(""));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_functions_refuse_bad_arguments() {
    let (_dir, host) = host();
    for (code, needle) in [
        (r#"return rb.text.wrap("x", 0)"#, "width must be at least 1"),
        (
            r#"return rb.text.truncate("x", -1)"#,
            "width must not be negative",
        ),
        (
            r#"return rb.text.diff("a", "b", { colour = true })"#,
            "unknown option",
        ),
    ] {
        let error = refused(&host, "user", code).await;
        assert!(error.contains(needle), "{code}: {error}");
    }
}

// ---------------------------------------------------------------------------
// rb.store
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_keeps_json_values_by_key() {
    let (_dir, host) = host();
    let got = ok(
        &host,
        "user",
        r#"
        rb.store.set("n", 3)
        rb.store.set("list", { 1, 2, { deep = rb.json.null } })
        rb.store.set("text", "héllo")
        rb.store.set("flag", false)
        local list = rb.store.get("list")
        local out = {
          rb.store.get("n"),
          #list, list[3].deep == rb.json.null,
          rb.store.get("text"),
          rb.store.get("flag"),
          rb.store.get("missing") == nil,
          rb.store.keys(),
          rb.store.keys("l"),
        }
        rb.store.delete("n")
        rb.store.delete("never-there")
        out[#out + 1] = rb.store.keys()
        rb.store.set("flag", nil)
        out[#out + 1] = rb.store.get("flag") == nil
        return out
        "#,
    )
    .await;
    assert_eq!(got[0], json!(3));
    assert_eq!(got[1], json!(3));
    assert_eq!(got[2], json!(true));
    assert_eq!(got[3], json!("héllo"));
    assert_eq!(got[4], json!(false));
    assert_eq!(got[5], json!(true));
    assert_eq!(got[6], json!(["flag", "list", "n", "text"]));
    assert_eq!(got[7], json!(["list"]));
    assert_eq!(got[8], json!(["flag", "list", "text"]));
    assert_eq!(got[9], json!(true), "nil removes a key");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_is_per_plugin_and_survives_a_new_vm() {
    let (dir, host) = host();
    ok(&host, "plugin:a", r#"rb.store.set("k", "from a")"#).await;
    ok(&host, "plugin:b", r#"rb.store.set("k", "from b")"#).await;
    ok(&host, "user", r#"rb.store.set("k", "from the user")"#).await;
    assert_eq!(
        ok(&host, "plugin:a", r#"return rb.store.get("k")"#).await,
        json!("from a")
    );
    assert_eq!(
        ok(&host, "plugin:b", r#"return rb.store.get("k")"#).await,
        json!("from b")
    );
    assert_eq!(
        ok(&host, "user", r#"return rb.store.get("k")"#).await,
        json!("from the user")
    );
    for namespace in ["a", "b", "_user"] {
        assert!(
            dir.path()
                .join("plugin-data")
                .join(namespace)
                .join("store.json")
                .is_file()
        );
    }
    // A new VM over the same data directory, as a daemon restart makes.
    let again = host_in(dir.path(), dir.path());
    assert_eq!(
        ok(&again, "plugin:a", r#"return rb.store.get("k")"#).await,
        json!("from a")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_keeps_a_projects_values_apart_from_the_users() {
    let (dir, host) = host();
    ok(&host, "project", r#"rb.store.set("k", "project's")"#).await;
    assert_eq!(
        ok(&host, "user", r#"return rb.store.get("k")"#).await,
        Value::Null
    );
    let other_project = TestDir::new();
    let other = host_in(dir.path(), other_project.path());
    assert_eq!(
        ok(&other, "project", r#"return rb.store.get("k")"#).await,
        Value::Null
    );
    assert_eq!(
        ok(&host, "project", r#"return rb.store.get("k")"#).await,
        json!("project's")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_without_a_directory_has_no_store_and_shares_none() {
    let (dir, _host) = host();
    let host = host_in(dir.path(), dir.path());
    let mut context = host.context();
    context.project_dir = None;
    host.set_context(context);
    let error = refused(&host, "project", r#"rb.store.set("k", 1)"#).await;
    assert!(error.contains("no trusted project directory"), "{error}");
    let error = refused(&host, "project", r#"return rb.plugin.data_dir()"#).await;
    assert!(error.contains("no trusted project directory"), "{error}");
    assert!(!dir.path().join("plugin-data").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_plugin_name_reaches_the_users_or_a_projects_store() {
    use sha2::{Digest, Sha256};
    let (dir, host) = host();
    ok(&host, "project", r#"rb.store.set("k", "project's")"#).await;
    ok(&host, "user", r#"rb.store.set("k", "user's")"#).await;
    // The namespace the project's store had before its directory left the
    // plugin name space, as a plugin name.
    let cwd = host.context().cwd.unwrap();
    let digest = Sha256::digest(cwd.to_string_lossy().as_bytes());
    let hash: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    for name in [format!("project-{hash}"), "user".to_string()] {
        let owner = format!("plugin:{name}");
        assert_eq!(
            ok(&host, &owner, r#"return rb.store.get("k")"#).await,
            Value::Null,
            "{name}"
        );
        let own = ok(&host, &owner, r#"return rb.plugin.data_dir()"#).await;
        assert_eq!(
            own,
            json!(dir.path().join("plugin-data").join(&name).to_string_lossy())
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_refuses_a_namespace_past_one_mebibyte_and_bad_keys() {
    let (_dir, host) = host();
    let error = refused(
        &host,
        "user",
        r#"rb.store.set("big", string.rep("x", 1024 * 1024 + 10))"#,
    )
    .await;
    assert!(error.contains("would pass its 1048576 byte cap"), "{error}");
    assert_eq!(
        ok(&host, "user", r#"return rb.store.get("big")"#).await,
        Value::Null
    );
    let error = refused(&host, "user", r#"rb.store.get("")"#).await;
    assert!(error.contains("a key is 1 to 256 bytes"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_does_not_overwrite_a_file_that_is_not_an_object() {
    let (dir, host) = host();
    let path = dir.path().join("plugin-data/_user");
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(path.join("store.json"), "[1, 2]").unwrap();
    let error = refused(&host, "user", r#"rb.store.set("k", 1)"#).await;
    assert!(error.contains("is not a JSON object"), "{error}");
    assert_eq!(
        std::fs::read_to_string(path.join("store.json")).unwrap(),
        "[1, 2]"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_in_parallel_sessions_loses_no_key() {
    let (_dir, host) = host();
    let writers = (0..8).map(|n| {
        let host = host.clone();
        async move {
            ok(&host, "plugin:p", &format!(r#"rb.store.set("k{n}", {n})"#)).await;
        }
    });
    futures_util::future::join_all(writers).await;
    let keys = ok(&host, "plugin:p", r#"return rb.store.keys()"#).await;
    assert_eq!(keys.as_array().unwrap().len(), 8, "{keys}");
}

#[test]
fn store_without_a_data_directory_says_so() {
    let host = crate::script::LuaHost::new().unwrap();
    let error = host
        .lua()
        .load(r#"rb.store.set("k", 1)"#)
        .exec()
        .unwrap_err()
        .to_string();
    assert!(error.contains("this host has no data directory"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn data_dir_is_the_plugins_own_directory_made_on_first_use() {
    let (dir, host) = host();
    let got = ok(&host, "plugin:notes", r#"return rb.plugin.data_dir()"#).await;
    let expected = dir.path().join("plugin-data/notes");
    assert_eq!(got, json!(expected.to_string_lossy()));
    assert!(expected.is_dir());
    // Your own files have a namespace of their own.
    let user = ok(&host, "user", r#"return rb.plugin.data_dir()"#).await;
    assert_eq!(
        user,
        json!(dir.path().join("plugin-data/_user").to_string_lossy())
    );
}

#[test]
fn data_dir_without_a_data_directory_says_so() {
    let host = crate::script::LuaHost::new().unwrap();
    let error = host
        .lua()
        .load(r#"rb.plugin.data_dir()"#)
        .exec()
        .unwrap_err()
        .to_string();
    assert!(error.contains("this host has no data directory"), "{error}");
}
