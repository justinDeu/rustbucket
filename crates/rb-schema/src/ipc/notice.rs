use serde::{Deserialize, Serialize};

/// How a plugin's notice is meant (`rb.notify`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NoticeLevel {
    #[default]
    Info,
    Warn,
    Error,
}
