pub mod definition;
pub mod markdown;
pub mod registry;
pub mod spawn;

pub use definition::{
    AgentContext, AgentDefinition, AgentLimits, AgentModelDefaults, AgentPermissionDefaults,
    AgentPrompt, ApprovalRouting, FailurePolicy, PermissionCombineMode, PipelineDefinition,
    PipelineInput, PipelineInputKind, PipelineNode, PipelinePolicy, PipelineTaskTemplate,
    SpawnAllowList, SpawnCapability, TeamPolicy, TeamTemplateDefinition, TeamTemplateMember,
    ToolCapability,
};
pub use markdown::{LoadedAgent, MarkdownOptions, parse_agent_markdown};
pub use registry::{AgentsRegistry, RegistryKind};
pub use spawn::{
    ChildPlan, ChildWorktree, MAX_OUTPUT_SCHEMA_BYTES, MAX_RESULT_BYTES, ModeLeniency,
    SPAWN_TOOL_NAME, SUBMIT_RESULT_TOOL_NAME, SpawnContext, SpawnLineage, SpawnRefusal,
    SpawnRequest, SpawnResult, SpawnSurface, authorize_spawn, check_output_schema, check_result,
    effective_max_depth, intersect_tool_visibility, resolve_child_provider_model,
};
