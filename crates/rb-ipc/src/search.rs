//! A page of matches from saved conversations. No query text is echoed.

use rb_schema::transcript::Role;
use serde::{Deserialize, Serialize};

/// Resume at this session and, if given, this message (inclusive).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchCursor {
    pub session_id: String,
    pub message_id: Option<String>,
}

/// One matching message and its position in the conversation.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchHit {
    pub session_id: String,
    pub title: String,
    pub working_dir: Option<String>,
    pub turn: usize,
    pub role: Role,
    pub message_id: String,
    pub excerpt: String,
}
