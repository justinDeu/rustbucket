//! The specs of the runtime and the bundled plugins, run under cargo and
//! through the binary (`plugins.md` 13, `shipped-plugins.md` 1).
//!
//! One test per component or plugin directory runs its specs with the runner
//! `rustbucket plugin test` uses, on the files as they are on disk. A test lists
//! `runtime/` and `plugins/` against the names below, so a new one cannot
//! skip its specs, and a directory whose `tests/` holds no spec fails the
//! list.

use crate::harness::{Env, Script};
use std::path::{Path, PathBuf};

fn repo_dir(dir: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(dir)
}

/// The plugin directories under `root` that hold no `tests/*_spec.lua` and no
/// `tests/*_ui_spec.lua`, by name.
fn without_specs(root: &Path) -> Vec<String> {
    let mut missing = Vec::new();
    for entry in std::fs::read_dir(root)
        .expect("the plugins directory")
        .flatten()
    {
        // `runtime/doc` is the runtime's documentation.
        if !entry.path().is_dir() || entry.file_name() == "doc" {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let specs = rb_engine::test_api::spec_files(&entry.path(), false).len()
            + rb_engine::test_api::spec_files(&entry.path(), true).len();
        if specs == 0 {
            missing.push(name);
        }
    }
    missing.sort();
    missing
}

fn plugin_names(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(root)
        .expect("the plugins directory")
        .flatten()
        .filter(|entry| entry.path().is_dir() && entry.file_name() != "doc")
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names
}

async fn specs_of(dir: &str, name: &str) {
    let dir = repo_dir(dir).join(name);
    let report = rustbucket::run_specs(&dir, None)
        .await
        .unwrap_or_else(|e| panic!("{name}: {e:#}"));
    assert!(
        report.ok(),
        "{name}: {}\n{}",
        report.summary(),
        report.failure_lines().join("\n")
    );
    assert!(report.passed() > 0, "{name} has specs that ran");
}

macro_rules! plugin_specs {
    ($($test:ident: $dir:literal / $name:literal,)*) => {
        const DIRS: &[(&str, &str)] = &[$(($dir, $name)),*];
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn $test() {
                specs_of($dir, $name).await;
            }
        )*
    };
}

plugin_specs! {
    dictation_specs_pass: "plugins" / "dictation",
    git_specs_pass: "plugins" / "git",
    vim_specs_pass: "plugins" / "vim",
    agents_specs_pass: "runtime" / "agents",
    export_specs_pass: "runtime" / "export",
    format_specs_pass: "runtime" / "format",
    health_specs_pass: "runtime" / "health",
    kit_specs_pass: "runtime" / "kit",
    msg_specs_pass: "runtime" / "msg",
    permissions_specs_pass: "runtime" / "permissions",
    prompt_specs_pass: "runtime" / "prompt",
    providers_specs_pass: "runtime" / "providers",
    reminders_specs_pass: "runtime" / "reminders",
    rustbucket_specs_pass: "runtime" / "rustbucket",
    selfdev_specs_pass: "runtime" / "selfdev",
    teams_ui_specs_pass: "runtime" / "teams-ui",
    themes_specs_pass: "runtime" / "themes",
    todo_specs_pass: "runtime" / "todo",
    ui_specs_pass: "runtime" / "ui",
    update_ui_specs_pass: "runtime" / "update-ui",
    usage_status_specs_pass: "runtime" / "usage-status",
    util_specs_pass: "runtime" / "util",
}

#[test]
fn every_component_and_plugin_directory_has_a_test_above_and_specs_below() {
    for dir in ["runtime", "plugins"] {
        let root = repo_dir(dir);
        let listed: Vec<&str> = DIRS
            .iter()
            .filter(|(of, _)| *of == dir)
            .map(|(_, name)| *name)
            .collect();
        assert_eq!(
            plugin_names(&root),
            listed,
            "a {dir} directory needs a line in plugin_specs! above"
        );
        assert_eq!(without_specs(&root), Vec::<String>::new());
    }
}

#[test]
fn a_plugin_directory_without_specs_fails_the_list() {
    let dir = rb_testing::TestDir::new();
    let with = dir.create_dir("has-specs/tests");
    std::fs::write(with.join("a_spec.lua"), "").unwrap();
    let ui = dir.create_dir("has-ui-specs/tests");
    std::fs::write(ui.join("a_ui_spec.lua"), "").unwrap();
    dir.create_dir("no-tests");
    let empty = dir.create_dir("empty-tests/tests");
    std::fs::write(empty.join("helper.lua"), "").unwrap();
    assert_eq!(without_specs(&dir), ["empty-tests", "no-tests"]);
}

// ---------------------------------------------------------------------------
// The binary
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_binary_passes_the_specs_of_the_permissions_component_outside_cargo() {
    let env = Env::new(Script::new()).await;
    let dir = repo_dir("runtime").join("permissions");
    let out = env.rb(&["plugin", "test", &dir.to_string_lossy()]).await;
    assert_eq!(
        out.code,
        Some(0),
        "stdout: {}\nstderr: {}",
        out.stdout,
        out.stderr
    );
    assert!(out.stdout.contains("0 failed"), "stdout: {}", out.stdout);
}

