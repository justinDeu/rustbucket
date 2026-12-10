//! MCP servers as rustbucket tools, prompts and resources.
//!
//! A library over the official SDK, `rmcp`, with no rmcp type in its public
//! API and no knowledge of Lua, the socket protocol, the TUI or the turn
//! loop. A host reads server entries with [`config`], opens an
//! [`McpSession`] per session, and puts its [`McpSession::tools`] in the
//! session's tool set. Events come back through an [`EventSink`].
//!
//! With the `server` feature the crate also serves a host's tools to MCP
//! clients: see [`server`].
//!
//! Both protocol eras work: a server is asked `server/discover` first and
//! falls back to `initialize` when it does not know it (2025-11-25 and
//! earlier). Transports: stdio, and streamable HTTP with static headers, a
//! headers helper, or OAuth.

mod client;
pub mod config;
mod content;
pub mod names;
#[cfg(feature = "server")]
pub mod server;
mod session;
#[doc(hidden)]
pub mod test_server;
mod tool;

pub use client::elicit::{ElicitationAnswer, ElicitationRequest, Elicitor, form_fields};
pub use client::http::{AuthFile, LoginIo};
pub use client::launch::{Channel, DefaultLauncher, HttpTarget, LaunchContext, Launcher};
pub use client::process::{ServerProcess, StderrTail};
pub use session::{McpOptions, McpSession, SessionContext, StartAs};

use rb_schema::ipc::McpServerInfo;
use std::sync::Arc;

/// SDK tracing includes raw peer messages before our handlers can redact them.
/// Hosts must apply this filter even when enabling verbose logs; use the
/// credential-safe `rustbucket::mcp` diagnostics instead.
pub fn safe_log_target(target: &str) -> bool {
    target != "rmcp" && !target.starts_with("rmcp::")
}

/// What a session's servers report.
#[derive(Clone, Debug)]
pub enum McpEvent {
    /// A server's state, tools or prompts changed.
    Status(Box<McpServerInfo>),
    /// Something the user should hear about, such as a question a server
    /// asked that rustbucket declined.
    Notice { server: String, text: String },
    /// Open this URL to sign in to `server`.
    AuthUrl { server: String, url: String },
}

/// Where a session's events go.
pub type EventSink = Arc<dyn Fn(McpEvent) + Send + Sync>;

/// One message of a prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptMessage {
    /// The message is the assistant's; otherwise it is the user's.
    pub assistant: bool,
    pub text: String,
}

/// What reading a resource gave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceBody {
    /// The text, or for binary content a line naming the file it was saved
    /// to.
    pub text: String,
    pub mime_type: Option<String>,
    pub binary: bool,
}
