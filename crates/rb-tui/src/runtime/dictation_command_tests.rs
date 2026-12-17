//! `/dictation` is a command of the dictation plugin, over `rb.dictation.*`.

use super::tests::{make_runtime, msg_texts, simulate_turn_in_progress};
use super::*;
use crate::dictation::DictationPhase;

/// Replace the runtime's UI with the bundled plugins (less `without`), the
/// way a start does. dictation is a plugin: the config's spec names it.
fn load_plugins(runtime: &mut TuiRuntime, config: &std::path::Path, without: &[&str]) {
    let init = config.join("init.lua");
    if !init.exists() {
        std::fs::write(&init, r#"rb.plugins.setup({ spec = { "dictation" } })"#).unwrap();
    }
    let sources = crate::lua::test_support::sources(config);
    let plugins: Vec<_> = sources
        .bundled()
        .into_iter()
        .filter(|plugin| !without.contains(&plugin.name()))
        .collect();
    let loaded = build_lua_host(config, &plugins).unwrap();
    runtime.lua = loaded.host;
    runtime.ui_plugins = loaded.plugins;
    runtime.plugin_sources = sources;
    runtime.config_dir = config.to_path_buf();
}

fn last_text(runtime: &TuiRuntime) -> String {
    runtime
        .snapshot
        .transcript
        .messages
        .last()
        .map(|m| {
            m.content
                .iter()
                .filter_map(|block| match block {
                    rb_schema::transcript::ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>()
        })
        .unwrap_or_default()
}

async fn run(runtime: &mut TuiRuntime, line: &str) -> String {
    runtime
        .execute_command(line, "s-1".to_string())
        .await
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
    last_text(runtime)
}

fn enabled(runtime: &TuiRuntime) -> bool {
    runtime
        .lua
        .registries
        .dictation
        .lock()
        .unwrap()
        .is_enabled()
}

#[tokio::test]
async fn the_dictation_plugin_registers_the_command_and_its_aliases() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let config = tempfile::tempdir().unwrap();
    load_plugins(&mut runtime, config.path(), &[]);
    let cmds = runtime.lua.registries.commands.lock().unwrap();
    let spec = cmds.get("dictation").expect("registered by the plugin");
    assert_ne!(spec.source, "dictation", "no Rust intercept names it");
    assert_eq!(spec.aliases, ["dict", "dictate"]);
    assert!(spec.palette);
    assert!(matches!(spec.during_turn, crate::commands::DuringTurn::Run));
    assert_eq!(spec.args.len(), 2);
}

#[tokio::test]
async fn the_subcommands_run_over_the_host_api() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let config = tempfile::tempdir().unwrap();
    load_plugins(&mut runtime, config.path(), &[]);

    for (line, confirmation) in [
        ("/dictation on", "dictation enabled"),
        ("/dict off", "dictation disabled"),
        (
            "/dictation model base.en",
            "dictation STT model set to base.en",
        ),
        (
            "/dictation model",
            "dictation STT model override cleared (using config/env)",
        ),
        ("/dictation refine on", "dictation refine enabled"),
        ("/dictate refine off", "dictation refine disabled"),
    ] {
        run(&mut runtime, line).await;
        assert_eq!(msg_texts(&runtime)[0], confirmation, "{line}");
        assert!(runtime.snapshot.transcript.messages.is_empty(), "{line}");
        assert_eq!(enabled(&runtime), line == "/dictation on", "{line}");
    }
    assert_eq!(
        run(&mut runtime, "/dictation refine maybe").await,
        "usage: /dictation refine on|off"
    );
    assert!(
        run(&mut runtime, "/dictation setup")
            .await
            .contains(&crate::dictation::setup::render_install())
    );
    let unknown = run(&mut runtime, "/dictation bogus").await;
    assert!(
        unknown.starts_with("unknown /dictation subcommand: \"bogus\""),
        "{unknown}"
    );
}

#[tokio::test]
async fn toggle_reaches_the_native_toggle_and_says_when_dictation_is_off() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let config = tempfile::tempdir().unwrap();
    load_plugins(&mut runtime, config.path(), &[]);
    runtime
        .lua
        .registries
        .dictation
        .lock()
        .unwrap()
        .set_enabled(false);
    let text = run(&mut runtime, "/dictation").await;
    assert!(text.starts_with("dictation is disabled"), "{text}");
    let text = run(&mut runtime, "/dictation toggle").await;
    assert!(text.starts_with("dictation is disabled"), "{text}");
}

#[tokio::test]
async fn off_returns_a_recording_pipeline_to_idle() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let config = tempfile::tempdir().unwrap();
    load_plugins(&mut runtime, config.path(), &[]);
    runtime
        .lua
        .registries
        .dictation
        .lock()
        .unwrap()
        .set_phase(DictationPhase::Recording);
    run(&mut runtime, "/dictation off").await;
    let phase = runtime.lua.registries.dictation.lock().unwrap().phase();
    assert_eq!(phase, DictationPhase::Idle);
}

#[tokio::test]
async fn an_isolated_ui_runs_no_dictation_command() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let config = tempfile::tempdir().unwrap();
    load_plugins(&mut runtime, config.path(), &[]);
    runtime
        .lua
        .registries
        .dictation
        .lock()
        .unwrap()
        .set_isolated(true);
    runtime
        .lua
        .registries
        .dictation
        .lock()
        .unwrap()
        .set_enabled(false);
    assert_eq!(
        run(&mut runtime, "/dictation on").await,
        "dictation commands are unavailable in an isolated UI"
    );
    assert!(!enabled(&runtime));
}

#[tokio::test]
async fn the_command_runs_during_a_turn() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let config = tempfile::tempdir().unwrap();
    load_plugins(&mut runtime, config.path(), &[]);
    simulate_turn_in_progress(&mut runtime);
    runtime.run_or_defer("/dictation on".into()).await.unwrap();
    assert!(
        runtime.surface.deferred_commands.is_empty(),
        "not held back"
    );
    assert!(enabled(&runtime));
}

#[tokio::test]
async fn without_the_plugin_there_is_no_dictation_command() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let config = tempfile::tempdir().unwrap();
    load_plugins(&mut runtime, config.path(), &["dictation"]);
    assert!(
        runtime
            .lua
            .registries
            .commands
            .lock()
            .unwrap()
            .get("dictation")
            .is_none()
    );
    let text = run(&mut runtime, "/dictation on").await;
    assert!(text.contains("unknown command: /dictation"), "{text}");
}

#[tokio::test]
async fn a_user_can_replace_the_command() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let config = tempfile::tempdir().unwrap();
    std::fs::write(
        config.path().join("init.lua"),
        "rb.ui.command.replace('dictation', { description = 'mine', \
         run = function() return { kind = 'notice', text = 'mine' } end })",
    )
    .unwrap();
    load_plugins(&mut runtime, config.path(), &[]);
    assert_eq!(run(&mut runtime, "/dictation").await, "mine");
}
