//! `rb.ui.approval`: the approval card as data for a Lua card.
//!
//! [`view`](self) hands the same build the native card draws with — one
//! plain table, versioned by `v` — and [`answer`] maps a Lua table onto the
//! decision the card's own keys send. The card stays the runtime's: what an
//! answer means never reaches Lua, only what it shows.

use super::super::*;
use super::effects::UiEffect;
use super::spec;
use super::statusline::ui_doc;
use crate::runtime::approval_card::{self, ApprovalVmInputs};
use rb_ipc::{ApprovalChoice, ApprovalDecision, ApprovalScope, GrantBreadth};
use rb_lua::doc::bind;

/// The fields `answer` reads, every one of them named by its kind.
const DECISION_KEYS: &[&str] = &[
    "kind", "scope", "breadth", "reason", "comment", "index", "feedback", "args",
];

/// A table of the call's arguments as the JSON the daemon judges: an
/// object, never an array or a scalar. `what` names the value for the
/// message.
fn args_object(what: &str, value: Value) -> Result<serde_json::Value, String> {
    let json = lua_value_to_json_serde(value).map_err(|e| e.to_string())?;
    if !json.is_object() {
        return Err(format!("{what} must be a table of the call's arguments"));
    }
    Ok(json)
}

/// The fields of one `answer` call, parsed off the Lua table once. The
/// decision is built from them against the card that is live when the loop
/// sends it, so an edit that lands in between is part of what was sent and
/// a card that changed under the answer is refused at the send.
#[derive(Debug)]
pub struct AnswerSpec {
    kind: String,
    scope: Option<String>,
    breadth: Option<String>,
    reason: Option<String>,
    comment: Option<String>,
    index: Option<i64>,
    feedback: Option<String>,
    args: Option<serde_json::Value>,
}

/// Parse the `decision` table `answer` was called with: its shape, checked
/// against nothing but itself. Every refusal is a message the caller
/// returns as `nil, err`.
fn parse_answer(decision: &Table) -> Result<AnswerSpec, String> {
    let who = "rb.ui.approval.answer";
    let bad = |e: mlua::Error| e.to_string();
    let string = |field: &str| spec::string(decision, who, field).map_err(bad);
    let kind = string("kind")?
        .filter(|kind| !kind.trim().is_empty())
        .ok_or_else(|| "field 'kind' is required".to_string())?;
    if !matches!(
        kind.as_str(),
        "once" | "session" | "always" | "deny" | "comment" | "choice"
    ) {
        return Err(format!("kind {kind:?} is not an answer"));
    }
    // A field no kind but its own takes.
    for (field, own) in [
        ("scope", "always"),
        ("breadth", "always"),
        ("reason", "deny"),
        ("comment", "comment"),
        ("index", "choice"),
        ("feedback", "choice"),
    ] {
        let present = if field == "index" {
            spec::integer(decision, who, field).map_err(bad)?.is_some()
        } else {
            string(field)?.is_some()
        };
        if present && kind != own {
            return Err(format!("kind {kind:?} takes no {field}"));
        }
    }
    // The call's input as the caller rewrote it, for a call that may be
    // edited. A denial sends none.
    let args = match decision.get::<Value>("args") {
        Ok(Value::Nil) => None,
        Ok(value) => Some(args_object("field 'args'", value)?),
        Err(e) => return Err(bad(e)),
    };
    Ok(AnswerSpec {
        kind,
        scope: string("scope")?,
        breadth: string("breadth")?,
        reason: string("reason")?,
        comment: string("comment")?,
        index: spec::integer(decision, who, "index").map_err(bad)?,
        feedback: string("feedback")?,
        args,
    })
}

