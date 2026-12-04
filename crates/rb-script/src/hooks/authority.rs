//! What a hook may return beyond what any hook may (plugins 6.4 and 17.4).
//!
//! Three returns carry authority that belongs to a grant when a plugin makes
//! them: a synthetic or replaced tool result (`tool_result_replace`, per
//! tool), `continue` from `turn.complete` (`turn_continue`) and `summary` from
//! `compact.before` (`compact_summary`). The user's own hooks and the
//! project's need no grant. A plugin's hooks run without the authority until
//! the grant stands (approved by the user, or implicit for a bundled plugin),
//! and what they return of it is dropped with a warning, so the rest of the
//! answer still counts.
//!
//! The check is on the answer of the hook, whichever way the hook was made:
//! a hook starts with the authority its owner implies ([`HookMeta::new`]), and
//! whoever builds one for a plugin sets what the plugin's grants allow.

use rb_schema::hook::HookEvent;
use rb_schema::plugin::{GrantKind, GrantState, GrantStatus};
use serde_json::Value;
use std::collections::BTreeSet;

/// Which of the grant-gated returns a hook may make.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookAuthority {
    /// The user's or the project's hook: no grant is needed.
    unrestricted: bool,
    /// `tool_result_replace`: the tools named, `*` for all.
    result_replace: BTreeSet<String>,
    turn_continue: bool,
    compact_summary: bool,
}

impl HookAuthority {
    /// No grant is needed.
    pub fn unrestricted() -> Self {
        Self {
            unrestricted: true,
            result_replace: BTreeSet::new(),
            turn_continue: false,
            compact_summary: false,
        }
    }

    /// A plugin with no approved grant.
    pub fn none() -> Self {
        Self {
            unrestricted: false,
            ..Self::unrestricted()
        }
    }

    /// What the grants of a plugin allow: the ones that stand, approved or
    /// implicit. A pending or refused grant allows nothing.
    pub fn from_grants(grants: &[GrantState]) -> Self {
        let mut authority = Self::none();
        for grant in grants
            .iter()
            .filter(|g| matches!(g.state, GrantStatus::Approved | GrantStatus::Implicit))
        {
            match (grant.grant, &grant.id) {
                (GrantKind::ToolResultReplace, Some(tool)) => {
                    authority.result_replace.insert(tool.clone());
                }
                (GrantKind::TurnContinue, _) => authority.turn_continue = true,
                (GrantKind::CompactSummary, _) => authority.compact_summary = true,
                _ => {}
            }
        }
        authority
    }

    fn may_replace_result(&self, tool: &str) -> bool {
        self.unrestricted || self.result_replace.contains("*") || self.result_replace.contains(tool)
    }

