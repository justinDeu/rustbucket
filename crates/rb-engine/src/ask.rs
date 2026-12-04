//! `ask`: the model's way of putting a structured question to the user.
//!
//! The tool is a thin front over the engine's questions: it raises one
//! question of kind [`QuestionKind::Model`] with the structured questions on
//! `Question::items` and waits for the answer, so everything the question
//! system already does applies — a child agent's question goes to the
//! top-level session's clients, an attach is shown it again, a session whose
//! client set `on_ask`, or that has none attached, is told at once that
//! nobody can answer, and a client that dismisses the card answers with the
//! default (`decline`).
//!
//! The call never needs approval: asking the user is not a side effect. It
//! watches the turn's cancel token, so an interrupted turn takes the
//! question off the screen and the call returns cancelled.
//!
//! The tool ships on by default (`rb.opt.tools.ask.enabled`): the ask card
//! answers the structured questions.

use crate::Engine;
use crate::questions::{Ask, DECLINE, OnAnswer, SUBMIT, WithdrawOnDrop};
use async_trait::async_trait;
use rb_schema::question::{AskItem, AskType, QuestionKind, QuestionOption};
use rb_tools::{
    Concurrency, Tool, ToolCategory, ToolContext, ToolDescriptor, ToolOutput, ToolPermissionSpec,
};
use serde_json::{Value, json};
use std::sync::Arc;

/// What a run with nobody to ask is told, as the ticket's fixed words.
const UNAVAILABLE: &str =
    "No user is available to answer. Decide yourself and state the assumption in your reply.";
/// What the model is told when the user dismissed the card.
const DECLINED: &str =
    "The user declined to answer. Ask in plain text or proceed with stated assumptions.";
/// What the model is told when the turn was interrupted under the call.
const CANCELLED: &str = "The question was withdrawn: the turn was cancelled before the user \
     answered. Ask again in your next reply if it still matters.";
/// What the model is told when the question went away without an answer.
const WITHDRAWN: &str = "The question was withdrawn before it was answered.";

/// Most questions one call may ask, and the bounds of each.
const MAX_QUESTIONS: usize = 4;
const MAX_HEADER: usize = 16;
const MIN_OPTIONS: usize = 2;
const MAX_OPTIONS: usize = 6;

pub(crate) const ASK_TOOL: &str = "ask";

pub(crate) struct AskTool {
    engine: Arc<Engine>,
    descriptor: ToolDescriptor,
}

impl AskTool {
    pub(crate) fn new(engine: Arc<Engine>) -> Self {
        Self {
            engine,
            descriptor: ToolDescriptor {
                name: ASK_TOOL.to_string(),
                description: "Ask the user 1-4 questions for decisions that are theirs: a \
                     preference, or facts no file holds. Never ask what you can look up, \
                     permission to proceed (the approval card asks), or whether a plan is \
                     ready (call exit_plan). Each has a `header` (tab label, max 16 chars), \
                     `question` and `type`: select (one of 2-6 `options`, best first, \
                     `recommended`), multi, confirm or text. `allow_other` defaults true. \
                     Returns `answers` in order. `declined`: card closed, ask in text or \
                     state assumptions. `unavailable`: no one there, decide and state the \
                     assumption."
                    .to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "questions": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "header": { "type": "string" },
                                    "question": { "type": "string" },
                                    "type": {
                                        "type": "string",
                                        "enum": ["select", "multi", "confirm", "text"]
                                    },
                                    "options": {
                                        "type": "array",
                                        "items": {
                                            "type": "object",
                                            "properties": {
                                                "label": { "type": "string" },
                                                "description": { "type": "string" },
                                                "preview": { "type": "string" },
                                                "recommended": { "type": "boolean" }
                                            },
                                            "required": ["label"]
                                        }
                                    },
                                    "allow_other": { "type": "boolean" },
                                    "placeholder": { "type": "string" },
                                    "multiline": { "type": "boolean" }
                                },
                                "required": ["header", "question", "type"]
                            }
                        }
                    },
                    "required": ["questions"]
                }),
                category: ToolCategory::Other,
                permission: ToolPermissionSpec {
                    category: ToolCategory::Other,
                    params: Vec::new(),
                },
                concurrency: Concurrency::Exclusive,
            },
        }
    }
}

