//! `submit_result`: the tool a child spawned with an `output_schema` records
//! its result through. The engine builds it for that child alone, with the
//! caller's schema as the tool's own input schema, so the model sees exactly
//! the shape to answer in and the checker's message names the path of what
//! does not fit. A valid call stores the object on the run and ends the
//! child's turn after the batch of results it belongs to
//! ([`rb_tools::ToolOutput::stop_turn`]).

use super::*;
use rb_agent::agents::{SUBMIT_RESULT_TOOL_NAME, check_result};
use rb_tools::{
    Concurrency, PermissionParamSpec, Tool, ToolCategory, ToolContext, ToolDescriptor, ToolEffect,
    ToolOutput, ToolPermissionSpec,
};

/// Where the child's recorded result waits for the run to end. The tool and
/// the child's turn loop share one.
#[derive(Default)]
pub(crate) struct ResultSlot(std::sync::Mutex<Option<serde_json::Value>>);

impl ResultSlot {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Record the result. Only the first call lands: a second one is the
    /// model retrying what already succeeded.
    fn record(&self, result: serde_json::Value) -> std::result::Result<(), String> {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return Err("already recorded: this run has its result".to_string());
        }
        *slot = Some(result);
        Ok(())
    }

    /// Whether a result was recorded.
    pub(crate) fn recorded(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    /// The recorded result, when the child handed one in.
    pub(crate) fn take(&self) -> Option<serde_json::Value> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

/// The tool itself. The engine registers it in the child session's tool set
/// after the session tools, so it also replaces any tool of the same name a
/// script registered.
pub(crate) struct SubmitResultTool {
    descriptor: ToolDescriptor,
    slot: Arc<ResultSlot>,
}

impl SubmitResultTool {
    pub(crate) fn new(schema: &serde_json::Value, slot: Arc<ResultSlot>) -> Self {
        Self {
            descriptor: ToolDescriptor {
                name: SUBMIT_RESULT_TOOL_NAME.to_string(),
                description: "Record this task's final result and end the run. The input \
                     must be one object matching the schema exactly; on a mismatch the \
                     error names the path to fix. Call it once, with the whole result, \
                     when the task is done."
                    .to_string(),
                input_schema: schema.clone(),
                category: ToolCategory::Read,
                permission: ToolPermissionSpec {
                    category: ToolCategory::Read,
                    params: vec![PermissionParamSpec::DefaultEffect {
                        effect: ToolEffect::Allow,
                    }],
                },
                concurrency: Concurrency::Exclusive,
            },
            slot,
        }
    }
}

#[async_trait::async_trait]
impl Tool for SubmitResultTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    /// Lua callers have one empty table where JSON has `{}` and `[]`: an
    /// empty table becomes the array the schema's spot asks for, as the
    /// schema itself is normalized at registration.
    fn normalize_input(&self, input: &mut serde_json::Value) {
        rb_tools::schema_check::normalize_input(&self.descriptor.input_schema, input);
    }

    /// The same check the schema subset runs on any input, before the
    /// permission layer sees the call: the model reads the path of what does
    /// not fit and retries in the same turn.
    fn validate_input(&self, input: &serde_json::Value) -> std::result::Result<(), String> {
        rb_tools::schema_check::validate(&self.descriptor.input_schema, input)
    }

    async fn run(&self, input: serde_json::Value, _ctx: &ToolContext) -> ToolOutput {
        if let Err(reason) = check_result(&self.descriptor.input_schema, &input) {
            return ToolOutput::error(reason);
        }
        if let Err(reason) = self.slot.record(input) {
            return ToolOutput::error(reason);
        }
        ToolOutput::ok("{\"recorded\": true}").stopping_turn()
    }
}
