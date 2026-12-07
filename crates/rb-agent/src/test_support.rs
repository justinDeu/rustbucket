//! Test helpers for the loop. This module links no Lua, so its tests build
//! the permission policy in Rust.

use crate::context::CompactingPolicy;
use crate::context::compact::CompactionSettings;
use crate::hooks::NoHooks;
use crate::turn::{AskPolicy, ModelParams, TurnLimits, TurnSetup};
use rb_providers::Provider;
use rb_tools::permissions::{
    PermissionEffect, PermissionEngine, PermissionMode, PermissionRegistry,
};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// An engine with one mode, `regular`, that asks about every tool. The loop
/// tests run under that mode name and register no tools, so no stdlib rule
/// would match anyway.
pub(crate) fn regular_engine() -> PermissionEngine {
    let mut registry = PermissionRegistry::default();
    registry.register_mode(PermissionMode {
        name: "regular".to_string(),
        label: "Regular".to_string(),
        description: None,
        default_effect: PermissionEffect::Ask,
        rule_ids: Vec::new(),
        standing_allows: true,
        repo_programs: true,
        auto_review: None,
        honor_tool_defaults: true,
        launch_only: false,
        inherit_env: false,
    });
    PermissionEngine::new(Arc::new(Mutex::new(registry)))
}

/// A turn over `provider` with no tools, `engine` in mode `regular`, no
/// hooks, and compaction off. Tests change the fields they care about.
pub(crate) fn turn_setup(
    provider: Arc<dyn Provider>,
    engine: Arc<PermissionEngine>,
    cwd: PathBuf,
    model: &str,
) -> TurnSetup {
    TurnSetup {
        provider,
        tools: Default::default(),
        state: rb_tools::ToolState::for_session(),
        gate: engine,
        ask: AskPolicy::Pause,
        hooks: Arc::new(NoHooks),
        prompt: Default::default(),
        model: ModelParams {
            model: model.to_string(),
            ..ModelParams::default()
        },
        mode: "regular".to_string(),
        live_mode: None,
        live_policy_key: None,
        live_auth_revision: None,
        cwd,
        session_id: String::new(),
        limits: TurnLimits::default(),
        context: Arc::new(CompactingPolicy {
            settings: CompactionSettings::default(),
        }),
        active_agent: None,
        cancel: CancellationToken::new(),
    }
}
