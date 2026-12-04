//! What a client sees of a session's MCP servers.

use serde::{Deserialize, Serialize};

/// Where a server is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpServerState {
    /// Configured and not started yet.
    Pending,
    /// A project server the user has not approved.
    NeedsApproval,
    Connecting,
    Ready,
    /// It could not start, or it stopped. `error` says why.
    Failed,
    /// Turned off by the user or its config.
    Disabled,
    /// A remote server that wants the user to sign in.
    NeedsAuth,
}

/// One server of a session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerInfo {
    pub name: String,
    pub state: McpServerState,
    /// `user`, `project`, `plugin` or `host`.
    pub scope: String,
    /// `stdio`, `http`, or a transport rustbucket does not speak.
    pub transport: String,
    /// The command line or the URL.
    pub target: String,
    /// The file the entry came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Names of the variables or headers the entry sets, never their values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_names: Vec<String>,
    /// The protocol revision the server speaks, once connected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<String>,
    /// The names the model sees for the server's tools.
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub prompts: Vec<McpPromptInfo>,
    #[serde(default)]
    pub resource_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// What reading the entry noticed: unknown keys, unset variables.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// The last lines a stdio server wrote to stderr.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_tail: Option<String>,
}

/// A prompt a server offers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPromptInfo {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub arguments: Vec<McpPromptArgument>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPromptArgument {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub required: bool,
}

/// A resource a server offers, for the `@` picker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpResourceInfo {
    pub server: String,
    pub uri: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// What `McpServerAction` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpAction {
    /// Stop the server if it runs and start it again. Clears the restart
    /// limit.
    Reconnect,
    /// Start a server that was turned off, and remember that for the project.
    Enable,
    /// Stop the server and remember that for the project.
    Disable,
    /// Let a project server start, and remember that while its command or
    /// URL stays the same.
    Approve,
    /// Sign in to a remote server.
    Login,
    /// Forget the tokens of a remote server.
    Logout,
}

/// How a served tool call ended, besides its output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServedToolStatus {
    /// The call ran, or was refused with a reason the caller reads.
    #[default]
    Done,
    /// The session serves no tool of that name.
    UnknownTool,
    /// The arguments are not a JSON object.
    BadArguments,
}

impl ServedToolStatus {
    pub fn is_done(&self) -> bool {
        *self == Self::Done
    }
}
