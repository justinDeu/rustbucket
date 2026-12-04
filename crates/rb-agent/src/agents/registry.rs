use crate::agents::{AgentDefinition, PipelineDefinition, SpawnAllowList, TeamTemplateDefinition};
use anyhow::{Result, anyhow};
use std::collections::{BTreeMap, BTreeSet};

/// A name-keyed collection of registry entries. Centralizes the
/// list/names/clear boilerplate that is otherwise identical across agents,
/// team templates, and pipelines.
#[derive(Clone, Debug)]
struct RegistryMap<V>(BTreeMap<String, V>);

// Manual `Default` so it does not require `V: Default` (the derive would),
// keeping `AgentsRegistry::default()` available for value types that are not
// themselves `Default`.
impl<V> Default for RegistryMap<V> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

impl<V: Clone> RegistryMap<V> {
    fn insert(&mut self, key: String, value: V) {
        self.0.insert(key, value);
    }

    fn get(&self, name: &str) -> Option<&V> {
        self.0.get(name)
    }

    fn contains_key(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    fn values(&self) -> impl Iterator<Item = &V> {
        self.0.values()
    }

    /// All entries, cloned, in key order.
    fn list(&self) -> Vec<V> {
        self.0.values().cloned().collect()
    }

    /// All entry keys, in order.
    fn names(&self) -> Vec<String> {
        self.0.keys().cloned().collect()
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

#[derive(Clone, Debug, Default)]
pub struct AgentsRegistry {
    agents: RegistryMap<AgentDefinition>,
    team_templates: RegistryMap<TeamTemplateDefinition>,
    pipelines: RegistryMap<PipelineDefinition>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegistryKind {
    Agent,
    TeamTemplate,
    Pipeline,
}

impl AgentsRegistry {
    pub fn register_agent(&mut self, agent: AgentDefinition) -> Result<()> {
        if agent.name.is_empty() {
            return Err(anyhow!("agent name cannot be empty"));
        }
        self.agents.insert(agent.name.clone(), agent);
        Ok(())
    }

    pub fn register_team_template(&mut self, template: TeamTemplateDefinition) -> Result<()> {
        if template.name.is_empty() {
            return Err(anyhow!("team template name cannot be empty"));
        }
        self.team_templates.insert(template.name.clone(), template);
        Ok(())
    }

    pub fn register_pipeline(&mut self, pipeline: PipelineDefinition) -> Result<()> {
        if pipeline.name.is_empty() {
            return Err(anyhow!("pipeline name cannot be empty"));
        }
        self.pipelines.insert(pipeline.name.clone(), pipeline);
        Ok(())
    }

    pub fn get_agent(&self, name: &str) -> Option<&AgentDefinition> {
        self.agents.get(name)
    }

    pub fn get_team_template(&self, name: &str) -> Option<&TeamTemplateDefinition> {
        self.team_templates.get(name)
    }

    pub fn get_pipeline(&self, name: &str) -> Option<&PipelineDefinition> {
        self.pipelines.get(name)
    }

    pub fn list_agents(&self) -> Vec<AgentDefinition> {
        self.agents.list()
    }

    pub fn list_team_templates(&self) -> Vec<TeamTemplateDefinition> {
        self.team_templates.list()
    }

    pub fn list_pipelines(&self) -> Vec<PipelineDefinition> {
        self.pipelines.list()
    }

    pub fn agent_names(&self) -> Vec<String> {
        self.agents.names()
    }

    pub fn team_template_names(&self) -> Vec<String> {
        self.team_templates.names()
    }

    pub fn pipeline_names(&self) -> Vec<String> {
        self.pipelines.names()
    }

    pub fn clear_agents(&mut self) {
        self.agents.clear();
    }

    pub fn clear_team_templates(&mut self) {
        self.team_templates.clear();
    }

    pub fn clear_pipelines(&mut self) {
        self.pipelines.clear();
    }

    pub fn clear_all(&mut self) {
        self.clear_agents();
        self.clear_team_templates();
        self.clear_pipelines();
    }

    pub fn validate(&self) -> Result<()> {
        // Agents: spawn allowlist references must exist (when Named).
        for agent in self.agents.values() {
            if let SpawnAllowList::Named { names } = &agent.spawn.allow {
                for spawn_name in names {
                    if !self.agents.contains_key(spawn_name) {
                        return Err(anyhow!(
                            "agent {}: spawn allowlist references unknown agent {}",
                            agent.name,
                            spawn_name
                        ));
                    }
                }
            }
        }

        // Team templates.
        for template in self.team_templates.values() {
            if template.policy.concurrency == 0 {
                return Err(anyhow!(
                    "team template {}: policy.concurrency must be at least 1",
                    template.name
                ));
            }
            if let Some(lead) = &template.lead
                && !self.agents.contains_key(lead)
            {
                return Err(anyhow!(
                    "team template {}: lead references unknown agent {}",
                    template.name,
                    lead
                ));
            }
            for member in &template.members {
                if !self.agents.contains_key(&member.agent) {
                    return Err(anyhow!(
                        "team template {}: member references unknown agent {}",
                        template.name,
                        member.agent
                    ));
                }
                if member.count == 0 {
                    return Err(anyhow!(
                        "team template {}: member {} has count 0",
                        template.name,
                        member.agent
                    ));
                }
            }
            if let Some(pipeline) = &template.pipeline
                && !self.pipelines.contains_key(pipeline)
            {
                return Err(anyhow!(
                    "team template {}: pipeline references unknown pipeline {}",
                    template.name,
                    pipeline
                ));
            }
        }

        // Pipelines.
        for pipeline in self.pipelines.values() {
            if pipeline.policy.concurrency == 0 {
                return Err(anyhow!(
                    "pipeline {}: policy.concurrency must be at least 1",
                    pipeline.name
                ));
            }
            for (node_name, node) in &pipeline.nodes {
                if !self.agents.contains_key(&node.agent) {
                    return Err(anyhow!(
                        "pipeline {}: node {} references unknown agent {}",
                        pipeline.name,
                        node_name,
                        node.agent
                    ));
                }
                for dep in &node.waits_for {
                    if !pipeline.nodes.contains_key(dep) {
                        return Err(anyhow!(
                            "pipeline {}: node {} waits_for unknown node {}",
                            pipeline.name,
                            node_name,
                            dep
                        ));
                    }
                }
            }

            detect_pipeline_cycle(pipeline)?;
        }

        Ok(())
    }
}

fn detect_pipeline_cycle(pipeline: &PipelineDefinition) -> Result<()> {
    // Kahn-style topological sort using BTreeSet for determinism.
    let mut indegree: BTreeMap<&str, usize> = BTreeMap::new();
    for name in pipeline.nodes.keys() {
        indegree.insert(name.as_str(), 0);
    }
    for (name, node) in &pipeline.nodes {
        *indegree.get_mut(name.as_str()).expect("seeded") = node.waits_for.len();
    }

    let mut ready: BTreeSet<&str> = indegree
        .iter()
        .filter_map(|(n, c)| if *c == 0 { Some(*n) } else { None })
        .collect();

    let mut visited: usize = 0;
    while let Some(&name) = ready.iter().next() {
        ready.remove(name);
        visited += 1;

        // Find every node whose waits_for contains `name` and decrement.
        for (other_name, other_node) in &pipeline.nodes {
            if other_node.waits_for.iter().any(|d| d == name) {
                let entry = indegree.get_mut(other_name.as_str()).expect("seeded");
                *entry = entry.saturating_sub(1);
                if *entry == 0 {
                    ready.insert(other_name.as_str());
                }
            }
        }
    }

    if visited != pipeline.nodes.len() {
        return Err(anyhow!(
            "pipeline {}: contains a cycle (visited {} of {} nodes)",
            pipeline.name,
            visited,
            pipeline.nodes.len()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::{
        AgentContext, AgentModelDefaults, AgentPermissionDefaults, AgentPrompt, FailurePolicy,
        PipelineInput, PipelineInputKind, PipelineNode, PipelinePolicy, PipelineTaskTemplate,
        SpawnCapability, TeamPolicy, TeamTemplateMember, ToolCapability,
    };
    use std::collections::BTreeMap;

    fn agent(name: &str) -> AgentDefinition {
        AgentDefinition {
            name: name.to_string(),
            label: name.to_string(),
            description: String::new(),
            prompt: AgentPrompt::Text {
                text: String::new(),
            },
            model: AgentModelDefaults::default(),
            tools: ToolCapability::None,
            permission: AgentPermissionDefaults::default(),
            spawn: SpawnCapability::default(),
            context: AgentContext::default(),
            output_schema: None,
            limits: Default::default(),
            isolation: Default::default(),
        }
    }

    fn template(name: &str, members: Vec<&str>) -> TeamTemplateDefinition {
        TeamTemplateDefinition {
            name: name.to_string(),
            label: name.to_string(),
            description: None,
            lead: None,
            members: members
                .into_iter()
                .map(|a| TeamTemplateMember {
                    name: None,
                    agent: a.to_string(),
                    count: 1,
                })
                .collect(),
            policy: TeamPolicy::default(),
            pipeline: None,
        }
    }

    fn pipeline_with_nodes(name: &str, nodes: Vec<(&str, &str, Vec<&str>)>) -> PipelineDefinition {
        let mut node_map = BTreeMap::new();
        for (node_name, agent_name, waits) in nodes {
            node_map.insert(
                node_name.to_string(),
                PipelineNode {
                    agent: agent_name.to_string(),
                    waits_for: waits.into_iter().map(String::from).collect(),
                    task: PipelineTaskTemplate::Text {
                        text: String::new(),
                    },
                },
            );
        }
        PipelineDefinition {
            name: name.to_string(),
            label: name.to_string(),
            inputs: vec![PipelineInput {
                name: "task".to_string(),
                kind: PipelineInputKind::String,
                required: true,
            }],
            nodes: node_map,
            policy: PipelinePolicy {
                concurrency: 2,
                failure: FailurePolicy::FailFast,
            },
        }
    }

    #[test]
    fn clear_all_removes_agents_templates_and_pipelines() {
        let mut reg = AgentsRegistry::default();
        reg.register_agent(agent("explore")).unwrap();
        reg.register_team_template(template("solo", vec!["explore"]))
            .unwrap();
        reg.register_pipeline(pipeline_with_nodes("p", vec![("a", "explore", vec![])]))
            .unwrap();
        assert_eq!(reg.list_agents().len(), 1);
        assert_eq!(reg.list_team_templates().len(), 1);
        assert_eq!(reg.list_pipelines().len(), 1);

        reg.clear_all();

        assert!(reg.list_agents().is_empty());
        assert!(reg.list_team_templates().is_empty());
        assert!(reg.list_pipelines().is_empty());
    }

    #[test]
    fn validate_rejects_missing_team_template_agent() {
        let mut reg = AgentsRegistry::default();
        reg.register_team_template(template("bad", vec!["nonexistent"]))
            .unwrap();
        let err = reg.validate().expect_err("expected validation error");
        assert!(
            err.to_string().contains("unknown agent nonexistent"),
            "got: {err}"
        );
    }

    #[test]
    fn validate_rejects_missing_pipeline_node_agent() {
        let mut reg = AgentsRegistry::default();
        reg.register_pipeline(pipeline_with_nodes("p", vec![("a", "ghost", vec![])]))
            .unwrap();
        let err = reg.validate().expect_err("expected validation error");
        assert!(
            err.to_string().contains("unknown agent ghost"),
            "got: {err}"
        );
    }

    #[test]
    fn validate_rejects_missing_pipeline_waits_for_node() {
        let mut reg = AgentsRegistry::default();
        reg.register_agent(agent("explore")).unwrap();
        reg.register_pipeline(pipeline_with_nodes(
            "p",
            vec![("a", "explore", vec!["does_not_exist"])],
        ))
        .unwrap();
        let err = reg.validate().expect_err("expected validation error");
        assert!(
            err.to_string().contains("waits_for unknown node"),
            "got: {err}"
        );
    }

    #[test]
    fn validate_rejects_a_pipeline_cycle() {
        // Each row is the nodes of one pipeline: (node, agent, waits for).
        let cycles = [
            (
                "a waits for b, b waits for a",
                vec![("a", "explore", vec!["b"]), ("b", "explore", vec!["a"])],
            ),
            (
                "a waits for itself, the smallest possible cycle",
                vec![("a", "explore", vec!["a"])],
            ),
            (
                "a -> b -> c -> a forms a cycle; d is a clean tail off c",
                vec![
                    ("a", "explore", vec!["c"]),
                    ("b", "explore", vec!["a"]),
                    ("c", "explore", vec!["b"]),
                    ("d", "explore", vec!["c"]),
                ],
            ),
        ];
        for (what, nodes) in cycles {
            let mut reg = AgentsRegistry::default();
            reg.register_agent(agent("explore")).unwrap();
            reg.register_pipeline(pipeline_with_nodes("p", nodes))
                .unwrap();
            let err = reg.validate().expect_err("expected cycle error");
            assert!(err.to_string().contains("cycle"), "{what}: got {err}");
        }
    }

    #[test]
    fn validate_rejects_zero_concurrency() {
        let mut reg = AgentsRegistry::default();
        reg.register_agent(agent("explore")).unwrap();
        let mut tmpl = template("t", vec!["explore"]);
        tmpl.policy.concurrency = 0;
        reg.register_team_template(tmpl).unwrap();
        let err = reg.validate().expect_err("expected concurrency error");
        assert!(err.to_string().contains("concurrency"), "got: {err}");
    }

    #[test]
    fn validate_rejects_unknown_spawn_allow_target() {
        let mut reg = AgentsRegistry::default();
        let mut a = agent("planner");
        a.spawn.allow = SpawnAllowList::Named {
            names: vec!["ghost".to_string()],
        };
        reg.register_agent(a).unwrap();
        let err = reg.validate().expect_err("expected spawn error");
        assert!(
            err.to_string()
                .contains("spawn allowlist references unknown agent ghost"),
            "got: {err}"
        );
    }

    #[test]
    fn validate_accepts_default_implementation_graph() {
        let mut reg = AgentsRegistry::default();
        for name in ["explore", "executor", "reviewer", "verifier"] {
            reg.register_agent(agent(name)).unwrap();
        }
        reg.register_pipeline(pipeline_with_nodes(
            "implementation-review",
            vec![
                ("explore", "explore", vec![]),
                ("implement", "executor", vec!["explore"]),
                ("review", "reviewer", vec!["implement"]),
                ("verify", "verifier", vec!["implement", "review"]),
            ],
        ))
        .unwrap();
        reg.validate().expect("graph should validate");
    }

    #[test]
    fn re_register_agent_replaces_existing() {
        let mut reg = AgentsRegistry::default();
        reg.register_agent(agent("explore")).unwrap();
        let mut updated = agent("explore");
        updated.label = "Replaced".to_string();
        reg.register_agent(updated).unwrap();
        assert_eq!(reg.get_agent("explore").unwrap().label, "Replaced");
        assert_eq!(reg.list_agents().len(), 1);
    }
}
