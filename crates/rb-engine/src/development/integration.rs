use super::*;
use crate::Engine;
use crate::mcp::host::{ServedCall, ServedEnd};
use rb_tools::{
    Concurrency, Tool, ToolCategory, ToolContext, ToolDescriptor, ToolOutput, ToolPermissionSpec,
};
use serde_json::{Value, json};

pub use rb_script::development::{DevelopmentAction, DevelopmentOp};

/// The served tool's verb, for its description.
fn verb(action: DevelopmentAction) -> &'static str {
    match action {
        DevelopmentAction::Submit => "submit",
        DevelopmentAction::Status => "status",
        DevelopmentAction::Cancel => "cancel",
    }
}

/// The served tool's arguments for an operation: what the permission gate and
/// the `tool.call` hooks see.
pub(super) fn arguments(op: &DevelopmentOp) -> Value {
    match op {
        DevelopmentOp::Submit(request) => {
            serde_json::to_value(request).expect("a development request serializes")
        }
        DevelopmentOp::Status { operation_id } | DevelopmentOp::Cancel { operation_id } => {
            json!({ "operation_id": operation_id })
        }
    }
}

/// Read the served tool's arguments back: the one place the model-facing
/// JSON becomes a typed operation.
pub(super) fn from_arguments(action: DevelopmentAction, input: Value) -> Result<DevelopmentOp> {
    if action == DevelopmentAction::Submit {
        return Ok(DevelopmentOp::Submit(Box::new(serde_json::from_value(
            input,
        )?)));
    }
    let operation_id = input
        .get("operation_id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("operation_id required"))?
        .to_string();
    Ok(match action {
        DevelopmentAction::Status => DevelopmentOp::Status { operation_id },
        _ => DevelopmentOp::Cancel { operation_id },
    })
}

impl Development {
    /// Run one operation for `session`. A submission runs its stages with
    /// `exec`, the submitting session's execution authority.
    pub async fn apply(
        self: &Arc<Self>,
        session: &str,
        op: DevelopmentOp,
        exec: Option<Exec>,
    ) -> Result<DevelopmentStatus> {
        match op {
            DevelopmentOp::Submit(request) => {
                let exec = exec
                    .ok_or_else(|| anyhow!("submitting session execution authority unavailable"))?;
                self.submit(session, *request, exec).await
            }
            DevelopmentOp::Status { operation_id } => self.status(session, &operation_id).await,
            DevelopmentOp::Cancel { operation_id } => self.cancel(session, &operation_id).await,
        }
    }
}

impl Engine {
    /// Run a development operation for a client or a script. It goes through
    /// the operation's served tool, so the session's mode, approvals, hooks
    /// and output cap judge it as they judge the model's call.
    pub async fn run_development(
        self: &Arc<Self>,
        session: &str,
        op: DevelopmentOp,
    ) -> Result<DevelopmentStatus> {
        let name = op.action().tool_name();
        let end = self
            .call_served_tool(
                session,
                ServedCall {
                    name: name.to_string(),
                    arguments: arguments(&op),
                    tool_use_id: None,
                },
                CancellationToken::new(),
                Arc::new(|_| {}),
            )
            .await?;
        match end {
            // Typed callers read durable state, not the model's capped text.
            ServedEnd::Done {
                is_error: false, ..
            } => self.development.status(session, op.operation_id()).await,
            ServedEnd::Done { text, .. } => bail!("development call refused: {text}"),
            ServedEnd::UnknownTool => {
                bail!("development call refused: the session serves no {name}")
            }
            ServedEnd::BadArguments(error) => bail!("development call refused: {error}"),
        }
    }
}

struct DevelopmentTool {
    queue: Arc<Development>,
    descriptor: ToolDescriptor,
    action: DevelopmentAction,
}

pub(crate) fn tools(queue: &Arc<Development>) -> Vec<Arc<dyn Tool>> {
    DevelopmentAction::ALL.into_iter().map(|action| {
        let category = if action == DevelopmentAction::Status { ToolCategory::Read } else { ToolCategory::Execute };
        Arc::new(DevelopmentTool { queue: queue.clone(), action, descriptor: ToolDescriptor {
            name: action.tool_name().to_string(), description: format!("{} a durable development workflow; never activates or installs artifacts", verb(action)),
            input_schema: if action == DevelopmentAction::Submit { json!({
                "type":"object", "required":["operation_id","workflow","source","stages"], "additionalProperties":false,
                "properties": {
                    "operation_id":{"type":"string"}, "workflow":{"type":"string"},
                    "params":{"type":"object","additionalProperties":{"type":"string"}},
                    "source":{"type":"object","required":["worktree","branch","revision","inputs"],"additionalProperties":false,"properties":{
                        "worktree":{"type":"string"}, "branch":{"type":"string"}, "revision":{"type":"string"},
                        "inputs":{"type":"object","additionalProperties":{"type":"string"}}
                    }},
                    "stages":{"type":"array","items":{"type":"object","required":["name","program","args","timeout_secs"],"additionalProperties":false,"properties":{
                        "name":{"type":"string"}, "program":{"type":"string","description":"Absolute executable path"},
                        "args":{"type":"array","items":{"type":"string"}},
                        "env":{"type":"object","description":"Complete environment, no ambient inheritance","additionalProperties":{"type":"string"}},
                        "timeout_secs":{"type":"integer","minimum":1,"maximum":3600},
                        "artifacts":{"type":"array","items":{"type":"string"}}
                    }}}
                }
            }) } else { json!({"type":"object","properties":{"operation_id":{"type":"string"}},"required":["operation_id"],"additionalProperties":false}) },
            category, permission: ToolPermissionSpec { category, params: vec![] }, concurrency: Concurrency::Exclusive,
        }}) as Arc<dyn Tool>
    }).collect()
}

#[async_trait::async_trait]
impl Tool for DevelopmentTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }
    fn validate_input(&self, input: &Value) -> std::result::Result<(), String> {
        match from_arguments(self.action, input.clone()) {
            Ok(DevelopmentOp::Submit(request)) => validate(&request).map_err(|e| e.to_string()),
            Ok(_) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
    async fn run(&self, input: Value, ctx: &ToolContext) -> ToolOutput {
        let result = async {
            ensure!(!ctx.session_id.is_empty(), "development requires a session");
            let op = from_arguments(self.action, input)?;
            self.queue
                .apply(&ctx.session_id, op, ctx.state.get::<Exec>().cloned())
                .await
        }
        .await;
        match result {
            Ok(row) => ToolOutput::ok(serde_json::to_string(&row).expect("status serialization")),
            Err(e) => ToolOutput::error(format!("{e:#}")),
        }
    }
}
