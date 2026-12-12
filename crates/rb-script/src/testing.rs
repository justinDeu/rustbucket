//! Test helpers for the scripting layer and the crates above it: a scratch
//! directory per test, test configs, and the in-tree plugins as a plugin set.
//! Always compiled and hidden from the docs, as `spec_fixtures` is: a feature
//! that only tests turned on would build this crate twice, once for `cargo
//! build` and once for `cargo test`. The linker drops what nothing calls.

use crate::config::{AppConfig, Paths};
use std::path::{Path, PathBuf};

/// The `HOME` of the process, for a test whose code under test reads it
/// from the environment (the shipped `~/.ssh` deny globs expand against it)
/// and that has no way to be handed another. A missing or empty one fails
/// the test and names what to set: a test never passes by skipping.
pub fn host_home() -> String {
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() => home,
        _ => panic!(
            "this test needs HOME set to a non-empty path: the shipped read deny globs \
             expand `~` against it"
        ),
    }
}

/// Trust `project` as the user would with `rustbucket trust`, so its `.rustbucket/init.lua`,
/// plugins, MCP servers, hooks and prompt files load.
pub fn trust_project(paths: &Paths, project: &std::path::Path) {
    let project = std::fs::canonicalize(project).expect("project directory");
    let store = crate::config::trust::TrustStore::at(&paths.state_path);
    crate::plugins::WorkspaceTrust::assess(&project, &store, false, &[], &[])
        .record(&store, &rb_schema::time::rfc3339_now())
        .expect("record trust");
}

/// The directory this process's tests share for what [`fake_config`] and
/// [`test_session`] make, under `RB_TEST_TMPDIR`, else `TMPDIR`, else `/tmp`:
/// `<base>/rb-t<pid>/rbt-<id>`. The parent is the same per-process parent
/// `rb_testing::TestDir` puts its directories in, made by `rb_sweep` with
/// the owner marker the sweep reads, so a process that dies without cleaning
/// up leaves that one parent behind and the first test directory the next
/// process makes sweeps it (`rb_sweep::sweep_around`, which this crate
/// shares with `rb-testing` and `rustbucket plugin test`). A build recipe
/// (`scripts/cargo`) may point `TMPDIR` at a run parent `rb-r<pid>`, and the
/// base is then that run parent; the sweep also removes the run parents of
/// killed runs beside it. The root is removed when the process exits, and
/// the parent with it when nothing else lives in it, so a run that finishes
/// leaves nothing. `RB_KEEP_TEST_DIRS=1` keeps it and prints its path.
///
/// This module is compiled always (see above), so it cannot use the
/// `rb-testing` crate's `TestDir`, which is a dev-dependency; the sweep it
/// shares is `rb-sweep`'s. A helper that returns a plain `AppConfig` has
/// nowhere to hang a per-test guard either.
fn scratch_root() -> &'static Path {
    ROOT.get_or_init(|| {
        let base = ["RB_TEST_TMPDIR", "TMPDIR"]
            .iter()
            .filter_map(std::env::var_os)
            .find(|v| !v.is_empty())
            .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
        std::fs::create_dir_all(&base).expect("the test base");
        if !rb_sweep::keep_requested() {
            rb_sweep::sweep_around(&base);
        }
        let parent = rb_sweep::make_process_parent(&base)
            .unwrap_or_else(|err| panic!("cannot make the test process directory: {err}"));
        let root = loop {
            let id = uuid::Uuid::new_v4().simple().to_string();
            let root = parent.join(format!("rbt-{}", &id[..6]));
            match std::fs::create_dir(&root) {
                Ok(()) => break root,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                // The last `TestDir` of this process took the parent with it
                // a moment ago (its `remove_dir` saw the parent empty before
                // this root landed in it). Make it again, marker included,
                // and go on.
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    rb_sweep::ensure_parent(&parent).expect("the test process directory");
                }
                Err(err) => panic!("cannot make {}: {err}", root.display()),
            }
        };
        // SAFETY: `atexit` registers a plain function that touches no state
        // of the caller.
        unsafe { libc::atexit(remove_scratch_root) };
        root
    })
}

static ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

extern "C" fn remove_scratch_root() {
    let Some(root) = ROOT.get() else { return };
    if rb_sweep::keep_requested() {
        eprintln!("RB_KEEP_TEST_DIRS: kept {}", root.display());
    } else {
        let _ = std::fs::remove_dir_all(root);
        // The parent goes too when this root was the last directory in it:
        // a `TestDir` that still lives stops the removal
        // (`rb_sweep::remove_parent_if_empty`).
        if let Some(parent) = root.parent() {
            rb_sweep::remove_parent_if_empty(parent);
        }
    }
}

/// A new empty directory under the scratch root.
pub fn scratch_dir() -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = scratch_root().join(
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .to_string(),
    );
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// Default test config: registers the three catalog providers the suite
/// exercises so the engine (which now fails fast on an unregistered default
/// provider, issue #82) boots on `anthropic`.
pub fn fake_config() -> AppConfig {
    fake_config_registering(&["anthropic", "zai", "openai-chatgpt"])
}

/// Test config that writes an `init.lua` registering exactly `providers`
/// (leaving the rest of the built-in catalog unregistered). Lets a test
/// control which providers are the consent-granted, switchable set.
pub fn fake_config_registering(providers: &[&str]) -> AppConfig {
    fake_config_in(&scratch_dir(), providers)
}

pub use crate::spec_fixtures::{REGULAR_WITH_REVIEWER, fake_config_in, store_env_key};

/// The runtime components and the in-tree plugins, read from `runtime/` and
/// `plugins/` of the repository: what a test gives the engine in place of the
/// bundle the binary embeds. `runtime/doc` is documentation.
pub fn bundled_plugins() -> Vec<crate::plugins::Candidate> {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut found: Vec<_> = crate::plugins::scan(
        &rb_schema::plugin::PluginOrigin::Runtime,
        0,
        &repo.join("runtime"),
    )
    .into_iter()
    .filter(|candidate| candidate.dir_name != "doc")
    .collect();
    found.extend(crate::plugins::scan(
        &rb_schema::plugin::PluginOrigin::Bundled,
        0,
        &repo.join("plugins"),
    ));
    found
}

/// The plugin set of [`bundled_plugins`] alone, resolved with no config.
pub fn bundled_set() -> crate::plugins::ResolvedSet {
    crate::plugins::resolve(&crate::plugins::ResolveInputs {
        candidates: bundled_plugins(),
        layers: Vec::new(),
        approvals: Vec::new(),
        api_level: rb_lua::API_LEVEL,
        now: rb_schema::time::rfc3339_now(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_dirs_are_distinct_empty_and_under_one_root() {
        let (a, b) = (scratch_dir(), scratch_dir());
        assert_ne!(a, b);
        for dir in [&a, &b] {
            assert!(dir.is_dir());
            assert_eq!(dir.read_dir().unwrap().count(), 0);
            assert_eq!(dir.parent(), Some(scratch_root()));
        }
    }

    #[test]
    fn the_scratch_root_sits_in_a_per_process_parent() {
        let parent = scratch_root().parent().expect("the process parent");
        assert_eq!(
            parent.file_name().unwrap().to_string_lossy(),
            format!("{}{}", rb_sweep::PARENT_PREFIX, std::process::id()),
            "the parent carries the process id, as rb-testing's does"
        );
        // Asked through `rb_sweep`, which holds the parent lock with every
        // change to the parent: a raw look could land in the short window
        // the take of an empty parent opens, and this test once failed that
        // way under load, raced by another thread's directory drop.
        assert!(
            rb_sweep::owner_marker_present(parent),
            "the parent carries the owner marker the sweep reads"
        );
    }
}
