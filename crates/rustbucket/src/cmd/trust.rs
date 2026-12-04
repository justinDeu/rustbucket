//! `rustbucket trust [DIR]`, `rustbucket trust --list` and `rustbucket trust --revoke [DIR]`.
//!
//! A workspace's project code (its `.rustbucket/init.lua`, plugins, MCP servers,
//! command hooks and prompt files) loads only after the user trusts it. The
//! record is in `state.json` in the data dir, so these work with no daemon. A running
//! daemon reads the file again at the next session open or `/reload`.

use crate::cli::TrustArgs;
use anyhow::{Context, Result, bail};
use rb_engine::assess_workspace;
use rb_engine::config::AppConfig;
use rb_engine::config::trust::TrustStore;
use rb_engine::plugins::{TrustState, WorkspaceTrust};
use std::path::{Path, PathBuf};

pub fn run(config: &AppConfig, args: &TrustArgs, plugin_dirs: &[PathBuf]) -> Result<()> {
    // These run with no daemon, possibly before the first start of this build.
    // They copy only the records they show and change.
    rb_engine::config::migrate::move_old_files_in(
        &config.paths,
        rb_engine::config::migrate::Scope::TrustAndGrants,
    );
    let store = TrustStore::at(&config.paths.state_path);
    if args.list {
        print!("{}", list(config, &store, plugin_dirs));
        return Ok(());
    }
    let dir = workspace_dir(args.dir.as_deref())?;
    let trust = assess(config, &dir, plugin_dirs);
    if args.revoke {
        let root = trust.root().to_path_buf();
        // A record is under the directory it was made for, which may sit
        // above the one named.
        let revoked = store
            .revoke(&root)
            .with_context(|| format!("cannot write {}", config.paths.state_path.display()))?;
        if revoked {
            println!("no longer trusting {}", root.display());
        } else {
            println!("{} was not trusted", root.display());
        }
        return Ok(());
    }
    print!("{}", grant(&store, &trust)?);
    Ok(())
}

fn assess(config: &AppConfig, dir: &Path, plugin_dirs: &[PathBuf]) -> WorkspaceTrust {
    assess_workspace(
        &config.paths,
        &crate::run::bundled_plugins(),
        dir,
        plugin_dirs,
    )
}

fn workspace_dir(arg: Option<&Path>) -> Result<PathBuf> {
    let dir = match arg {
        Some(dir) => dir.to_path_buf(),
        None => std::env::current_dir().context("no working directory")?,
    };
    // Sessions name their directory by its canonical path, and so does the
    // record.
    std::fs::canonicalize(&dir).with_context(|| format!("no such directory: {}", dir.display()))
}

/// Record the trust and say what it covers.
fn grant(store: &TrustStore, trust: &WorkspaceTrust) -> Result<String> {
    match trust.state() {
        TrustState::NoProjectCode => Ok(format!(
            "nothing to trust under {}: it holds no project code\n",
            trust.root().display()
        )),
        TrustState::Trusted => {
            // Acknowledges the files for a `rb.trust` line too.
            trust
                .acknowledge(store, &rb_ipc::stream::rfc3339_now())
                .map_err(anyhow::Error::msg)?;
            Ok(format!(
                "{} is trusted already, with these files:\n{}",
                trust.root().display(),
                indented(trust.items())
            ))
        }
        TrustState::Unverifiable => bail!(
            "{}: the project files cannot be checked (too many, too large, or not regular files), so they cannot be trusted",
            trust.root().display()
        ),
        _ => {
            let now = rb_ipc::stream::rfc3339_now();
            trust.record(store, &now).map_err(anyhow::Error::msg)?;
            // A `rb.trust` line's warning ends with it too.
            trust.acknowledge(store, &now).map_err(anyhow::Error::msg)?;
            Ok(format!(
                "trusting {} with these files:\n{}A session picks this up when it opens or reloads.\n",
                trust.root().display(),
                indented(trust.items())
            ))
        }
    }
}

