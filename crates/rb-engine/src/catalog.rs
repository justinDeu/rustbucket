//! Listings of the agents, pipelines and runs a session knows.

use crate::*;

impl Engine {
    pub async fn list_agents(&self, session_id: &str) -> Result<Vec<AgentInfo>> {
        let runtime = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        let registry = runtime.host.agents_registry();
        let agents = registry
            .lock()
            .map_err(|e| anyhow!("agents registry mutex poisoned: {e}"))?
            .list_agents()
            .into_iter()
            .map(|agent| AgentInfo {
                name: agent.name,
                label: agent.label,
                description: agent.description,
                enabled: true,
                context: match agent.context {
                    rb_agent::agents::AgentContext::Task => "task".to_string(),
                    rb_agent::agents::AgentContext::Fork => "fork".to_string(),
                },
            })
            .collect();
        Ok(agents)
    }

    pub async fn list_pipelines(&self, session_id: &str) -> Result<Vec<PipelineInfo>> {
        let runtime = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        let registry = runtime.host.agents_registry();
        let pipelines = registry
            .lock()
            .map_err(|e| anyhow!("agents registry mutex poisoned: {e}"))?
            .list_pipelines()
            .into_iter()
            .map(|pipeline| {
                let nodes = pipeline
                    .nodes
                    .into_iter()
                    .map(|(name, node)| PipelineNodeInfo {
                        name,
                        agent: node.agent,
                        waits_for: node.waits_for,
                    })
                    .collect();
                PipelineInfo {
                    name: pipeline.name,
                    label: pipeline.label,
                    description: None,
                    nodes,
                }
            })
            .collect();
        Ok(pipelines)
    }

    pub async fn cancel_agent(&self, session_id: &str, child_id: &str) -> Result<()> {
        let _operation = self.admit_operation()?;
        self.spawns
            .runs_of(session_id)
            .into_iter()
            .find(|run| run.id == child_id && run.outcome.is_none())
            .ok_or_else(|| anyhow!("no running child {child_id} of session {session_id}"))?;
        // Saved before the stop reaches the run, so a close or a crash while
        // it winds down cannot lose that the owner asked for it.
        self.record_owner_stop(child_id).await;
        self.spawns.cancel(session_id, child_id);
        Ok(())
    }

    /// The child agents `session_id` started that are running, and the
    /// background ones that ended, oldest first.
    pub async fn list_runs(&self, session_id: &str) -> Vec<RunInfo> {
        self.spawns.roster_of(session_id)
    }
}
