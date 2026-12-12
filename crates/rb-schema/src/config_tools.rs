//! The `rb.opt.tools` fields beyond `max_result_chars`: tools turned off for
//! the session, whether the model's `ask` tool is offered, and the limits of
//! the tools whose limit a user may want to move. The defaults are the
//! numbers the tools ran with before these were options
//! (`rb_tools::limits`).

use crate::knob::Knob;
use serde::{Deserialize, Serialize};

/// Lines `read_file` returns when the call sets no `limit`.
pub const READ_MAX_LINES: Knob = Knob::new(2_000, 50, 100_000);
/// Bytes after which `read_file` stops adding lines.
pub const READ_MAX_BYTES: Knob = Knob::new(50 * 1024, 4 * 1024, 2 * 1024 * 1024);
/// Skills one session may load with `use_skill`.
pub const USE_SKILL_MAX_LOADED: Knob = Knob::new(16, 1, 256);

/// Most names `disabled` may hold.
pub const MAX_DISABLED_TOOLS: usize = 64;

/// `rb.opt.tools.read_file`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadFileOptions {
    pub max_lines: usize,
    pub max_bytes: usize,
}

impl Default for ReadFileOptions {
    fn default() -> Self {
        Self {
            max_lines: READ_MAX_LINES.default_usize(),
            max_bytes: READ_MAX_BYTES.default_usize(),
        }
    }
}

/// `rb.opt.tools.use_skill`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UseSkillOptions {
    pub max_loaded: usize,
}

impl Default for UseSkillOptions {
    fn default() -> Self {
        Self {
            max_loaded: USE_SKILL_MAX_LOADED.default_usize(),
        }
    }
}

/// `rb.opt.tools.ask`: whether the model's `ask` tool is offered at all.
/// On by default, so the model can ask the user mid-turn through the ask
/// card; turn it off with `rb.opt.tools.ask = { enabled = false }`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskOptions {
    pub enabled: bool,
}

impl Default for AskOptions {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// Check the names of `rb.opt.tools.disabled`: plain tool names. Whether a
/// tool of that name exists is checked where the tools are known.
pub fn check_disabled(names: &[String]) -> Result<(), String> {
    if names.len() > MAX_DISABLED_TOOLS {
        return Err(format!(
            "tools.disabled holds at most {MAX_DISABLED_TOOLS} names"
        ));
    }
    for name in names {
        if name.is_empty() || name.len() > 128 {
            return Err("tools.disabled names must be 1 to 128 bytes".into());
        }
        if name
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '/' || c == '\\')
        {
            return Err(format!(
                "tools.disabled name {name:?} must not hold whitespace, control characters or slashes"
            ));
        }
    }
    Ok(())
}

/// Explicit access to Brave Search, off in every session by default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSearchOptions {
    pub enabled: bool,
}

impl crate::config::ToolOptions {
    /// The options with `max_result_chars` set and every other field at its
    /// default.
    pub fn with_max_result_chars(max_result_chars: usize) -> Self {
        Self {
            max_result_chars,
            disabled: Vec::new(),
            ask: AskOptions::default(),
            web_search: WebSearchOptions::default(),
            read_file: ReadFileOptions::default(),
            use_skill: UseSkillOptions::default(),
        }
    }

    /// Range checks of everything but `max_result_chars`.
    pub fn check(&self) -> Result<(), String> {
        check_disabled(&self.disabled)?;
        READ_MAX_LINES.check("tools.read_file.max_lines", self.read_file.max_lines as u64)?;
        READ_MAX_BYTES.check("tools.read_file.max_bytes", self.read_file.max_bytes as u64)?;
        USE_SKILL_MAX_LOADED.check(
            "tools.use_skill.max_loaded",
            self.use_skill.max_loaded as u64,
        )
    }
}
