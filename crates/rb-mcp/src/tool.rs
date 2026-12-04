//! A server's tool as a rustbucket tool: it runs through the same executor,
//! permission gate, hooks and output cap as `shell`.

use crate::client::server::{CallContext, RemoteTool, Server};
use async_trait::async_trait;
use rb_schema::tool::{PermissionParamSpec, ToolCategory, ToolDescriptor, ToolPermissionSpec};
use rb_tools::{Tool, ToolContext, ToolOutput};
use std::sync::Arc;

pub(crate) struct McpTool {
    descriptor: ToolDescriptor,
    server: Arc<Server>,
    raw: String,
}

impl McpTool {
    pub fn new(server: Arc<Server>, remote: RemoteTool) -> Self {
        // An MCP tool can do anything, so it is judged as running a program,
        // unless the user trusts the server's word that it only reads.
        let category = if remote.read_only {
            ToolCategory::Read
        } else {
            ToolCategory::Execute
        };
        let mut tags = Vec::new();
        if remote.read_only {
            tags.push("mcp.hint.read_only".to_string());
        }
        if remote.destructive {
            tags.push("mcp.hint.destructive".to_string());
        }
        if remote.open_world {
            tags.push("mcp.hint.open_world".to_string());
        }
        if remote.idempotent {
            tags.push("mcp.hint.idempotent".to_string());
        }
        if remote.requires_user {
            tags.push("mcp.requires_user".to_string());
        }
        let description = if remote.description.is_empty() {
            format!("Tool {} of MCP server {}.", remote.raw, server.spec.name)
        } else {
            remote.description.clone()
        };
        let descriptor = ToolDescriptor {
            name: remote.qualified.clone(),
            description,
            input_schema: remote.input_schema.clone(),
            category,
            permission: ToolPermissionSpec {
                category,
                params: vec![PermissionParamSpec::Mcp {
                    server: server.spec.name.clone(),
                    tool: remote.raw.clone(),
                    tags,
                }],
            },
            concurrency: Default::default(),
        };
        Self {
            descriptor,
            server,
            raw: remote.raw,
        }
    }
}

#[async_trait]
impl Tool for McpTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn run(&self, input: serde_json::Value, ctx: &ToolContext) -> ToolOutput {
        self.server
            .call_tool(
                &self.raw,
                input,
                CallContext {
                    cancel: ctx.cancel.clone(),
                    progress: ctx.progress.clone(),
                    tool_use_id: ctx.tool_use_id.clone(),
                },
            )
            .await
    }
}