/// The call's questions, checked against what the tool takes. The error is
/// the result the model reads, so it says how to fix the input.
fn check_input(input: &Value) -> Result<Vec<AskItem>, String> {
    let Some(Value::Array(questions)) = input.get("questions") else {
        return Err("ask needs a `questions` list of 1 to 4 questions.".to_string());
    };
    if questions.is_empty() || questions.len() > MAX_QUESTIONS {
        return Err(format!(
            "`questions` holds {} items: ask takes 1 to {MAX_QUESTIONS}.",
            questions.len()
        ));
    }
    let items: Vec<AskItem> = serde_json::from_value(Value::Array(questions.clone()))
        .map_err(|error| format!("a question is not well formed: {error}"))?;
    for (at, item) in items.iter().enumerate() {
        let at = at + 1;
        let named = |what: &str| format!("question {at} `{}`: {what}", item.header);
        let header = item.header.chars().count();
        if item.header.trim().is_empty() {
            return Err(format!("question {at}: `header` is empty."));
        }
        if header > MAX_HEADER {
            return Err(format!(
                "question {at}: `header` is {header} characters: at most {MAX_HEADER}."
            ));
        }
        if item.question.trim().is_empty() {
            return Err(named("`question` is empty."));
        }
        let takes_options = matches!(item.kind, AskType::Select | AskType::Multi);
        if takes_options {
            if item.options.len() < MIN_OPTIONS {
                return Err(named(&format!(
                    "a `{}` question needs `options`, {MIN_OPTIONS} to {MAX_OPTIONS} of them.",
                    kind_name(item.kind)
                )));
            }
            if item.options.len() > MAX_OPTIONS {
                return Err(named(&format!(
                    "`options` holds {}: at most {MAX_OPTIONS}.",
                    item.options.len()
                )));
            }
        } else if !item.options.is_empty() {
            return Err(named(&format!(
                "a `{}` question takes no `options`: it is answered {}.",
                kind_name(item.kind),
                answered_with(item.kind)
            )));
        }
        if item
            .options
            .iter()
            .filter(|option| option.recommended)
            .count()
            > 1
        {
            return Err(named("at most one option may be `recommended`."));
        }
        for option in &item.options {
            if option.label.trim().is_empty() {
                return Err(named("an option's `label` is empty."));
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        for option in &item.options {
            if !seen.insert(option.label.as_str()) {
                return Err(named(&format!(
                    "two options have the label {:?}.",
                    option.label
                )));
            }
        }
    }
    Ok(items)
}

fn kind_name(kind: AskType) -> &'static str {
    match kind {
        AskType::Select => "select",
        AskType::Multi => "multi",
        AskType::Confirm => "confirm",
        AskType::Text => "text",
    }
}

fn answered_with(kind: AskType) -> &'static str {
    match kind {
        AskType::Confirm => "yes or no",
        AskType::Text => "with free text",
        AskType::Select | AskType::Multi => "from its options",
    }
}

#[async_trait]
impl Tool for AskTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    fn validate_input(&self, input: &Value) -> Result<(), String> {
        check_input(input).map(|_| ())
    }

    async fn run(&self, input: Value, ctx: &ToolContext) -> ToolOutput {
        let items = match check_input(&input) {
            Ok(items) => items,
            Err(text) => return ToolOutput::error(text),
        };
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let ask = Ask {
            session_id: ctx.session_id.clone(),
            kind: QuestionKind::Model,
            title: "The agent asks for input".to_string(),
            body: String::new(),
            options: vec![
                QuestionOption {
                    submits: true,
                    ..QuestionOption::new(SUBMIT, "Submit")
                },
                QuestionOption::new(DECLINE, "Decline to answer"),
            ],
            default: DECLINE.to_string(),
            source: Some(ctx.agent.clone().unwrap_or_else(|| "main".to_string())),
            fields: Vec::new(),
            url: None,
            items: items.clone(),
            key: None,
            needs_client: true,
            on_answer: OnAnswer::Reply(tx),
        };
        // Nobody to ask is settled here, not by the caller: the call returns
        // at once and never blocks.
        let question = match self.engine.questions.ask(ask) {
            Ok(question) => question,
            Err(_) => {
                return ToolOutput::ok(
                    json!({ "unavailable": true, "message": UNAVAILABLE }).to_string(),
                );
            }
        };
        let mut guard = WithdrawOnDrop {
            questions: self.engine.questions.clone(),
            id: Some(question.id.clone()),
        };
        let answer = match ctx.cancel.as_ref() {
            Some(cancel) => tokio::select! {
                answer = &mut rx => answer,
                () = cancel.cancelled() => {
                    // The card leaves every client's screen with the guard.
                    drop(guard);
                    return ToolOutput::error(CANCELLED);
                }
            },
            None => rx.await,
        };
        guard.id = None;
        match answer {
            Ok(answer) if answer.choice == SUBMIT => answers_result(&items, &answer),
            Ok(_) => ToolOutput::ok(json!({ "declined": true, "message": DECLINED }).to_string()),
            Err(_) => ToolOutput::error(WITHDRAWN),
        }
    }
}