/// The decision `answer` sends for the card `inputs` holds: everything the
/// card itself decides, re-judged at every build. `answer` calls this once
/// against the mirror the caller read, and the loop calls it again at the
/// send against the card that is live by then.
pub(crate) fn build_decision(
    inputs: &ApprovalVmInputs,
    id: &str,
    answer: &AnswerSpec,
) -> Result<ApprovalDecision, String> {
    use ApprovalScope::{Once, Project, Session};

    let kind = answer.kind.as_str();
    let Some(item) = inputs.item.as_ref() else {
        return Err("no approval card is up".to_string());
    };
    if item.approval_id != id {
        return Err(format!("no approval card {id:?}"));
    }
    let choices = !item.choices.is_empty();
    let in_choices = || {
        Err::<ApprovalDecision, _>(
            "this card speaks in choices; answer kind \"choice\"".to_string(),
        )
    };
    let args = answer.args.clone();
    if args.is_some() && item.editable.is_none() {
        return Err("this call takes no edited args".to_string());
    }
    // A standing answer describes the call the card shows: a grant over a
    // rewritten call would allow what the view never named. The edit is its
    // own step (`rb.ui.approval.edit`), and what follows it is `once`.
    if matches!(kind, "session" | "always") && args.is_some() {
        return Err(format!(
            "kind {kind:?} takes no args: edit the call first, then answer \
             kind \"once\"; a grant describes the call shown"
        ));
    }
    if kind == "deny" && args.is_some() {
        return Err("kind \"deny\" takes no args".to_string());
    }
    // The rewrite is judged before it is taken, the way the daemon judges
    // it before the call runs: an edit it refuses would strand the card.
    if let Some(args) = &args {
        approval_card::check_edit(item, args)?;
    }
    // The input the answer sends back: the rewrite, or the edit the card
    // already holds.
    let input = args.or_else(|| item.edited.then(|| item.args.clone()));

    match kind {
        "once" => {
            if choices {
                return in_choices();
            }
            Ok(ApprovalDecision {
                approved: true,
                scope: Once,
                reason: None,
                choice: None,
                input,
                grant: None,
                continue_turn: false,
            })
        }
        "session" => {
            if choices {
                return in_choices();
            }
            if !inputs.scope_session {
                return Err("a session answer is not offered for this call".to_string());
            }
            Ok(ApprovalDecision {
                approved: true,
                scope: Session,
                reason: None,
                choice: None,
                input,
                grant: None,
                continue_turn: false,
            })
        }
        // The standing answer of the always line: the scope and breadth the
        // caller names, or what the line shows where `cycle_grant` left it.
        "always" => {
            if choices {
                return in_choices();
            }
            let scope = match answer.scope.as_deref() {
                Some("session") => Session,
                Some("project") => Project,
                Some(other) => {
                    return Err(format!("scope {other:?} is not \"session\" or \"project\""));
                }
                None => inputs.grant.scope,
            };
            let offered = match scope {
                Session => inputs.scope_session,
                Project => inputs.scope_project,
                _ => false,
            };
            if !offered {
                return Err(format!(
                    "{} is not offered for this call",
                    match scope {
                        Session => "a session answer",
                        _ => "a project answer",
                    }
                ));
            }
            let breadth = match answer.breadth.as_deref() {
                Some("exact") => Some(GrantBreadth::Exact),
                Some("prefix") => Some(GrantBreadth::Prefix),
                Some("program") => Some(GrantBreadth::Program),
                Some(other) => {
                    return Err(format!(
                        "breadth {other:?} is not \"exact\", \"prefix\" or \"program\""
                    ));
                }
                None => approval_card::standing_answer(item, &inputs.grant).breadth,
            };
            if let Some(breadth) = breadth
                && !approval_card::offered_breadths(item).contains(&breadth)
            {
                return Err(format!(
                    "breadth {} is not offered",
                    match breadth {
                        GrantBreadth::Exact => "\"exact\"",
                        GrantBreadth::Prefix => "\"prefix\"",
                        GrantBreadth::Program => "\"program\"",
                    }
                ));
            }
            Ok(ApprovalDecision {
                approved: true,
                scope,
                reason: None,
                choice: None,
                input,
                grant: breadth,
                continue_turn: false,
            })
        }
        "deny" => {
            let reason = answer
                .reason
                .as_ref()
                .map(|reason| reason.trim().to_string())
                .filter(|reason| !reason.is_empty());
            Ok(ApprovalDecision {
                approved: false,
                scope: Once,
                continue_turn: reason.is_some(),
                reason,
                choice: None,
                input: None,
                grant: None,
            })
        }
        "comment" => {
            if choices {
                return in_choices();
            }
            let comment = answer
                .comment
                .as_ref()
                .map(|comment| comment.trim().to_string())
                .filter(|comment| !comment.is_empty())
                .ok_or_else(|| "kind \"comment\" needs field 'comment'".to_string())?;
            Ok(ApprovalDecision {
                approved: true,
                scope: Once,
                reason: Some(comment),
                choice: None,
                input,
                grant: None,
                continue_turn: false,
            })
        }
        "choice" => {
            if !choices {
                return Err("this card has no choices; answer kind \"once\"".to_string());
            }
            let index = answer
                .index
                .ok_or_else(|| "kind \"choice\" needs field 'index'".to_string())?;
            if index < 1 || index as usize > item.choices.len() {
                return Err(format!(
                    "index {index} is out of range (1..={})",
                    item.choices.len()
                ));
            }
            let option = &item.choices[index as usize - 1];
            let feedback = answer
                .feedback
                .as_ref()
                .map(|feedback| feedback.trim().to_string())
                .filter(|feedback| !feedback.is_empty());
            Ok(ApprovalDecision {
                approved: true,
                scope: Once,
                reason: feedback.filter(|_| option.choice == ApprovalChoice::PlanKeep),
                choice: Some(option.choice),
                input,
                grant: None,
                continue_turn: false,
            })
        }
        _ => unreachable!("the kind was checked at the parse"),
    }
}

