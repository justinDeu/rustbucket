//! `rustbucket plugin test <dir>`: run the specs of a plugin.
//!
//! `tests/*_spec.lua` run against an engine session with a scripted provider
//! (`rb.test.session`), `tests/*_ui_spec.lua` against a UI with no terminal
//! (`rb.test.ui`). Nothing here reaches the network, a real provider, the
//! user's config or the daemon: every session has directories of its own
//! under one temp directory that goes with the run.
//!
//! The same code runs the specs of the bundled plugins under cargo
//! (`run_specs`), so a spec that passes there passes here.

use crate::cli::PluginTestArgs;
use anyhow::{Context, Result, bail};
use rb_engine::test_api::Report;
use std::path::Path;

/// Run the specs of the plugin in `dir`. `filter` keeps the tests whose file
/// or name contains it. The plugin may depend on the bundled plugins.
pub async fn run_specs(dir: &Path, filter: Option<&str>) -> Result<Report> {
    if !dir.join("plugin.json").is_file() {
        bail!("{} has no plugin.json: it is not a plugin", dir.display());
    }
    let scratch = make_scratch()?;
    let mut report = rb_engine::test_api::run_plugin_specs(rb_engine::test_api::SpecRun {
        plugin_dir: dir,
        bundled: crate::run::bundled_plugins(),
        scratch: scratch.path(),
        filter,
    })
    .await;
    #[cfg(feature = "tui")]
    {
        let ui = rb_tui::lua::run_ui_specs(rb_tui::lua::UiSpecRun {
            plugin_dir: dir,
            bundle: crate::bundle::FILES,
            scratch: scratch.path(),
            filter,
        })
        .await;
        report.files.extend(ui.files);
    }
    #[cfg(not(feature = "tui"))]
    if !rb_engine::test_api::spec_files(dir, true).is_empty() {
        report.files.push(rb_engine::test_api::FileReport {
            file: dir.join("tests").to_string_lossy().to_string(),
            error: Some(
                "this build has no terminal UI (feature `tui` is off), so it cannot run \
                 the *_ui_spec.lua files"
                    .to_string(),
            ),
            cases: Vec::new(),
        });
    }
    drop(scratch);
    // The parent goes with the scratch when this run was the last thing in
    // it: a run that still goes on stops the removal
    // (`rb_sweep::remove_parent_if_empty`).
    rb_sweep::remove_parent_if_empty(&scratch_parent());
    Ok(report)
}

/// The scratch of one [`run_specs`] run, under the per-process parent the
/// test suites use (`rb-t<pid>`, in the temp dir, made by `rb-sweep` with
/// the owner marker the sweep reads). A run that is killed leaves that one
/// parent behind, and the next test process sweeps it, instead of a fresh
/// `rb-plugin-test-` name in the temp dir each time.
fn make_scratch() -> Result<tempfile::TempDir> {
    let parent = scratch_parent();
    let make = || {
        tempfile::Builder::new()
            .prefix("rb-plugin-test-")
            .tempdir_in(&parent)
    };
    match make() {
        Ok(dir) => Ok(dir),
        // Another run in this process just took the empty parent with it.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            rb_sweep::make_process_parent(&std::env::temp_dir())
                .context("cannot make a temp directory")?;
            make().context("cannot make a temp directory")
        }
        Err(err) => Err(err).context("cannot make a temp directory"),
    }
}

/// `<temp dir>/rb-t<pid>`, the parent shape the test suites sweep.
fn scratch_parent() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("{}{}", rb_sweep::PARENT_PREFIX, std::process::id()))
}

/// `rustbucket plugin test`: print what the specs did, and exit 0 when every one
/// passed. A plugin with no spec file is an error.
pub async fn run(args: &PluginTestArgs) -> i32 {
    let report = match run_specs(&args.dir, args.filter.as_deref()).await {
        Ok(report) => report,
        Err(error) => {
            eprintln!("rustbucket plugin test: {error:#}");
            return 2;
        }
    };
    if args.json {
        println!("{}", report.json());
    } else {
        for line in report.failure_lines() {
            println!("{line}");
        }
        println!("{}", report.summary());
    }
    if report.files.is_empty() {
        eprintln!(
            "rustbucket plugin test: {} has no tests/*_spec.lua or tests/*_ui_spec.lua",
            args.dir.display()
        );
        return 2;
    }
    if report.ok() { 0 } else { 1 }
}