fn write_plugin(parent: &Path, name: &str, spec: Option<&str>) -> PathBuf {
    let dir = parent.join(name);
    std::fs::create_dir_all(dir.join("tests")).unwrap();
    std::fs::write(
        dir.join("plugin.json"),
        format!(r#"{{ "name": "{name}", "version": "1.0.0", "api": ">=1, <2" }}"#),
    )
    .unwrap();
    if let Some(spec) = spec {
        std::fs::write(dir.join("tests/x_spec.lua"), spec).unwrap();
    }
    dir
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_spec_exits_1_and_names_the_file_the_line_and_the_test() {
    let env = Env::new(Script::new()).await;
    let dir = write_plugin(
        env.root(),
        "broken",
        Some(
            "it('adds', function()\n  assert.equal(1 + 1, 3)\nend)\nit('passes', function() end)\n",
        ),
    );
    let out = env.rb(&["plugin", "test", &dir.to_string_lossy()]).await;
    assert_eq!(
        out.code,
        Some(1),
        "stdout: {}\nstderr: {}",
        out.stdout,
        out.stderr
    );
    let lines: Vec<&str> = out.stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{}", out.stdout);
    assert!(
        lines[0].ends_with("tests/x_spec.lua:2: adds: expected 3, got 2"),
        "{}",
        lines[0]
    );
    assert_eq!(lines[1], "1 passed, 1 failed, 0 pending");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filter_and_json_narrow_and_shape_the_output() {
    let env = Env::new(Script::new()).await;
    let dir = write_plugin(
        env.root(),
        "two",
        Some(
            "it('first one', function() end)\nit('second one', function() assert.equal(1, 2) end)\n",
        ),
    );
    let out = env
        .rb(&[
            "plugin",
            "test",
            &dir.to_string_lossy(),
            "--filter",
            "first",
        ])
        .await;
    assert_eq!(out.code, Some(0), "{}", out.stdout);
    assert_eq!(out.stdout.trim(), "1 passed, 0 failed, 0 pending");

    let out = env
        .rb(&["plugin", "test", &dir.to_string_lossy(), "--json"])
        .await;
    assert_eq!(out.code, Some(1));
    let report = out.json();
    assert_eq!(report["passed"], 1);
    assert_eq!(report["failed"], 1);
    let tests = &report["files"][0]["tests"];
    assert_eq!(tests[1]["status"], "failed");
    assert_eq!(tests[1]["line"], 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_keeps_its_line_in_a_deep_plugin_directory() {
    // Lua shortens a chunk name of 60 characters or more in its positions.
    let env = Env::new(Script::new()).await;
    let name = "p".repeat(70);
    let dir = write_plugin(
        env.root(),
        &name,
        Some("it('adds', function()\n  assert.equal(1 + 1, 3)\nend)\n"),
    );
    assert!(dir.to_string_lossy().len() > 60);
    let out = env.rb(&["plugin", "test", &dir.to_string_lossy()]).await;
    assert_eq!(out.code, Some(1), "{}", out.stdout);
    let first = out.stdout.lines().next().unwrap();
    assert!(
        first.ends_with("tests/x_spec.lua:2: adds: expected 3, got 2"),
        "{first}"
    );

    let out = env
        .rb(&["plugin", "test", &dir.to_string_lossy(), "--json"])
        .await;
    let test = &out.json()["files"][0]["tests"][0];
    assert_eq!(test["line"], 2, "{test}");
    assert_eq!(test["message"], "expected 3, got 2");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filter_does_not_match_the_plugin_directory() {
    let env = Env::new(Script::new()).await;
    let dir = write_plugin(
        env.root(),
        "planner-plugin",
        Some("it('first', function() end)\nit('plans', function() end)\n"),
    );
    let run = |filter: &'static str| {
        let args = [
            "plugin",
            "test",
            &*dir.to_string_lossy(),
            "--filter",
            filter,
        ]
        .map(str::to_string);
        let env = &env;
        async move {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            env.rb(&args).await.stdout.trim().to_string()
        }
    };
    // `planner` is in the directory name and in no test.
    assert_eq!(run("planner").await, "0 passed, 0 failed, 0 pending");
    assert_eq!(run("plan").await, "1 passed, 0 failed, 0 pending");
    // The spec file's own name still selects all of its tests.
    assert_eq!(run("x_spec").await, "2 passed, 0 failed, 0 pending");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_directory_that_is_no_plugin_or_has_no_specs_exits_2_with_a_reason() {
    let env = Env::new(Script::new()).await;
    let empty = env.root().join("not-a-plugin");
    std::fs::create_dir_all(&empty).unwrap();
    let out = env.rb(&["plugin", "test", &empty.to_string_lossy()]).await;
    assert_eq!(out.code, Some(2));
    assert!(out.stderr.contains("no plugin.json"), "{}", out.stderr);

    let bare = write_plugin(env.root(), "bare", None);
    let out = env.rb(&["plugin", "test", &bare.to_string_lossy()]).await;
    assert_eq!(out.code, Some(2));
    assert!(out.stderr.contains("has no tests/"), "{}", out.stderr);
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// The vim plugin's motion time budget, kept out of the default run because a
/// wall-clock bound flakes under load. Run it on an idle machine with
/// `just test -p rustbucket --test e2e -- --ignored a_motion_stays_under`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a wall-clock budget; run on an idle machine"]
async fn a_motion_stays_under_a_millisecond_on_a_long_input() {
    let scratch = rb_testing::TestDir::new();
    let dir = scratch.join("vim");
    copy_tree(&repo_dir("plugins").join("vim"), &dir);
    std::fs::remove_dir_all(dir.join("tests")).unwrap();
    std::fs::create_dir_all(dir.join("tests")).unwrap();
    std::fs::copy(
        dir.join("perf/motion_perf_ui_spec.lua"),
        dir.join("tests/motion_perf_ui_spec.lua"),
    )
    .unwrap();
    let report = rustbucket::run_specs(&dir, None)
        .await
        .unwrap_or_else(|e| panic!("{e:#}"));
    assert!(
        report.ok(),
        "{}\n{}",
        report.summary(),
        report.failure_lines().join("\n")
    );
    assert!(report.passed() > 0, "the perf spec ran");
}
