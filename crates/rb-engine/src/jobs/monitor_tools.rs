//! The monitor tools a top-level session gets: `monitor_register`,
//! `monitor_cancel` and `monitor_list`, as `Tool` values the engine builds for
//! the session. Each reads the session and cwd from its call, so none locks
//! the session.

use crate::*;
use rb_tools::{
    Concurrency, ToolCategory, ToolContext, ToolDescriptor, ToolOutput, ToolPermissionSpec,
};
use std::path::PathBuf;

pub(crate) const MONITOR_REGISTER_TOOL_NAME: &str = "monitor_register";
pub(crate) const MONITOR_CANCEL_TOOL_NAME: &str = "monitor_cancel";
pub(crate) const MONITOR_LIST_TOOL_NAME: &str = "monitor_list";

/// One call of a monitor tool: the session it belongs to, its cwd and the
/// raw input.
pub struct MonitorCall {
    pub session_id: String,
    pub cwd: PathBuf,
    pub input: serde_json::Value,
}

/// What a monitor tool does with its call.
#[derive(Clone, Copy)]
enum Op {
    Register,
    Cancel,
    List,
}

/// A monitor tool of one session.
struct MonitorTool {
    engine: Arc<Engine>,
    op: Op,
    descriptor: ToolDescriptor,
}

#[async_trait::async_trait]
impl Tool for MonitorTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn run(&self, input: serde_json::Value, ctx: &ToolContext) -> ToolOutput {
        let call = MonitorCall {
            session_id: ctx.session_id.clone(),
            cwd: ctx.cwd.clone(),
            input,
        };
        let engine = self.engine.clone();
        // `monitor_register` judges its command against the session's mode
        // itself: a background monitor cannot ask, so the gate lets the call
        // through and a command the mode would not run silently is refused.
        let result = match self.op {
            Op::Register => engine.monitor_register(call).await,
            Op::Cancel => engine.monitor_cancel(call).await,
            Op::List => engine.monitor_list(call).await,
        };
        match result {
            Ok(payload) => ToolOutput::ok(payload.to_string()),
            Err(e) => ToolOutput::error(e.to_string()),
        }
    }
}

/// The monitor tools of a session, in name order.
pub(crate) fn monitor_tools(engine: &Arc<Engine>) -> Vec<Arc<dyn Tool>> {
    [
        (Op::Cancel, monitor_cancel_descriptor()),
        (Op::List, monitor_list_descriptor()),
        (Op::Register, monitor_register_descriptor()),
    ]
    .into_iter()
    .map(|(op, descriptor)| {
        Arc::new(MonitorTool {
            engine: engine.clone(),
            op,
            descriptor,
        }) as Arc<dyn Tool>
    })
    .collect()
}

/// Synthetic monitor tools (issue #94): a lead registers a bounded periodic
/// shell check that the daemon runs on a timer; when it hits a terminal state
/// the daemon wakes this session with the outcome.
fn monitor_register_descriptor() -> ToolDescriptor {
    ToolDescriptor {
        name: MONITOR_REGISTER_TOOL_NAME.to_string(),
        description:
            "Watch something slow, such as CI, without polling: `command` runs on a timer \
             and you are woken when a check matches `failure` or `success`. The command \
             must be allowed without a prompt."
                .to_string(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "Shell command" },
                "every_seconds": { "type": "integer", "description": "Default 30, min 5" },
                "timeout_seconds": { "type": "integer", "description": "Default 1800, max 7200" },
                "check_timeout_seconds": { "type": "integer", "description": "Default 60, max 300" },
                "success": {
                    "type": "object",
                    "properties": {
                        "exit_code": { "type": "integer" },
                        "output_contains": { "type": "string" }
                    }
                },
                "failure": {
                    "type": "object",
                    "properties": {
                        "exit_code": { "type": "integer" },
                        "output_contains": { "type": "string" }
                    }
                }
            },
            "required": ["command", "success"]
        }),
        category: ToolCategory::Execute,
        permission: ToolPermissionSpec {
            category: ToolCategory::Execute,
            params: vec![],
        },
        concurrency: Concurrency::Exclusive,
    }
}

fn monitor_cancel_descriptor() -> ToolDescriptor {
    ToolDescriptor {
        name: MONITOR_CANCEL_TOOL_NAME.to_string(),
        description: "Cancel a monitor. Returns its final status.".to_string(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "A monitor_id" }
            },
            "required": ["id"]
        }),
        category: ToolCategory::Execute,
        permission: ToolPermissionSpec {
            category: ToolCategory::Execute,
            params: vec![],
        },
        concurrency: Concurrency::Exclusive,
    }
}

fn monitor_list_descriptor() -> ToolDescriptor {
    ToolDescriptor {
        name: MONITOR_LIST_TOOL_NAME.to_string(),
        description: "List this session's monitors and their status.".to_string(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {}
        }),
        category: ToolCategory::Read,
        permission: ToolPermissionSpec {
            category: ToolCategory::Read,
            params: vec![],
        },
        concurrency: Concurrency::Exclusive,
    }
}
