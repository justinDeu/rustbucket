//! Fixtures `rustbucket plugin test`'s spec runner needs in every build: a test
//! config on a directory of its own. `testing` re-exports it for the tests.

use crate::config::{AppConfig, Paths, Settings};
use std::path::Path;

/// The `init.lua` lines a test config carries: sessions open in `regular`,
/// and `auto`'s reviewer is named (the model the runtime once shipped as its
/// default), so a test may switch to `auto`. A test of what happens without
/// a reviewer writes an `init.lua` of its own.
pub const REGULAR_WITH_REVIEWER: &str = "rb.opt.permissions = { default_mode = \"regular\", \
     modes = { auto = { reviewer = { provider = \"openai-chatgpt\", model = \"gpt-5.6-sol\" } } } }\n";

/// [`fake_config_registering`] with its data and config in `dir`, so a test
/// that holds `dir` as a `TestDir` leaves nothing behind.
pub fn fake_config_in(dir: &Path, providers: &[&str]) -> AppConfig {
    let tmp = dir.to_path_buf();
    std::fs::create_dir_all(&tmp).expect("temp dir");
    if !providers.is_empty() {
        let mut init = String::new();
        for p in providers {
            init.push_str(&format!("rb.providers.register({p:?})\n"));
        }
        // A test session opens in `regular`, as one did before `auto` became
        // the default, and `auto` has a reviewer named, so a test may switch
        // to it.
        init.push_str(REGULAR_WITH_REVIEWER);
        std::fs::write(tmp.join("init.lua"), init).expect("write init.lua");
    }
    let paths = Paths::new(tmp.clone(), tmp.clone());
    // A key for the Anthropic entries, so a test provider counts as signed in.
    store_env_key(&paths, "ANTHROPIC_API_KEY", "test-key");
    AppConfig {
        paths,
        settings: Settings {
            // Provider/model defaults — pick something cheap that won't try
            // to connect during the test (we never call send_message, only
            // insert sessions and lock them).
            provider: crate::config::providers::ProviderId::Anthropic,
            model: "claude-sonnet-4-5".to_string(),
            max_retries: 0,
            max_retry_delay_secs: None,
            stream_idle_timeout_secs: 300,
            max_output_tokens: None,
            reasoning_effort: rb_providers::ReasoningEffort::default(),
            max_concurrent_spawns: 5,
            max_spawn_depth: 3,
            max_tool_result_chars: 100_000,
            compaction: Default::default(),
            // Snapshots off in the harness: a real `git` per turn is load
            // every other test pays for nothing. The tests of the feature
            // itself turn it on with `rb.opt.snapshots`, and the e2e suite
            // runs the binary with the production default.
            snapshots: rb_schema::config::SnapshotsOptions {
                enabled: false,
                ..Default::default()
            },
            add_dirs: Vec::new(),
            models_path_override: None,
            models_url: None,
            models_fetch_enabled: true,
        },
        socket_path: tmp.join("daemon.sock"),
        pid_path: tmp.join("daemon.pid"),
    }
}

/// Store `key` in `secrets.json` as the value of `var`.
pub fn store_env_key(paths: &Paths, var: &str, key: &str) {
    rb_store::JsonFile::at(&paths.secrets_path, rb_store::layout::SECRETS_FILE)
        .change_at(
            &[rb_store::layout::CRED_ENV, var],
            |slot: &mut Option<String>| *slot = Some(key.to_string()),
        )
        .expect("write secrets.json");
}
