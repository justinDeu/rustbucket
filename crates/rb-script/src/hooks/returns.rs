//! What a hook handler returned, read as a verdict.
//!
//! A Lua handler returns a Lua value and a command hook prints JSON. Both
//! reach this module as a `serde_json::Value`, so one reading serves both and
//! the two cannot drift apart. The shapes are `lua-api.md` section 3.2's
//! "Return" column. A shape no event understands is no answer: the hook
//! changes nothing.

use rb_schema::hook::{
    ApprovalVerdict, CompactDirective, CompactReply, NoteSpec, PromptSubmitResult, SpawnVerdict,
    ToolCheckVerdict, ToolResultPatch, ToolVerdict, TurnEndDirective,
};
use serde_json::Value;

/// A non-empty string field.
fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

/// A key that says yes to a refusal: a reason, or `true` with the reason
/// beside it. `{ deny = "why" }` and `{ deny = true, reason = "why" }` both
/// refuse. A refusal with no reason gets `fallback`.
fn refusal(value: &Value, key: &str, fallback: &str) -> Option<String> {
    match value.get(key)? {
        Value::String(reason) if !reason.is_empty() => Some(reason.clone()),
        Value::Bool(true) | Value::String(_) => {
            Some(text(value, "reason").unwrap_or(fallback).to_string())
        }
        _ => None,
    }
}

pub fn prompt_submit(ret: &Value) -> PromptSubmitResult {
    match refusal(ret, "block", "blocked by a hook") {
        Some(reason) => PromptSubmitResult::Block { reason },
        None => PromptSubmitResult::Pass,
    }
}

pub fn tool_check(ret: &Value) -> ToolCheckVerdict {
    match ret {
        Value::String(word) => match word.to_ascii_lowercase().as_str() {
            "deny" => ToolCheckVerdict::Deny {
                reason: "denied by a hook".to_string(),
            },
            "ask" => ToolCheckVerdict::Ask {
                reason: "a hook asks for approval".to_string(),
            },
            _ => ToolCheckVerdict::Keep,
        },
        Value::Object(_) => {
            if let Some(reason) = refusal(ret, "deny", "denied by a hook") {
                ToolCheckVerdict::Deny { reason }
            } else if let Some(reason) = refusal(ret, "ask", "a hook asks for approval") {
                ToolCheckVerdict::Ask { reason }
            } else {
                ToolCheckVerdict::Keep
            }
        }
        _ => ToolCheckVerdict::Keep,
    }
}

pub fn tool_call(ret: &Value) -> ToolVerdict {
    match ret {
        Value::Object(map) => {
            if let Some(reason) = refusal(ret, "deny", "denied by a hook") {
                return ToolVerdict::Deny { reason };
            }
            if let Some(result) = map.get("result").filter(|result| result.is_object()) {
                return ToolVerdict::Replace {
                    output: result
                        .get("output")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    is_error: result
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
            }
            match map.get("input") {
                Some(input @ Value::Object(_)) => ToolVerdict::Rewrite {
                    input: input.clone(),
                },
                // An empty Lua table has no type: it reads back as an array.
                Some(Value::Array(items)) if items.is_empty() => ToolVerdict::Rewrite {
                    input: Value::Object(serde_json::Map::new()),
                },
                _ => ToolVerdict::Proceed,
            }
        }
        _ => ToolVerdict::Proceed,
    }
}

pub fn tool_result(ret: &Value, owner: &str) -> ToolResultPatch {
    let Value::Object(map) = ret else {
        return ToolResultPatch::default();
    };
    let patch = ToolResultPatch {
        output: map
            .get("output")
            .and_then(Value::as_str)
            .map(str::to_string),
        append: map
            .get("append")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string),
        is_error: map.get("is_error").and_then(Value::as_bool),
        annotation: map
            .get("annotation")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string),
        owners: Vec::new(),
        marks: Vec::new(),
    };
    if patch.is_empty() {
        return patch;
    }
    ToolResultPatch {
        owners: vec![owner.to_string()],
        ..patch
    }
}

