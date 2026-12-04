//! The durable development operations a script or a client asks the host
//! for. The host runs them; the policy of a workflow stays in Lua.

use rb_schema::ipc::development::DevelopmentSubmit;

/// What a caller asks the development queue: the typed form IPC, Lua and the
/// served tools all reduce to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DevelopmentOp {
    Submit(Box<DevelopmentSubmit>),
    Status { operation_id: String },
    Cancel { operation_id: String },
}

/// The three operations, each served as a tool of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DevelopmentAction {
    Submit,
    Status,
    Cancel,
}

impl DevelopmentAction {
    pub const ALL: [Self; 3] = [Self::Submit, Self::Status, Self::Cancel];

    /// The served tool that runs this action.
    pub fn tool_name(self) -> &'static str {
        match self {
            Self::Submit => "development_submit",
            Self::Status => "development_status",
            Self::Cancel => "development_cancel",
        }
    }
}

impl DevelopmentOp {
    pub fn action(&self) -> DevelopmentAction {
        match self {
            Self::Submit(_) => DevelopmentAction::Submit,
            Self::Status { .. } => DevelopmentAction::Status,
            Self::Cancel { .. } => DevelopmentAction::Cancel,
        }
    }

    pub fn operation_id(&self) -> &str {
        match self {
            Self::Submit(request) => &request.operation_id,
            Self::Status { operation_id } | Self::Cancel { operation_id } => operation_id,
        }
    }
}
