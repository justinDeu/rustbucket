//! The tools every session gets: the built-in ones, and the ones the engine
//! serves itself.

use crate::modes::exit_plan::ExitPlanTool;
use crate::*;
use rb_schema::registry::{Grant, Layer, Origin, Replace};

/// The tools as the snapshot every session runs with.
pub(crate) fn build_tool_registry(skill_roots: rb_tools::skills::SkillRoots) -> ToolSet {
    let mut registry = ToolRegistry::new();
    rb_tools::builtin::register(&mut registry, skill_roots)
        .expect("the built-in tools have distinct names");
    // The engine's own tools, one line each, sorted by name.
    let host_tools: Vec<Arc<dyn Tool>> = vec![Arc::new(ExitPlanTool::new())];
    for tool in host_tools {
        let name = tool.descriptor().name.clone();
        registry
            .register(
                &name,
                tool,
                Origin::new(Layer::Builtin),
                Replace::No,
                Grant::Owner,
            )
            .expect("the engine's tools have distinct names");
    }
    ToolSet::snapshot(&registry)
}

/// The tools the engine serves itself on top of the built-in ones, which
/// `Engine::session_tools` adds to a session. A script's tool may not take
/// their names without replacing them.
pub(crate) const ENGINE_TOOL_NAMES: &[&str] = &[
    "agent_message_status",
    "agent_send",
    "agent_sessions",
    "agent_transcript",
    "ask",
    "development_cancel",
    "development_status",
    "development_submit",
    "job_kill",
    "job_output",
    "list_models",
    "loop_cancel",
    "monitor_cancel",
    "monitor_list",
    "monitor_register",
    "selfdev_reload",
    "spawn",
    "spawn_apply",
    "spawn_cancel",
    "wait",
    "web_search",
];

pub(crate) use rb_script::script::api::tools::Reserved;

/// Tell the scripting layer the tools the engine serves itself, so a script
/// cannot take their names without replacing them. Once per process, from
/// `EngineBuilder::build`.
pub(crate) fn declare_host_tools() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let fixed = build_tool_registry(rb_tools::skills::SkillRoots::default());
        let mut tools: Vec<Reserved> = fixed
            .iter()
            .map(|(name, tool)| Reserved {
                name: name.to_string(),
                descriptor: Some(tool.descriptor().clone()),
            })
            .collect();
        tools.extend(
            ENGINE_TOOL_NAMES
                .iter()
                .filter(|name| fixed.get(name).is_none())
                .map(|name| Reserved {
                    name: name.to_string(),
                    descriptor: None,
                }),
        );
        rb_script::script::api::tools::declare_host_tools(tools);
    });
}

/// The built-in tools and the engine's own, by name.
#[cfg(test)]
pub(crate) fn reserved() -> Vec<&'static Reserved> {
    declare_host_tools();
    rb_script::script::api::tools::reserved()
}

/// `base` with the tools a script or a data file defined for the session:
/// each replaces a tool of its name, and the ones the session turned off are
/// gone.
pub(crate) fn with_lua_tools(base: &ToolSet, host: &crate::script::LuaHost) -> ToolSet {
    let overlay = host.tool_overlay();
    if overlay.is_empty() {
        return base.clone();
    }
    let mut tools: std::collections::BTreeMap<String, Arc<dyn Tool>> = base
        .iter()
        .map(|(name, tool)| (name.to_string(), tool.clone()))
        .collect();
    for name in &overlay.remove {
        tools.remove(name);
    }
    // Model discovery is for choosing a child. Disabling spawn also
    // withdraws the engine's lookup, before explicit script replacements.
    if !tools.contains_key(rb_agent::agents::SPAWN_TOOL_NAME) {
        tools.remove("list_models");
    }
    for (name, tool) in overlay.add {
        tools.insert(name, tool);
    }
    tools.into_values().collect()
}