/// The notes a `context.inject` handler returned: a list of notes, one note,
/// or `{ notes = [...] }`. Each note is a table with `key` and `text` and the
/// optional fields of a `NoteSpec`. One that does not read as a note is
/// logged and skipped.
pub fn context_inject(ret: &Value) -> Vec<NoteSpec> {
    let items: Vec<&Value> = match ret {
        Value::Array(items) => items.iter().collect(),
        Value::Object(map) => match map.get("notes") {
            Some(Value::Array(items)) => items.iter().collect(),
            Some(_) => Vec::new(),
            None => vec![ret],
        },
        _ => Vec::new(),
    };
    items
        .into_iter()
        .filter_map(|item| match serde_json::from_value::<NoteSpec>(item.clone()) {
            Ok(spec) => Some(spec),
            Err(err) => {
                tracing::warn!(error = %err, "a context.inject hook returned something that is not a note");
                None
            }
        })
        .collect()
}

pub fn agent_spawn(ret: &Value) -> SpawnVerdict {
    match refusal(ret, "deny", "denied by a hook") {
        Some(reason) => SpawnVerdict::Deny { reason },
        None => SpawnVerdict::Proceed,
    }
}

pub fn approval_requested(ret: &Value) -> ApprovalVerdict {
    match refusal(ret, "deny", "denied by a hook") {
        Some(reason) => ApprovalVerdict::Deny { reason },
        None => ApprovalVerdict::Pass,
    }
}

pub fn turn_complete(ret: &Value) -> TurnEndDirective {
    match text(ret, "continue") {
        Some(text) if ret.get("if_idle") == Some(&Value::Bool(true)) => {
            TurnEndDirective::ContinueIfIdle {
                text: text.to_string(),
            }
        }
        Some(text) => TurnEndDirective::Continue {
            text: text.to_string(),
        },
        None => TurnEndDirective::None,
    }
}

