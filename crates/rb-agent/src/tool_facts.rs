//! The tool call as a hook sees it: the call itself and the facts the
//! permission layer works out of its input, so a hook does not parse a shell
//! line or a path argument again.

use rb_schema::hook::{McpRef, ToolCallCtx, ToolCommand, ToolResource};
use rb_schema::tool::{PermissionParamSpec, ToolCategory, ToolDescriptor};
use rb_tools::Tool;
use rb_tools::permissions::request::{
    ResourceAccess, ResourceKind, ShellParseState, build_permission_request,
};
use std::borrow::Cow;
use std::path::Path;

/// The descriptor call `call_id` is judged by: the tool's own, or the one it
/// makes for this input ([`Tool::descriptor_for`]). `Err` is the result of a
/// call that cannot be judged.
pub(crate) async fn call_descriptor<'a>(
    tool: &'a dyn Tool,
    call_id: &str,
    input: &serde_json::Value,
) -> Result<Cow<'a, ToolDescriptor>, String> {
    match tool.descriptor_for(call_id, input).await? {
        Some(descriptor) => Ok(Cow::Owned(descriptor)),
        None => Ok(Cow::Borrowed(tool.descriptor())),
    }
}

/// [`call_descriptor`] for a call the gate already judged, where it only
/// feeds a hook's context: a call that cannot be judged shows the tool's own
/// descriptor.
pub(crate) async fn judged_descriptor<'a>(
    tool: &'a dyn Tool,
    call_id: &str,
    input: &serde_json::Value,
) -> Cow<'a, ToolDescriptor> {
    call_descriptor(tool, call_id, input)
        .await
        .unwrap_or(Cow::Borrowed(tool.descriptor()))
}

/// The result the model reads when `input` is not what the tool takes, or
/// `None` when the tool accepts it.
pub(crate) fn invalid_input(
    tool: &dyn Tool,
    name: &str,
    input: &serde_json::Value,
) -> Option<String> {
    tool.validate_input(input)
        .err()
        .map(|reason| format!("Invalid input for {name}: {reason}"))
}

/// Who runs the call: what every call of one turn has in common.
pub(crate) struct CallSite<'a> {
    pub session_id: &'a str,
    pub turn_id: &'a str,
    pub mode: std::borrow::Cow<'a, str>,
    pub cwd: &'a Path,
    pub agent: Option<&'a str>,
}

/// The context of the call `name` with `input`. A call whose facts cannot be
/// worked out still gets a context, with none of the derived fields.
pub(crate) fn tool_call_ctx(
    site: &CallSite<'_>,
    descriptor: &ToolDescriptor,
    name: &str,
    tool_use_id: &str,
    input: &serde_json::Value,
) -> ToolCallCtx {
    let mut ctx = ToolCallCtx {
        session_id: site.session_id.to_string(),
        turn_id: site.turn_id.to_string(),
        tool: name.to_string(),
        tool_use_id: tool_use_id.to_string(),
        input: input.clone(),
        cwd: site.cwd.to_string_lossy().into_owned(),
        agent: site.agent.map(str::to_string),
        mode: site.mode.to_string(),
        category: category_label(descriptor.category).to_string(),
        resources: Vec::new(),
        command: None,
        mcp: mcp_of(descriptor).or_else(|| mcp_ref(name)),
    };
    let Ok(request) =
        // The hook context judges the whole line as typed: no session roots
        // reach it, so a `cd` never re-roots what a hook sees.
        build_permission_request(
            site.session_id,
            &site.mode,
            descriptor,
            input,
            site.cwd,
            &rb_tools::scope::ScopeRoots::new(site.cwd, &[], None),
        )
    else {
        return ctx;
    };
    ctx.resources = request
        .resources
        .iter()
        .filter(|resource| resource.kind == ResourceKind::Path)
        .map(|resource| ToolResource {
            kind: "path".to_string(),
            path: resource.canonical.as_deref().map_or_else(
                || resource.raw.clone(),
                |p| p.to_string_lossy().into_owned(),
            ),
            access: match resource.access {
                ResourceAccess::Write => "write",
                _ => "read",
            }
            .to_string(),
        })
        .collect();
    ctx.command = request.command.map(|facts| ToolCommand {
        compound: facts.parse_state != ShellParseState::Simple || facts.has_list,
        raw: facts.raw,
        program: facts.program,
        args: facts.args,
    });
    ctx
}