/// The result of an answered call: one entry per question, in order, with
/// the answer the client sent between the item's own `header` and `question`.
fn answers_result(items: &[AskItem], answer: &rb_schema::question::Answer) -> ToolOutput {
    let Some(entries) = answer
        .values
        .as_ref()
        .and_then(|values| values.get("answers"))
        .and_then(Value::as_array)
    else {
        return ToolOutput::error(
            "the answer reached the tool without its `answers` list: ask again",
        );
    };
    let answers: Vec<Value> = items
        .iter()
        .zip(entries)
        .map(|(item, entry)| {
            let mut out = json!({
                "header": item.header,
                "question": item.question,
                "answer": entry.get("answer").cloned().unwrap_or(Value::Null),
            });
            let map = out.as_object_mut().expect("built as an object");
            for field in ["other", "note"] {
                if let Some(value) = entry.get(field).filter(|value| !value.is_null()) {
                    map.insert(field.to_string(), value.clone());
                }
            }
            out
        })
        .collect();
    ToolOutput::ok(json!({ "answers": answers }).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(questions: Value) -> Value {
        json!({ "questions": questions })
    }

    fn select() -> Value {
        json!({
            "header": "Auth",
            "question": "Which authentication method should the CLI use?",
            "type": "select",
            "options": [
                { "label": "OAuth", "recommended": true },
                { "label": "API key" }
            ]
        })
    }

    /// Every shape the input check rejects, with the part of the message
    /// that says how to fix it.
    #[test]
    fn bad_inputs_are_rejected_with_the_reason() {
        let cases: Vec<(Value, &str)> = vec![
            (json!({}), "`questions`"),
            (input(json!([])), "1 to 4"),
            (
                input(json!([
                    { "header": "A", "question": "Q?", "type": "text" },
                    { "header": "B", "question": "Q?", "type": "text" },
                    { "header": "C", "question": "Q?", "type": "text" },
                    { "header": "D", "question": "Q?", "type": "text" },
                    { "header": "E", "question": "Q?", "type": "text" },
                ])),
                "1 to 4",
            ),
            (
                input(json!([{
                    "header": "Auth method choice",
                    "question": "Which?",
                    "type": "confirm"
                }])),
                "at most 16",
            ),
            (
                input(json!([{ "header": "", "question": "Q?", "type": "text" }])),
                "empty",
            ),
            (
                input(json!([{ "header": "A", "question": "  ", "type": "text" }])),
                "empty",
            ),
            (
                input(json!([{
                    "header": "A", "question": "Q?", "type": "dropdown"
                }])),
                "not well formed",
            ),
            (
                input(json!([{
                    "header": "A", "question": "Q?", "type": "select"
                }])),
                "needs `options`",
            ),
            (
                input(json!([{
                    "header": "A", "question": "Q?", "type": "select",
                    "options": [{ "label": "Only one" }]
                }])),
                "needs `options`",
            ),
            (
                input(json!([{
                    "header": "A", "question": "Q?", "type": "multi",
                    "options": [
                        { "label": "a" }, { "label": "b" }, { "label": "c" },
                        { "label": "d" }, { "label": "e" }, { "label": "f" }, { "label": "g" }
                    ]
                }])),
                "at most 6",
            ),
            (
                input(json!([{
                    "header": "A", "question": "Ready?", "type": "confirm",
                    "options": [{ "label": "yes" }, { "label": "no" }]
                }])),
                "takes no `options`",
            ),
            (
                input(json!([{
                    "header": "A", "question": "Name?", "type": "text",
                    "options": [{ "label": "yes" }, { "label": "no" }]
                }])),
                "takes no `options`",
            ),
            (
                input(json!([{
                    "header": "A", "question": "Q?", "type": "select",
                    "options": [
                        { "label": "a", "recommended": true },
                        { "label": "b", "recommended": true }
                    ]
                }])),
                "`recommended`",
            ),
            (
                input(json!([{
                    "header": "A", "question": "Q?", "type": "select",
                    "options": [{ "label": "a" }, { "label": "  " }]
                }])),
                "`label` is empty",
            ),
            (
                input(json!([{
                    "header": "A", "question": "Q?", "type": "select",
                    "options": [{ "label": "same" }, { "label": "same" }]
                }])),
                "two options have the label",
            ),
        ];
        for (input, expected) in cases {
            let err = check_input(&input).expect_err(&format!("rejected: {input}"));
            assert!(err.contains(expected), "{input}: {err}");
        }
    }

    #[test]
    fn good_inputs_parse_with_their_defaults() {
        let items = check_input(&input(json!([select()]))).expect("fits");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, AskType::Select);
        assert_eq!(items[0].options.len(), 2);
        assert!(
            items[0].allow_other,
            "Other is allowed unless said otherwise"
        );
        assert_eq!(items[0].options[0].label, "OAuth");
        assert!(items[0].options[0].recommended);
        let off = check_input(&input(json!([{
            "header": "A", "question": "Q?", "type": "select", "allow_other": false,
            "options": [{ "label": "a" }, { "label": "b" }]
        }])))
        .expect("fits");
        assert!(!off[0].allow_other);
    }
}
