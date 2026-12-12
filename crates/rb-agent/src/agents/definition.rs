use rb_schema::model::ReasoningEffort;
use rb_schema::session::SpawnIsolation;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentDefinition {
    pub name: String,
    pub label: String,
    pub description: String,
    pub prompt: AgentPrompt,
    pub model: AgentModelDefaults,
    pub tools: ToolCapability,
    pub permission: AgentPermissionDefaults,
    pub spawn: SpawnCapability,
    pub context: AgentContext,
    /// The JSON Schema this agent's results follow, as a default: a spawn's
    /// own `output_schema` replaces it wholesale. A child spawned with a
    /// schema answers through `submit_result` instead of prose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<serde_json::Value>,
    /// What one run of this agent may use. No default cap: only the root
    /// tree's `rb.opt.spawn.max_requests` bounds a run whose agent set
    /// none.
    #[serde(default)]
    pub limits: AgentLimits,
    /// The workspace every spawn of this agent runs in, unless the call
    /// names its own. The default, `shared`, is the parent's workspace;
    /// `worktree` gives the child a private copy of the parent's workspace
    /// root and `project_worktree` gives it a new project branch.
    #[serde(default)]
    pub isolation: SpawnIsolation,
}

/// Per-run limits of one agent, beside the limits the whole root tree
/// shares. Checked as the run makes provider requests.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentLimits {
    /// The provider requests one run of this agent may make.
    pub max_requests: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentPrompt {
    Text { text: String },
    LuaFunction { name: String },
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentModelDefaults {
    pub provider: Option<String>,
    pub name: Option<String>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    /// Reasoning effort for this agent's runs. A session's own choice
    /// (`SetReasoningEffort`) wins over it, and it wins over the config.
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolCapability {
    All,
    Named { names: Vec<String> },
    None,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentPermissionDefaults {
    pub mode: Option<String>,
    pub combine_with_parent: PermissionCombineMode,
    pub approvals: ApprovalRouting,
}

impl Default for AgentPermissionDefaults {
    fn default() -> Self {
        Self {
            mode: None,
            combine_with_parent: PermissionCombineMode::Veto,
            approvals: ApprovalRouting::Bubble,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionCombineMode {
    Veto,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalRouting {
    Bubble,
    Local,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpawnCapability {
    pub allow: SpawnAllowList,
    pub max_depth: u8,
}

impl Default for SpawnCapability {
    fn default() -> Self {
        Self {
            allow: SpawnAllowList::None,
            max_depth: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SpawnAllowList {
    All,
    Named { names: Vec<String> },
    None,
}

/// What context a child of this agent starts from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentContext {
    /// The task alone: the child sees the spawn's `task` text and nothing of
    /// the parent's transcript.
    #[default]
    Task,
    /// A fork: the child starts from the parent's messages up to and
    /// including the assistant message that holds the spawn call, then a
    /// directive that names the task. A fork definition may not set
    /// `prompt`, `tools` or `model`: it keeps the parent's.
    Fork,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TeamTemplateDefinition {
    pub name: String,
    pub label: String,
    pub description: Option<String>,
    pub lead: Option<String>,
    pub members: Vec<TeamTemplateMember>,
    pub policy: TeamPolicy,
    pub pipeline: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TeamTemplateMember {
    pub name: Option<String>,
    pub agent: String,
    pub count: u16,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TeamPolicy {
    pub concurrency: usize,
    pub failure: FailurePolicy,
    pub shared_context: bool,
}

impl Default for TeamPolicy {
    fn default() -> Self {
        Self {
            concurrency: 1,
            failure: FailurePolicy::FailFast,
            shared_context: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailurePolicy {
    FailFast,
    Collect,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PipelineDefinition {
    pub name: String,
    pub label: String,
    pub inputs: Vec<PipelineInput>,
    pub nodes: BTreeMap<String, PipelineNode>,
    pub policy: PipelinePolicy,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PipelineInput {
    pub name: String,
    pub kind: PipelineInputKind,
    pub required: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelineInputKind {
    String,
    Json,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PipelineNode {
    pub agent: String,
    pub waits_for: Vec<String>,
    pub task: PipelineTaskTemplate,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PipelineTaskTemplate {
    Text { text: String },
    LuaFunction { name: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PipelinePolicy {
    pub concurrency: usize,
    pub failure: FailurePolicy,
}

impl Default for PipelinePolicy {
    fn default() -> Self {
        Self {
            concurrency: 1,
            failure: FailurePolicy::FailFast,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn explore_agent() -> AgentDefinition {
        AgentDefinition {
            name: "explore".to_string(),
            label: "Explore".to_string(),
            description: "Read-only codebase exploration.".to_string(),
            prompt: AgentPrompt::Text {
                text: "You map the codebase.".to_string(),
            },
            model: AgentModelDefaults::default(),
            tools: ToolCapability::Named {
                names: vec!["read_file".to_string(), "search".to_string()],
            },
            permission: AgentPermissionDefaults {
                mode: Some("plan".to_string()),
                ..AgentPermissionDefaults::default()
            },
            spawn: SpawnCapability::default(),
            context: AgentContext::default(),
            output_schema: None,
            limits: Default::default(),
            isolation: Default::default(),
        }
    }

    fn implementation_template() -> TeamTemplateDefinition {
        TeamTemplateDefinition {
            name: "implementation".to_string(),
            label: "Implementation".to_string(),
            description: None,
            lead: Some("planner".to_string()),
            members: vec![
                TeamTemplateMember {
                    name: None,
                    agent: "planner".to_string(),
                    count: 1,
                },
                TeamTemplateMember {
                    name: None,
                    agent: "executor".to_string(),
                    count: 2,
                },
                TeamTemplateMember {
                    name: None,
                    agent: "reviewer".to_string(),
                    count: 1,
                },
                TeamTemplateMember {
                    name: None,
                    agent: "verifier".to_string(),
                    count: 1,
                },
            ],
            policy: TeamPolicy {
                concurrency: 2,
                failure: FailurePolicy::FailFast,
                shared_context: true,
            },
            pipeline: None,
        }
    }

    fn implementation_review_pipeline() -> PipelineDefinition {
        let mut nodes = BTreeMap::new();
        nodes.insert(
            "explore".to_string(),
            PipelineNode {
                agent: "explore".to_string(),
                waits_for: vec![],
                task: PipelineTaskTemplate::Text {
                    text: "Find files for: {task}".to_string(),
                },
            },
        );
        nodes.insert(
            "implement".to_string(),
            PipelineNode {
                agent: "executor".to_string(),
                waits_for: vec!["explore".to_string()],
                task: PipelineTaskTemplate::Text {
                    text: "Implement: {task}".to_string(),
                },
            },
        );
        nodes.insert(
            "review".to_string(),
            PipelineNode {
                agent: "reviewer".to_string(),
                waits_for: vec!["implement".to_string()],
                task: PipelineTaskTemplate::Text {
                    text: "Review the change".to_string(),
                },
            },
        );
        nodes.insert(
            "verify".to_string(),
            PipelineNode {
                agent: "verifier".to_string(),
                waits_for: vec!["implement".to_string(), "review".to_string()],
                task: PipelineTaskTemplate::Text {
                    text: "Verify the change".to_string(),
                },
            },
        );
        PipelineDefinition {
            name: "implementation-review".to_string(),
            label: "Implementation Review".to_string(),
            inputs: vec![PipelineInput {
                name: "task".to_string(),
                kind: PipelineInputKind::String,
                required: true,
            }],
            nodes,
            policy: PipelinePolicy {
                concurrency: 2,
                failure: FailurePolicy::FailFast,
            },
        }
    }

    #[test]
    fn explore_agent_round_trips_through_serde() {
        let original = explore_agent();
        let json = serde_json::to_string(&original).expect("serialize");
        let parsed: AgentDefinition = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(original, parsed);
    }

    #[test]
    fn implementation_template_round_trips_through_serde() {
        let original = implementation_template();
        let json = serde_json::to_string(&original).expect("serialize");
        let parsed: TeamTemplateDefinition = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(original, parsed);
    }

    #[test]
    fn implementation_review_pipeline_round_trips() {
        let original = implementation_review_pipeline();
        let json = serde_json::to_string(&original).expect("serialize");
        let parsed: PipelineDefinition = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(original, parsed);
    }

    #[test]
    fn tool_capability_all_and_none_serialize_explicitly() {
        for (capability, tag) in [
            (ToolCapability::All, "\"all\""),
            (ToolCapability::None, "\"none\""),
        ] {
            let json = serde_json::to_string(&capability).expect("serialize");
            assert!(
                json.contains(tag),
                "expected explicit {tag} discriminator, got: {json}"
            );
            let parsed: ToolCapability = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(parsed, capability);
        }
    }

    #[test]
    fn agent_permission_defaults_have_veto_and_bubble() {
        let defaults = AgentPermissionDefaults::default();
        assert_eq!(defaults.combine_with_parent, PermissionCombineMode::Veto);
        assert_eq!(defaults.approvals, ApprovalRouting::Bubble);
        assert_eq!(defaults.mode, None);
    }
}
