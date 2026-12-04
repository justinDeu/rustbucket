//! Rustbucket's tools as an MCP server.
//!
//! [`ToolServer`] answers the protocol for one binding of a [`ToolHost`]: it
//! lists the host's tools, and runs each `tools/call` through the host, which
//! is where the permission gate, the hooks and the output cap live. The
//! handler knows nothing of sessions, sockets or the turn loop, and speaks
//! both protocol eras (`initialize` and `server/discover`) over any byte
//! channel [`serve_on`] is given: a Unix socket, a child's stdio, or the
//! control channel of an agent backend that carries MCP messages inside its
//! own protocol.
//!
//! A host refuses a call by returning a result with `is_error` set and the
//! reason as its text, so the calling model reads it and adapts. A protocol
//! error is for a tool the host does not serve and arguments that are not an
//! object.

mod handler;

pub use handler::{Connection, ServeOptions, ToolServer, serve_on};

use async_trait::async_trait;
use rb_schema::tool::ToolDescriptor;
use rb_tools::ToolOutput;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Names the tools one server instance serves, for a host that serves
/// several: the engine's host takes it for a session id.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BindingId(pub String);

impl BindingId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
}

/// Where a host says a call is still waiting. The server sends it to the
/// client as a progress notification when the client asked for them, which
/// also keeps a client from timing a silent call out.
pub type ProgressSink = Arc<dyn Fn(String) + Send + Sync>;

/// What a host knows about one call besides its name and arguments.
pub struct CallCtx {
    /// The id of the `tool_use` of the caller's transcript this call
    /// answers, when the client sent one in `_meta`. A host that keeps a
    /// transcript records the result under it.
    pub tool_use_id: Option<String>,
    /// Cancelled when the client cancels the call or goes away.
    pub cancel: CancellationToken,
    pub progress: ProgressSink,
}

/// Why a call has no result to give back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallFailure {
    /// The host serves no tool of that name.
    UnknownTool,
    /// The arguments are not a JSON object.
    BadArguments(String),
    /// The host could not run the call at all.
    Failed(String),
}

/// The tools a server serves and the way they run.
#[async_trait]
pub trait ToolHost: Send + Sync {
    /// The tools bound to `binding`, as the caller may see them.
    async fn list_tools(&self, binding: &BindingId) -> Result<Vec<ToolDescriptor>, String>;

    /// A signal that the tools bound to `binding` changed. Its value moves
    /// each time the list may be different, and the server then tells the
    /// client with `notifications/tools/list_changed`. `None`, the default,
    /// is a host whose list never changes: the server does not claim
    /// `listChanged` for it.
    fn tools_changed(&self, _binding: &BindingId) -> Option<tokio::sync::watch::Receiver<u64>> {
        None
    }

    /// Run the tool `name` with `arguments` (a JSON object) as the call
    /// `ctx` describes. A refusal is a result with `is_error` set.
    async fn call_tool(
        &self,
        binding: &BindingId,
        name: &str,
        arguments: serde_json::Value,
        ctx: CallCtx,
    ) -> Result<ToolOutput, CallFailure>;
}
