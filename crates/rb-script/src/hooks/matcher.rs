//! The filter a hook registers with, evaluated by the host before it calls
//! the handler (`lua-api.md` section 3.1, `HookMatch`).

use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::Deserialize;
use serde_json::Value;

/// What a hook is called for. An empty field matches everything. A call
/// reaches the hook when every field that is set matches.
#[derive(Clone, Debug, Default)]
pub struct HookMatch {
    /// Tool names. Patterns may use globs: `mcp__github__*`.
    tool: Option<GlobSet>,
    /// Active agent names. `""` matches the top-level agent.
    agent: Option<Vec<String>>,
    /// Permission modes.
    mode: Option<Vec<String>>,
}

/// The wire form: each field is one string or a list of them. A bare string
/// or list stands for `{ tool = ... }`, the form people write first.
#[derive(Deserialize)]
#[serde(untagged)]
enum Raw {
    Fields {
        #[serde(default)]
        tool: Option<OneOrMany>,
        #[serde(default)]
        agent: Option<OneOrMany>,
        #[serde(default)]
        mode: Option<OneOrMany>,
    },
    Tool(OneOrMany),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::One(one) => vec![one],
            Self::Many(many) => many,
        }
    }
}

impl HookMatch {
    /// A filter from the JSON a config file or a Lua table gives.
    pub fn from_value(value: &Value) -> Result<Self, String> {
        let raw: Raw = serde_json::from_value(value.clone())
            .map_err(|err| format!("a hook match is a string, a list, or a table: {err}"))?;
        let (tool, agent, mode) = match raw {
            Raw::Fields { tool, agent, mode } => (tool, agent, mode),
            Raw::Tool(tool) => (Some(tool), None, None),
        };
        Ok(Self {
            tool: tool
                .map(|names| Self::globs(names.into_vec()))
                .transpose()?,
            agent: agent.map(OneOrMany::into_vec),
            mode: mode.map(OneOrMany::into_vec),
        })
    }

    fn globs(patterns: Vec<String>) -> Result<GlobSet, String> {
        let mut builder = GlobSetBuilder::new();
        for pattern in patterns {
            builder.add(
                Glob::new(&pattern)
                    .map_err(|err| format!("bad tool pattern {pattern:?}: {err}"))?,
            );
        }
        builder
            .build()
            .map_err(|err| format!("bad tool patterns: {err}"))
    }

    pub fn is_empty(&self) -> bool {
        self.tool.is_none() && self.agent.is_none() && self.mode.is_none()
    }

    /// Whether the event context `ctx` passes the filter. A filter on a field
    /// the event does not have, such as `tool` on `session.start`, never
    /// matches.
    pub fn matches(&self, ctx: &Value) -> bool {
        if let Some(tools) = &self.tool
            && !ctx
                .get("tool")
                .and_then(Value::as_str)
                .is_some_and(|tool| tools.is_match(tool))
        {
            return false;
        }
        if let Some(agents) = &self.agent {
            let agent = ctx.get("agent").and_then(Value::as_str).unwrap_or("");
            if !agents.iter().any(|name| name == agent) {
                return false;
            }
        }
        if let Some(modes) = &self.mode {
            let Some(mode) = ctx.get("mode").and_then(Value::as_str) else {
                return false;
            };
            if !modes.iter().any(|name| name == mode) {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn matcher(value: Value) -> HookMatch {
        HookMatch::from_value(&value).expect("a valid match")
    }

    #[test]
    fn an_empty_filter_matches_everything() {
        assert!(matcher(json!({})).matches(&json!({"tool": "shell"})));
        assert!(HookMatch::default().matches(&json!({})));
    }

    #[test]
    fn tool_names_match_exactly_or_by_glob() {
        let filter = matcher(json!({"tool": ["shell", "mcp__github__*"]}));
        assert!(filter.matches(&json!({"tool": "shell"})));
        assert!(filter.matches(&json!({"tool": "mcp__github__create_issue"})));
        assert!(!filter.matches(&json!({"tool": "read_file"})));
        assert!(!filter.matches(&json!({"mode": "regular"})));
    }

    #[test]
    fn a_bare_string_filters_by_tool() {
        let filter = matcher(json!("shell"));
        assert!(filter.matches(&json!({"tool": "shell"})));
        assert!(!filter.matches(&json!({"tool": "grep"})));
    }

    #[test]
    fn an_empty_agent_name_is_the_top_level_agent() {
        let top = matcher(json!({"agent": ""}));
        assert!(top.matches(&json!({"tool": "shell"})));
        assert!(!top.matches(&json!({"tool": "shell", "agent": "explore"})));
        let child = matcher(json!({"agent": ["explore", "planner"]}));
        assert!(child.matches(&json!({"agent": "planner"})));
        assert!(!child.matches(&json!({})));
    }

    #[test]
    fn every_set_field_must_match() {
        let filter = matcher(json!({"tool": "shell", "mode": "regular"}));
        assert!(filter.matches(&json!({"tool": "shell", "mode": "regular"})));
        assert!(!filter.matches(&json!({"tool": "shell", "mode": "plan"})));
    }

    #[test]
    fn a_bad_pattern_is_an_error() {
        assert!(HookMatch::from_value(&json!({"tool": "[unclosed"})).is_err());
        assert!(HookMatch::from_value(&json!(7)).is_err());
    }
}
