//! Questions the daemon puts to the user (plugins A8): whether to trust a
//! workspace, whether to give a plugin a grant, what a plugin's `rb.ask`
//! wants to know, what an MCP server asks for, what the model's `ask` tool
//! wants to know.
//!
//! One mechanism serves them all. The daemon keeps a question until someone
//! answers it, so a client that restarts and attaches is shown it again. A
//! run with nobody at the terminal answers with the question's default.
//! Whoever the client lets draw a card may also answer it: the daemon checks
//! every answer against its question whoever sent it.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// What a question is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionKind {
    /// Load a workspace's project code.
    Trust,
    /// Give a plugin authority it declared.
    Grant,
    /// A plugin's `rb.ask`.
    Plugin,
    /// An MCP server's elicitation: a form to fill or a URL to open.
    Elicitation,
    /// The model's `ask` tool: the structured questions it carries on
    /// [`Question::items`], answered as one `answers` list.
    Model,
}

/// One answer the user can pick.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub id: String,
    pub label: String,
    /// Picking it sends the values of the question's `fields`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub submits: bool,
}

impl QuestionOption {
    pub fn new(id: &str, label: &str) -> Self {
        Self {
            id: id.to_string(),
            label: label.to_string(),
            submits: false,
        }
    }
}

/// The type of a form field.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FieldKind {
    String {
        /// `email`, `uri`, `date`, `date-time`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        format: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_length: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_length: Option<u64>,
    },
    Number {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        minimum: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        maximum: Option<f64>,
    },
    Integer {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        minimum: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        maximum: Option<i64>,
    },
    Boolean,
    /// One of `values`, shown as `labels` when there are as many.
    Choice {
        values: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        labels: Vec<String>,
    },
}

/// One field of a form.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuestionField {
    /// The key of its value in the answer.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(flatten)]
    pub kind: FieldKind,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
}

/// The kind of answer one item of the model's `ask` takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskType {
    /// One of the item's options.
    Select,
    /// Any number of the item's options.
    Multi,
    /// Yes or no.
    Confirm,
    /// Free text.
    Text,
}

/// What a free-text answer of an `ask` item is labeled with: a select or
/// multi answer the options do not hold is the Other choice, with its text
/// beside it in `other`.
pub const OTHER: &str = "Other";

/// One choice an item of the model's `ask` offers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Markdown or code shown beside the list while it is in focus.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// The option the model put first and points the user at.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recommended: bool,
}

/// One structured question of the model's `ask` tool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskItem {
    /// A tab label, at most 16 characters.
    pub header: String,
    /// The whole question.
    pub question: String,
    #[serde(rename = "type")]
    pub kind: AskType,
    /// The choices, for `select` and `multi`: 2 to 6.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<AskOption>,
    /// `select` and `multi`: accept a free-text Other answer. Default true,
    /// so the field is written only to turn it off.
    #[serde(
        default = "ask_other_allowed",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub allow_other: bool,
    /// `text`: the input box's placeholder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    /// `text`: take several lines.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub multiline: bool,
}

fn ask_other_allowed() -> bool {
    true
}

/// A question waiting for the user.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Question {
    pub id: String,
    /// The session it belongs to. `None` for a question of the daemon as a
    /// whole, which every attached client is shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub kind: QuestionKind,
    pub title: String,
    #[serde(default)]
    pub body: String,
    pub options: Vec<QuestionOption>,
    /// The option a run with nobody to ask picks, and the one a client
    /// picks when the user dismisses the question.
    pub default: String,
    /// Who asks: a plugin, an MCP server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// A form whose values go with an option that `submits`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<QuestionField>,
    /// The address the question is about, for a client to open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The structured questions of a question of kind `model`, answered as
    /// one `answers` list in [`Answer::values`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<AskItem>,
}

impl Question {
    /// The option `id`, when the question has it.
    pub fn option(&self, id: &str) -> Option<&QuestionOption> {
        self.options.iter().find(|option| option.id == id)
    }
}

/// What the user answered.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Answer {
    pub choice: String,
    /// The form's values, for an option that submits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<Map<String, Value>>,
}