/// Send one answer for the card `id`: parse the `decision` table, refuse
/// it here against the mirror the caller read, and queue the effect. This
/// is `rb.ui.approval.answer`'s whole body, shared with the `card` handle
/// a replaced card answers through — an answer from code waits for no
/// quiet key gap and needs no card drawn on screen.
pub(in crate::lua) fn push_answer(
    regs: &UiRegistries,
    id: &str,
    decision: &Table,
) -> Result<(), String> {
    if id.trim().is_empty() {
        return Err("id is empty".to_string());
    }
    spec::only_keys(decision, "rb.ui.approval.answer", DECISION_KEYS).map_err(|e| e.to_string())?;
    let answer = parse_answer(decision)?;
    let inputs = match regs.approvals.lock() {
        Ok(inputs) => inputs.clone(),
        Err(e) => return Err(lock_err(e).to_string()),
    };
    // Refused here against the mirror the caller read; the build runs
    // again at the send, against the card that is live by then.
    match build_decision(&inputs, id, &answer) {
        Ok(_) => {
            regs.effects.push(UiEffect::ApprovalAnswer {
                id: id.to_string(),
                spec: answer,
            });
            Ok(())
        }
        Err(message) => Err(message),
    }
}

pub(in crate::lua) fn register(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let approval = lua.create_table()?;

    let approvals = registries.approvals.clone();
    bind(
        lua,
        &approval,
        ui_doc(
            "rb.ui.approval.view",
            "fun(): table?",
            "The approval card at the front of the batch, as one plain table, or `nil` when none waits. `v` is the shape's version (1). What the native card draws with: `id`, `session_id`, `batch = { index, count }`, `requester` (the child agent that asked), `tool`, `verb`, `target`, `args`, `cwd`, `inside_workspace`, `reason` (one plain sentence), `mode`, `plan_gate` (the call needs the owner by policy), `preview = { kind = \"diff\"|\"text\", path?, text }`, `transcript_preview` (the transcript above the card shows one), `choices = { { label, description } }`, `editable` (the argument that may be rewritten before approving), `edited`, `expanded`, `served` (an MCP client waits on it, not a turn), `reviewable` (the card on screen drew reviewably), and `grant = { scope, breadth?, breadths, words }` — the standing answer of the always line, `words` being what it allows at `grant.breadth` and `grant.scope`, the same words `answer(kind = \"always\")` sends. Fields that do not apply are absent, not nil.",
        ),
        move |lua, ()| {
            let vm = approvals.lock().map_err(lock_err)?.vm();
            match vm {
                Some(vm) => {
                    let json = serde_json::to_value(&vm)
                        .map_err(|e| spec::error("rb.ui.approval.view", e))?;
                    Ok(json_to_lua_value(lua, &json)?)
                }
                None => Ok(Value::Nil),
            }
        },
    )?;

    let regs = registries.clone();
    bind(
        lua,
        &approval,
        ui_doc(
            "rb.ui.approval.answer",
            "fun(id: string, decision: table): boolean",
            "Answer the card `id` (an `id` of `view`; only the front card can be answered, a stale id is refused). Returns `true`, or `nil` and a message when the answer is refused. `decision.kind` is required: `once` approves this call, `session` allows it for the session, `always` is the standing answer of the always line (`scope = \"session\"|\"project\"` and `breadth = \"exact\"|\"prefix\"|\"program\"`, each defaulting to what the card shows; a breadth the call does not offer is refused), `deny` refuses it (`reason` reaches the model), `comment` approves once with words for the model (`comment`), and `choice` picks an option by 1-based `index` (with `feedback` for the one that plans on). `args` replaces the call's arguments, for a call whose `editable` is set — never with `session` or `always`: a grant describes the call shown, so `edit` it first and answer `once`. An answer from code waits for no quiet key gap and needs no card drawn on screen: a card that draws its own carries that. The send happens when the loop can wait, and the decision is built again against the card that is live by then: a card that changed under the answer is refused at the send and reported.",
        ),
        move |_, (id, decision): (String, Table)| match push_answer(&regs, &id, &decision) {
            Ok(()) => Ok((Some(true), None)),
            Err(message) => Ok((None, Some(message))),
        },
    )?;

    let regs = registries.clone();
    bind(
        lua,
        &approval,
        ui_doc(
            "rb.ui.approval.edit",
            "fun(id: string, args: table): boolean",
            "Rewrite the call before answering it, as the card's own editor does: `args` is the call's whole input with the editable argument (`view().editable` names it) changed — nothing else may differ, and it must stay text. What `view` shows afterwards is the edited call: `edited` is true, and the preview and the grant are gone, for they described the original arguments. The answer that follows is `kind = \"once\"`. Returns `true`, or `nil` and a message when the edit is refused. The edit applies when the loop can wait.",
        ),
        move |_, (id, args): (String, Table)| {
            let refused = |message: String| Ok((None, Some(message)));
            if id.trim().is_empty() {
                return refused("id is empty".to_string());
            }
            let inputs = match regs.approvals.lock() {
                Ok(inputs) => inputs.clone(),
                Err(e) => return refused(lock_err(e).to_string()),
            };
            let Some(item) = inputs.item.as_ref() else {
                return refused("no approval card is up".to_string());
            };
            if item.approval_id != id {
                return refused(format!("no approval card {id:?}"));
            }
            if item.editable.is_none() {
                return refused("this call takes no edited args".to_string());
            }
            let edited = match args_object("args", Value::Table(args)) {
                Ok(edited) => edited,
                Err(message) => return refused(message),
            };
            if let Err(message) = approval_card::check_edit(item, &edited) {
                return refused(message);
            }
            regs.effects
                .push(UiEffect::ApprovalEdit { id, args: edited });
            Ok((Some(true), None))
        },
    )?;

    let effects = registries.effects.clone();
    bind(
        lua,
        &approval,
        ui_doc(
            "rb.ui.approval.expand",
            "fun()",
            "Unfold the card's folded body, as `d` does on the native card. Nothing happens when no card waits or the body is already open; `view().expanded` says which.",
        ),
        move |_, ()| {
            effects.push(UiEffect::ApprovalExpand);
            Ok(())
        },
    )?;

    let effects = registries.effects.clone();
    bind(
        lua,
        &approval,
        ui_doc(
            "rb.ui.approval.cycle_grant",
            "fun()",
            "The always line's next stop, as `tab` does on the native card: breadth first when the call offers a pattern grant, then scope, then around. `view().grant` follows. Nothing happens when the call offers no standing answer.",
        ),
        move |_, ()| {
            effects.push(UiEffect::ApprovalCycleGrant);
            Ok(())
        },
    )?;
    ui.set("approval", approval)?;
    Ok(())
}