pub fn compact_before(ret: &Value) -> CompactReply {
    let directive = if let Some(reason) = refusal(ret, "skip", "skipped by a hook") {
        CompactDirective::Skip { reason }
    } else if let Some(summary) = text(ret, "summary") {
        CompactDirective::Summary(summary.to_string())
    } else if let Some(instructions) = text(ret, "instructions") {
        CompactDirective::Instructions(instructions.to_string())
    } else {
        CompactDirective::Default
    };
    // `preserve` is a table of keys. Anything else under it is no answer.
    let preserve = match ret.get("preserve") {
        Some(Value::Object(keys)) => keys
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        _ => Default::default(),
    };
    CompactReply {
        directive,
        preserve,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_refusal_takes_a_reason_or_true_and_a_reason() {
        assert_eq!(
            agent_spawn(&json!({"deny": "no"})),
            SpawnVerdict::Deny {
                reason: "no".into()
            }
        );
        assert_eq!(
            agent_spawn(&json!({"deny": true, "reason": "why"})),
            SpawnVerdict::Deny {
                reason: "why".into()
            }
        );
        assert_eq!(
            agent_spawn(&json!({"deny": true})),
            SpawnVerdict::Deny {
                reason: "denied by a hook".into()
            }
        );
        assert_eq!(agent_spawn(&json!({"deny": false})), SpawnVerdict::Proceed);
        assert_eq!(agent_spawn(&Value::Null), SpawnVerdict::Proceed);
    }

    #[test]
    fn tool_call_reads_every_shape_and_deny_beats_the_rest() {
        assert_eq!(tool_call(&Value::Null), ToolVerdict::Proceed);
        // The old veto forms are gone: they deny nothing.
        assert_eq!(tool_call(&json!("veto")), ToolVerdict::Proceed);
        assert_eq!(
            tool_call(&json!({"veto": true, "reason": "stop"})),
            ToolVerdict::Proceed
        );
        assert_eq!(
            tool_call(&json!({"input": {"command": "ls"}})),
            ToolVerdict::Rewrite {
                input: json!({"command": "ls"})
            }
        );
        assert_eq!(
            tool_call(&json!({"input": []})),
            ToolVerdict::Rewrite { input: json!({}) }
        );
        assert_eq!(
            tool_call(&json!({"result": {"output": "fake", "is_error": true}})),
            ToolVerdict::Replace {
                output: "fake".into(),
                is_error: true
            }
        );
        assert_eq!(
            tool_call(&json!({"deny": "no", "input": {"a": 1}})),
            ToolVerdict::Deny {
                reason: "no".into()
            }
        );
        assert_eq!(tool_call(&json!({"unrelated": 1})), ToolVerdict::Proceed);
    }

    #[test]
    fn a_check_can_ask_or_deny_and_allow_is_no_value() {
        assert!(matches!(
            tool_check(&json!("deny")),
            ToolCheckVerdict::Deny { .. }
        ));
        assert!(matches!(
            tool_check(&json!("ask")),
            ToolCheckVerdict::Ask { .. }
        ));
        assert_eq!(tool_check(&json!("allow")), ToolCheckVerdict::Keep);
        assert_eq!(
            tool_check(&json!({"ask": "sure?"})),
            ToolCheckVerdict::Ask {
                reason: "sure?".into()
            }
        );
        assert_eq!(tool_check(&json!({"allow": true})), ToolCheckVerdict::Keep);
    }

    #[test]
    fn a_result_patch_names_its_owner_only_when_it_changes_something() {
        let patch = tool_result(&json!({"append": "note", "annotation": "shown"}), "user:1");
        assert_eq!(patch.append.as_deref(), Some("note"));
        assert_eq!(patch.annotation.as_deref(), Some("shown"));
        assert_eq!(patch.owners, ["user:1"]);
        assert!(tool_result(&json!({}), "user:1").owners.is_empty());
        assert!(tool_result(&json!("text"), "user:1").is_empty());
    }

    #[test]
    fn compact_before_prefers_skip_then_summary_then_instructions() {
        assert_eq!(
            compact_before(&json!({"skip": "later", "summary": "s"})).directive,
            CompactDirective::Skip {
                reason: "later".into()
            }
        );
        assert_eq!(
            compact_before(&json!({"summary": "s", "instructions": "i"})).directive,
            CompactDirective::Summary("s".into())
        );
        assert_eq!(
            compact_before(&json!({"instructions": "i"})).directive,
            CompactDirective::Instructions("i".into())
        );
        assert_eq!(compact_before(&json!({})), CompactReply::default());
    }

    #[test]
    fn compact_before_reads_preserve_beside_any_directive() {
        let reply = compact_before(&json!({
            "instructions": "i",
            "preserve": { "todo": { "open": 2 }, "plan": "plan.md" }
        }));
        assert_eq!(reply.directive, CompactDirective::Instructions("i".into()));
        assert_eq!(
            serde_json::to_value(&reply.preserve).unwrap(),
            json!({ "plan": "plan.md", "todo": { "open": 2 } })
        );
        // Not a table of keys: no answer.
        assert!(
            compact_before(&json!({ "preserve": ["a"] }))
                .preserve
                .is_empty()
        );
        assert!(
            compact_before(&json!({ "preserve": "a" }))
                .preserve
                .is_empty()
        );
    }

    #[test]
    fn continue_needs_text() {
        assert_eq!(
            turn_complete(&json!({"continue": "go on", "if_idle": true})),
            TurnEndDirective::ContinueIfIdle {
                text: "go on".into()
            }
        );
        assert_eq!(
            turn_complete(&json!({"if_idle": true})),
            TurnEndDirective::None
        );
        assert_eq!(
            turn_complete(&json!({"continue": "go on"})),
            TurnEndDirective::Continue {
                text: "go on".into()
            }
        );
        assert_eq!(
            turn_complete(&json!({"continue": ""})),
            TurnEndDirective::None
        );
        assert_eq!(
            turn_complete(&json!({"block": "x"})),
            TurnEndDirective::None
        );
    }

    #[test]
    fn a_block_refuses_a_prompt() {
        assert_eq!(
            prompt_submit(&json!({"block": "not now"})),
            PromptSubmitResult::Block {
                reason: "not now".into()
            }
        );
        assert_eq!(prompt_submit(&Value::Null), PromptSubmitResult::Pass);
    }

    #[test]
    fn approval_hooks_can_only_deny() {
        assert_eq!(
            approval_requested(&json!({"deny": "no"})),
            ApprovalVerdict::Deny {
                reason: "no".into()
            }
        );
        assert_eq!(
            approval_requested(&json!({"approve": true})),
            ApprovalVerdict::Pass
        );
    }
}
