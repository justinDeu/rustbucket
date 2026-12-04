//! Pure session option schemas shared by daemon, session and UI collectors.
use crate::config::ConfigCollector;
use rb_schema::config::{
    CompactionOptions, ConfigAuthority, DirectoryOptions, InjectOptions, ShellOptions,
    SnapshotsOptions, SpawnOptions, SwapOptions, UpdateInterval, UpdateOptions,
};

pub fn register_session_options(collector: &mut ConfigCollector) -> Result<(), String> {
    collector.register(
        "spawn",
        SpawnOptions {
            max_concurrent: 5,
            max_depth: 3,
            max_requests: 100,
            max_live: 8,
            max_worktrees: 4,
            fork_max_context: 0.6,
            isolation: Default::default(),
        },
        |v| {
            if v.max_concurrent == 0
                || v.max_concurrent > 65535
                || v.max_depth > 255
                || v.max_requests == 0
                || v.max_live == 0
                || v.max_live > 65535
                || v.max_worktrees == 0
                || v.max_worktrees > 65535
                || !v.fork_max_context.is_finite()
                || v.fork_max_context <= 0.0
                || v.fork_max_context > 1.0
            {
                return Err("spawn requires max_concurrent in 1..65535, max_depth in 0..255, max_requests >= 1, max_live in 1..65535, max_worktrees in 1..65535, and fork_max_context in (0, 1]".into());
            }
            check_isolation_copy(&v.isolation.copy)
        },
    )?;
    collector.register("compaction", CompactionOptions::default(), |v| {
        if !v.threshold.is_finite() || v.threshold <= 0.0 || v.threshold > 100.0 {
            return Err("compaction.threshold must be in (0, 100]".into());
        }
        if v.model.as_ref().is_some_and(|m| m.trim().is_empty()) {
            return Err("compaction.model must be nonempty or null".into());
        }
        v.check_tuning()
    })?;
    collector.register(
        "shell",
        ShellOptions {
            env_passthrough: vec![],
        },
        |v| {
            strings(&v.env_passthrough, "shell.env_passthrough")?;
            if v.env_passthrough.iter().any(|name| name.contains('=')) {
                return Err("shell.env_passthrough entries are variable names, without `=`".into());
            }
            Ok(())
        },
    )?;
    collector.register("dirs", DirectoryOptions { add: vec![] }, |v| {
        strings(&v.add, "dirs.add")
    })?;
    collector.register("snapshots", SnapshotsOptions::default(), |v| {
        strings(&v.exclude, "snapshots.exclude")?;
        if v.max_files == 0 || v.max_files > 1_000_000 || v.max_bytes < 1024 {
            return Err("snapshots requires max_files in 1..1000000 and max_bytes >= 1024".into());
        }
        Ok(())
    })?;
    // The update policy is the machine's, not a project's: a config shared
    // in a repository must not change where this machine's binary comes
    // from or when its daemon is replaced.
    collector.register_with_origin("update", UpdateOptions::default(), |v, origin| {
        user_only("update", origin)?;
        if matches!(
            v.interval,
            UpdateInterval::Enabled(true) | UpdateInterval::Seconds(0)
        ) {
            return Err(
                "update.interval is a number of seconds, or false to turn checks off".into(),
            );
        }
        if !matches!(v.apply.as_str(), "notify" | "stage" | "auto") {
            return Err("update.apply is \"notify\", \"stage\" or \"auto\"".into());
        }
        if v.idle == 0 {
            return Err("update.idle is a number of seconds, at least 1".into());
        }
        Ok(())
    })?;
    collector.register_with_origin("swap", SwapOptions::default(), |v, origin| {
        user_only("swap", origin)?;
        if v.tick == 0 {
            return Err("swap.tick is a number of seconds, at least 1".into());
        }
        Ok(())
    })?;
    collector.register("inject", InjectOptions { max_note_chars: 4000, max_call_chars: 16000, max_wakes_per_hour: 60, wake_clients: vec![] }, |v| {
        if !(2000..=10000).contains(&v.max_note_chars) || v.max_wakes_per_hour > u32::MAX as usize {
            return Err("inject requires max_note_chars in 2000..10000 and max_wakes_per_hour <= 4294967295".into());
        }
        strings(&v.wake_clients, "inject.wake_clients")
    })
}