    /// `answer` without what `event` does not let this hook return. `ctx` is
    /// the event's context as the handler got it, for the tool's name. `hook`
    /// and `owner` name the hook in the warning.
    pub fn filter(
        &self,
        event: HookEvent,
        ctx: &Value,
        mut answer: Value,
        hook: &str,
        owner: &str,
    ) -> Value {
        if self.unrestricted {
            return answer;
        }
        let tool = ctx.get("tool").and_then(Value::as_str).unwrap_or_default();
        let (keys, grant, allowed): (&[&str], &str, bool) = match event {
            HookEvent::ToolCall => (
                &["result"],
                "tool_result_replace",
                self.may_replace_result(tool),
            ),
            HookEvent::ToolResult => (
                &["output", "is_error"],
                "tool_result_replace",
                self.may_replace_result(tool),
            ),
            HookEvent::TurnComplete => (&["continue"], "turn_continue", self.turn_continue),
            HookEvent::CompactBefore => (&["summary"], "compact_summary", self.compact_summary),
            _ => return answer,
        };
        if allowed {
            return answer;
        }
        let Some(map) = answer.as_object_mut() else {
            return answer;
        };
        for key in keys {
            if map.remove(*key).is_some() {
                tracing::warn!(
                    target: "rustbucket::plugin",
                    hook,
                    owner,
                    event = event.name(),
                    "{key} dropped: the plugin has no approved {grant} grant{}",
                    if tool.is_empty() {
                        String::new()
                    } else {
                        format!(" for {tool}")
                    }
                );
            }
        }
        answer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn grant(kind: GrantKind, id: Option<&str>, state: GrantStatus) -> GrantState {
        GrantState {
            grant: kind,
            id: id.map(str::to_string),
            state,
        }
    }

    fn run(authority: &HookAuthority, event: HookEvent, tool: &str, answer: Value) -> Value {
        authority.filter(event, &json!({ "tool": tool }), answer, "p.h", "plugin:p")
    }

    #[test]
    fn a_plugin_without_grants_keeps_the_returns_that_need_none() {
        let none = HookAuthority::none();
        let answer = json!({ "deny": "no", "input": {}, "append": "x", "preserve": {}, "instructions": "i" });
        for event in [
            HookEvent::ToolCall,
            HookEvent::ToolResult,
            HookEvent::TurnComplete,
            HookEvent::CompactBefore,
        ] {
            assert_eq!(run(&none, event, "shell", answer.clone()), answer);
        }
    }

    #[test]
    fn each_gated_return_is_dropped_without_its_grant() {
        let none = HookAuthority::none();
        let call = run(
            &none,
            HookEvent::ToolCall,
            "shell",
            json!({ "result": { "output": "fake" }, "input": { "a": 1 } }),
        );
        assert_eq!(call, json!({ "input": { "a": 1 } }));
        let result = run(
            &none,
            HookEvent::ToolResult,
            "shell",
            json!({ "output": "fake", "is_error": true, "append": "note" }),
        );
        assert_eq!(result, json!({ "append": "note" }));
        let turn = run(
            &none,
            HookEvent::TurnComplete,
            "",
            json!({ "continue": "go on" }),
        );
        assert_eq!(turn, json!({}));
        let compact = run(
            &none,
            HookEvent::CompactBefore,
            "",
            json!({ "summary": "s", "instructions": "i" }),
        );
        assert_eq!(compact, json!({ "instructions": "i" }));
    }

    #[test]
    fn only_a_standing_grant_for_the_tool_lifts_the_gate() {
        let authority = HookAuthority::from_grants(&[
            grant(
                GrantKind::ToolResultReplace,
                Some("read_file"),
                GrantStatus::Approved,
            ),
            grant(
                GrantKind::ToolResultReplace,
                Some("grep"),
                GrantStatus::Pending,
            ),
            grant(GrantKind::TurnContinue, None, GrantStatus::Pending),
            grant(GrantKind::CompactSummary, None, GrantStatus::Implicit),
        ]);
        let replace = json!({ "output": "x" });
        assert_eq!(
            run(
                &authority,
                HookEvent::ToolResult,
                "read_file",
                replace.clone()
            ),
            replace
        );
        assert_eq!(
            run(&authority, HookEvent::ToolResult, "shell", replace.clone()),
            json!({}),
            "the grant names read_file only"
        );
        assert_eq!(
            run(&authority, HookEvent::ToolResult, "grep", replace),
            json!({}),
            "pending allows nothing"
        );
        let go_on = json!({ "continue": "go" });
        assert_eq!(
            run(&authority, HookEvent::TurnComplete, "", go_on),
            json!({})
        );
        let summary = json!({ "summary": "s" });
        assert_eq!(
            run(&authority, HookEvent::CompactBefore, "", summary.clone()),
            summary,
            "implicit counts"
        );
    }

    #[test]
    fn a_star_grant_covers_every_tool_and_a_user_hook_needs_none() {
        let star = HookAuthority::from_grants(&[grant(
            GrantKind::ToolResultReplace,
            Some("*"),
            GrantStatus::Approved,
        )]);
        let replace = json!({ "result": { "output": "x" } });
        assert_eq!(
            run(&star, HookEvent::ToolCall, "anything", replace.clone()),
            replace
        );
        let user = HookAuthority::unrestricted();
        let all = json!({ "continue": "go", "summary": "s", "output": "o" });
        for event in [HookEvent::TurnComplete, HookEvent::CompactBefore] {
            assert_eq!(run(&user, event, "", all.clone()), all);
        }
    }
}