fn indented(items: &[String]) -> String {
    items.iter().map(|item| format!("  {item}\n")).collect()
}

/// The trusted workspaces, and whether each still matches its record.
fn list(config: &AppConfig, store: &TrustStore, plugin_dirs: &[PathBuf]) -> String {
    let records = store.list();
    if records.is_empty() {
        return "no trusted workspaces\n".to_string();
    }
    let mut out = String::new();
    for record in records {
        let status = if record.root.is_dir() {
            match assess(config, &record.root, plugin_dirs).state() {
                TrustState::Trusted => "trusted",
                TrustState::Changed => "changed since you trusted it",
                _ => "does not match the record",
            }
        } else {
            "directory is gone"
        };
        out.push_str(&format!(
            "{}\t{}\t{}\n",
            record.root.display(),
            record.trusted_at,
            status
        ));
        out.push_str(&indented(&record.files));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_engine::config::Paths;

    fn config() -> (tempfile::TempDir, AppConfig) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("data"), tmp.path().join("config"));
        let config = AppConfig {
            socket_path: paths.data_dir.join("daemon.sock"),
            pid_path: paths.data_dir.join("daemon.pid"),
            settings: rb_engine::config::Settings::default(),
            paths,
        };
        (tmp, config)
    }

    fn project(with_code: bool) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        if with_code {
            std::fs::create_dir_all(dir.path().join(".rustbucket")).unwrap();
            std::fs::write(dir.path().join(".rustbucket/init.lua"), "-- x").unwrap();
        }
        dir
    }

    fn args(dir: &Path, list: bool, revoke: bool) -> TrustArgs {
        TrustArgs {
            dir: Some(dir.to_path_buf()),
            list,
            revoke,
        }
    }

    #[test]
    fn trust_records_the_workspace_and_list_shows_it_until_a_file_changes() {
        let (_tmp, config) = config();
        let work = project(true);
        run(&config, &args(work.path(), false, false), &[]).unwrap();
        let store = TrustStore::at(&config.paths.state_path);
        let root = std::fs::canonicalize(work.path()).unwrap();
        let records = store.list();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].root, root);
        assert_eq!(records[0].files, [".rustbucket/init.lua"]);

        let shown = list(&config, &store, &[]);
        assert!(shown.contains(&root.display().to_string()), "{shown}");
        assert!(shown.contains("trusted\n"), "{shown}");
        assert!(shown.contains("  .rustbucket/init.lua"), "{shown}");

        std::fs::write(work.path().join(".rustbucket/init.lua"), "-- changed").unwrap();
        assert!(
            list(&config, &store, &[]).contains("changed since you trusted it"),
            "a changed file shows in the list"
        );
        // Trusting again takes the file as it is.
        run(&config, &args(work.path(), false, false), &[]).unwrap();
        assert!(list(&config, &store, &[]).contains("trusted\n"));
    }

    #[test]
    fn a_workspace_with_no_project_code_is_not_recorded() {
        let (_tmp, config) = config();
        let work = project(false);
        run(&config, &args(work.path(), false, false), &[]).unwrap();
        assert!(TrustStore::at(&config.paths.state_path).list().is_empty());
        assert_eq!(
            list(&config, &TrustStore::at(&config.paths.state_path), &[]),
            "no trusted workspaces\n"
        );
    }

    #[test]
    fn revoke_forgets_the_workspace() {
        let (_tmp, config) = config();
        let work = project(true);
        run(&config, &args(work.path(), false, false), &[]).unwrap();
        run(&config, &args(work.path(), false, true), &[]).unwrap();
        assert!(TrustStore::at(&config.paths.state_path).list().is_empty());
    }

    #[test]
    fn a_missing_directory_is_an_error() {
        let (_tmp, config) = config();
        let gone = config.paths.data_dir.join("nowhere");
        assert!(run(&config, &args(&gone, false, false), &[]).is_err());
    }
}