fn user_only(path: &str, origin: &rb_schema::config::ConfigOrigin) -> Result<(), String> {
    match origin.authority {
        ConfigAuthority::Host | ConfigAuthority::User => Ok(()),
        _ => Err(format!(
            "rb.opt.{path} is read from your own init.lua only, never from a project's or a plugin's"
        )),
    }
}

fn strings(values: &[String], path: &str) -> Result<(), String> {
    if values
        .iter()
        .any(|v| v.trim().is_empty() || v.contains('\0'))
    {
        return Err(format!(
            "{path} entries must be nonempty strings without NUL"
        ));
    }
    Ok(())
}

/// The directory names `spawn.isolation.copy` may list: one directory name
/// with an optional trailing slash, relative to the workspace root, never
/// `..` or an absolute path.
fn check_isolation_copy(values: &[String]) -> Result<(), String> {
    if values.len() > 64 {
        return Err("spawn.isolation.copy lists at most 64 directories".into());
    }
    for value in values {
        let name = value.trim_end_matches('/');
        let bad = name.trim().is_empty()
            || name.contains('\0')
            || name.contains('/')
            || name == "."
            || name == "..";
        if bad {
            return Err(format!(
                "spawn.isolation.copy entries are directory names of the workspace root, \
                 such as \"target/\", not {value:?}"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::config::{ConfigAuthority, ConfigOrigin};
    fn collect(body: &str) -> mlua::Result<crate::config::CollectedConfig> {
        let mut collector = ConfigCollector::default();
        register_session_options(&mut collector).unwrap();
        collector.collect(
            &mlua::Lua::new(),
            body,
            ConfigOrigin {
                authority: ConfigAuthority::User,
                layer: "user".into(),
                source: "test".into(),
            },
        )
    }
    #[test]
    fn session_schemas_reject_unknown_bounds_and_wrong_array_elements() {
        for body in [
            "rb.opt.spawn = { max_concurrent = 0 }",
            "rb.opt.spawn = { max_depth = 256 }",
            "rb.opt.spawn = { max_depth = 1.5 }",
            "rb.opt.spawn = { max_live = 0 }",
            "rb.opt.spawn = { max_live = 65536 }",
            "rb.opt.spawn = { max_worktrees = 0 }",
            "rb.opt.spawn = { max_worktrees = 65536 }",
            "rb.opt.spawn = { isolation = { copy = { 'a/b' } } }",
            "rb.opt.spawn = { isolation = { copy = { '..' } } }",
            "rb.opt.spawn = { isolation = { copy = { '/abs' } } }",
            "rb.opt.spawn = { isolation = { copy = { ' ' } } }",
            "rb.opt.spawn = { isolation = { typo = 1 } }",
            "rb.opt.compaction = { threshold = 0 }",
            "rb.opt.compaction = { threshold = 101 }",
            "rb.opt.compaction = { keep_recent_tokens = -1 }",
            "rb.opt.compaction = { model = '' }",
            "rb.opt.compaction = { prune_output_chars = 199 }",
            "rb.opt.compaction = { prune_output_chars = 200001 }",
            "rb.opt.compaction = { tool_input_chars = 0 }",
            "rb.opt.compaction = { latest_request_chars = 499 }",
            "rb.opt.compaction = { summary_max_tokens = 999 }",
            "rb.opt.compaction = { summary_max_tokens = 128001 }",
            "rb.opt.compaction = { output_reserve_tokens = 0 }",
            "rb.opt.compaction = { prune_output_chars = '4000' }",
            "rb.opt.compaction = { prune_output_chars = 4000.5 }",
            "rb.opt.compaction = { clear = { protect_tokens = 999 } }",
            "rb.opt.compaction = { clear = { min_saved_tokens = 1000001 } }",
            "rb.opt.compaction = { clear = { min_result_tokens = 0 } }",
            "rb.opt.compaction = { clear = { enabled = 1 } }",
            "rb.opt.compaction = { clear = { typo = 1 } }",
            "rb.opt.compaction = { clear = false }",
            "rb.opt.dirs = { add = { 1 } }",
            "rb.opt.snapshots = { enabled = 'no' }",
            "rb.opt.snapshots = { max_files = 0 }",
            "rb.opt.snapshots = { max_files = 1000001 }",
            "rb.opt.snapshots = { max_bytes = 1023 }",
            "rb.opt.snapshots = { exclude = { ' ' } }",
            "rb.opt.snapshots = { typo = 1 }",
            "rb.opt.dirs = { add = { x = 'path' } }",
            "rb.opt.inject = { max_note_chars = 10001 }",
            "rb.opt.inject = { max_wakes_per_hour = -1 }",
            "rb.opt.inject = { wake_clients = { true } }",
            "rb.opt.inject = { typo = 1 }",
        ] {
            assert!(collect(body).is_err(), "{body}");
        }
    }
    #[test]
    fn compaction_tuning_accepts_its_range_and_merges_clear() {
        let c = collect("rb.opt.compaction = { prune_output_chars = 200, summary_max_tokens = 128000, clear = { protect_tokens = 1000 } }; rb.opt.compaction = { clear = { enabled = false } }").unwrap();
        let compaction = &c.effective["compaction"];
        assert_eq!(compaction["prune_output_chars"], 200);
        assert_eq!(compaction["clear"]["enabled"], false);
        assert_eq!(compaction["clear"]["protect_tokens"], 1000);
        assert_eq!(compaction["clear"]["min_saved_tokens"], 20_000);
        assert_eq!(compaction["tool_input_chars"], 1500);
    }
    #[test]
    fn spawn_options_default_and_patch_their_limits() {
        let defaults = &collect("return").unwrap().effective["spawn"];
        assert_eq!(defaults["max_live"], 8);
        assert_eq!(defaults["max_worktrees"], 4);
        let c = collect("rb.opt.spawn = { max_live = 2, max_worktrees = 9 }").unwrap();
        let spawn = &c.effective["spawn"];
        assert_eq!(spawn["max_live"], 2);
        assert_eq!(spawn["max_worktrees"], 9);
        // The keys no patch names keep their defaults.
        assert_eq!(spawn["max_concurrent"], 5);
        assert_eq!(spawn["max_requests"], 100);
    }
    #[test]
    fn spawn_isolation_copy_defaults_and_patching() {
        let defaults = &collect("return").unwrap().effective["spawn"]["isolation"];
        assert_eq!(
            defaults["copy"],
            serde_json::json!(["target/", "node_modules/"])
        );
        let c = collect(
            "rb.opt.spawn = { isolation = { copy = { 'target/', '.venv/' } } }; \
             rb.opt.spawn = { max_live = 2 }",
        )
        .unwrap();
        assert_eq!(
            c.effective["spawn"]["isolation"]["copy"],
            serde_json::json!(["target/", ".venv/"])
        );
        // A patch that names nothing of it leaves the list whole.
        assert_eq!(c.effective["spawn"]["max_live"], 2);
    }
    #[test]
    fn session_schemas_clear_optional_and_lists_without_callbacks() {
        let c = collect("rb.opt.compaction = { model = 'old' }; rb.opt.compaction = { model = rb.json.null }; rb.opt.dirs = { add = { 'old' } }; rb.opt.dirs = { add = {} }; rb.opt.inject = { wake_clients = {} }").unwrap();
        assert!(c.effective["compaction"]["model"].is_null());
        assert_eq!(c.effective["dirs"]["add"], serde_json::json!([]));
        assert_eq!(c.effective["inject"]["wake_clients"], serde_json::json!([]));
    }
}