pub(crate) fn category_label(category: ToolCategory) -> &'static str {
    match category {
        ToolCategory::Read => "read",
        ToolCategory::Write => "write",
        ToolCategory::Execute => "execute",
        ToolCategory::Network => "network",
        ToolCategory::Other => "other",
    }
}

/// The server and raw tool name an MCP tool's descriptor carries. The
/// model-visible name may be sanitized or cut, so this is the one to trust.
fn mcp_of(descriptor: &ToolDescriptor) -> Option<McpRef> {
    descriptor
        .permission
        .params
        .iter()
        .find_map(|param| match param {
            PermissionParamSpec::Mcp { server, tool, .. } => Some(McpRef {
                server: server.clone(),
                tool: tool.clone(),
            }),
            _ => None,
        })
}

/// `mcp__<server>__<tool>` names a tool of an MCP server, for a tool that
/// does not say so in its descriptor.
fn mcp_ref(name: &str) -> Option<McpRef> {
    let rest = name.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    Some(McpRef {
        server: server.to_string(),
        tool: tool.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_mcp_tool_name_splits_into_server_and_tool() {
        assert_eq!(
            mcp_ref("mcp__github__create_issue"),
            Some(McpRef {
                server: "github".into(),
                tool: "create_issue".into()
            })
        );
        assert_eq!(mcp_ref("shell"), None);
        assert_eq!(mcp_ref("mcp__broken"), None);
    }

    // The descriptor knows the server and the raw tool name, which the
    // model-visible name may have changed.
    #[test]
    fn an_mcp_tool_descriptor_names_server_and_raw_tool() {
        use rb_schema::tool::ToolPermissionSpec;
        let descriptor = ToolDescriptor {
            name: "mcp__my__srv__files_read".into(),
            description: String::new(),
            input_schema: json!({"type": "object"}),
            category: ToolCategory::Execute,
            permission: ToolPermissionSpec {
                category: ToolCategory::Execute,
                params: vec![PermissionParamSpec::Mcp {
                    server: "my__srv".into(),
                    tool: "files.read".into(),
                    tags: vec![],
                }],
            },
            concurrency: Default::default(),
        };
        let site = CallSite {
            session_id: "s",
            turn_id: "t",
            mode: "regular".into(),
            cwd: Path::new("/tmp"),
            agent: None,
        };
        let ctx = tool_call_ctx(&site, &descriptor, &descriptor.name, "c1", &json!({}));
        assert_eq!(
            ctx.mcp,
            Some(McpRef {
                server: "my__srv".into(),
                tool: "files.read".into()
            })
        );
    }

    #[test]
    fn a_shell_call_carries_its_command_and_a_file_call_its_path() {
        use rb_tools::Tool;
        let site = CallSite {
            session_id: "s",
            turn_id: "t",
            mode: "regular".into(),
            cwd: Path::new("/tmp"),
            agent: Some("explore"),
        };
        let shell = rb_tools::shell::ShellTool::new();
        let ctx = tool_call_ctx(
            &site,
            shell.descriptor(),
            "shell",
            "c1",
            &json!({"command": "git status"}),
        );
        assert_eq!(ctx.category, "execute");
        assert_eq!(ctx.agent.as_deref(), Some("explore"));
        let command = ctx.command.expect("a command");
        assert_eq!(command.program.as_deref(), Some("git"));
        assert_eq!(command.args, ["status"]);
        assert!(!command.compound);

        let read = rb_tools::read_file::ReadFileTool::new();
        let ctx = tool_call_ctx(
            &site,
            read.descriptor(),
            "read_file",
            "c2",
            &json!({"path": "/tmp/x.txt"}),
        );
        assert_eq!(ctx.category, "read");
        assert_eq!(ctx.resources.len(), 1);
        assert_eq!(ctx.resources[0].access, "read");
        assert!(ctx.resources[0].path.ends_with("x.txt"));
    }
}
