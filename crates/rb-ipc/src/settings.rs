//! What `/settings` asks and saves: values of `rb.opt` paths, where each one
//! comes from, and the changes the user's `settings.json` takes
//! (`rb_schema::settings`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One change to the user's `settings.json`: `value` sets the `rb.opt` path,
/// `None` removes the file's value so what the other files set shows again.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingChange {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
}

/// One place that sets a path, as the load applied it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingSource {
    /// `user`, `project` or `plugin:<name>`.
    pub layer: String,
    /// The `file:line` of the assignment, or `settings.json`.
    pub source: String,
    pub value: Value,
}

/// A value a choice field may take.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingChoice {
    pub value: Value,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// An `rb.opt` path as the session's load left it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingField {
    pub path: String,
    /// The value in effect. `None`: nothing sets it and it has no default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    /// What `settings.json` holds for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved: Option<Value>,
    /// Every file that sets it, in the order the load applied them: the
    /// last is in effect.
    #[serde(default)]
    pub sources: Vec<SettingSource>,
    /// The values it may take, when the daemon knows them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<SettingChoice>,
}
