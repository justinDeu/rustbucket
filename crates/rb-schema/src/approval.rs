//! Approvals: what a client decides about a held tool call, and what the
//! daemon shows while it waits.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Scope chosen by the user when approving a tool call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalScope {
    /// Approve this one invocation only (existing behavior).
    #[default]
    Once,
    /// Allow this tool/command for the rest of the session.
    Session,
    /// Allow this tool/command in this project: kept in `state.json` under
    /// the project's entry. There is no answer that allows everywhere:
    /// that is a rule the user writes in `init.lua`.
    Project,
}

/// How every message about a call that needed an approval nobody could give
/// begins. A headless run, a child agent and the daemon all say it this way.
pub const NO_APPROVER_PREFIX: &str =
    "Tool call denied: it needs approval and no one is present to give it.";

/// The tool result for a call that needed approval in a session that has no
/// one to ask. It tells the model not to retry the call as it stands.
/// `policy_reason` is why the gate asked, when it said.
pub fn no_approver_message(policy_reason: Option<&str>) -> String {
    let mut message = format!(
        "{NO_APPROVER_PREFIX} It did not run. Do not retry the same call. Use a call the \
         current permission mode allows, or say what needs approval."
    );
    if let Some(reason) = policy_reason
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
    {
        message.push_str(&format!(" Policy reason: {reason}"));
    }
    message
}

/// The tool result of a checkpoint's ask under `--on-ask allow`: the flag
/// answers asks the user chose to let run, and a checkpoint asks the user
/// every time.
pub fn checkpoint_refusal(checkpoint: &str, reason: Option<&str>) -> String {
    let mut text = format!(
        "Tool call denied: {checkpoint} is a checkpoint, which asks the user every time, and \
         --on-ask allow does not answer it. It did not run."
    );
    if let Some(reason) = reason.map(str::trim).filter(|r| !r.is_empty()) {
        text.push_str(&format!(" Policy reason: {reason}"));
    }
    text
}

/// A single approval decision from the user.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalDecision {
    pub approved: bool,
    #[serde(default)]
    pub scope: ApprovalScope,
    /// The user's own words about the call. On a denial the daemon puts
    /// them in the denied call's tool result so the model can adapt. On an
    /// approval they reach the model as a steer: a user message right after
    /// the results of the batch the approval let run. Absent from clients
    /// that predate the field, and from the wire when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The option the user picked, for an item that offered
    /// [`BatchApprovalItem::choices`]. Absent for a plain answer. An
    /// approval of an item with choices and no `choice` takes the item's
    /// first one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<ApprovalChoice>,
    /// The call's input as the user edited it, in full, for an item that
    /// named an [`BatchApprovalItem::editable`] argument. Only that argument
    /// may differ from what the model sent. The call runs with this input
    /// and the model is told the user changed it. Ignored on a denial.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<serde_json::Value>,
    /// How broad a standing allow ("this session" / "this project") the
    /// answer makes. Absent takes the grant the card offered: the pattern
    /// ([`ApprovalToolGrant::CommandPrefix`]) when the arity table can vouch
    /// for the command, the exact line otherwise. Read only on an approval
    /// whose scope is wider than once, and only for a call whose grant is a
    /// command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<GrantBreadth>,
    /// On a denial: the user wrote `reason` for the model to act on, so the
    /// turn goes on and the model's next request reads it as the call's
    /// result. Without it a denial ends the turn, which is what a client that
    /// answers for no one wants (a headless run, an interrupt). It takes
    /// effect only with a `reason`. Ignored on an approval.
    #[serde(default, skip_serializing_if = "is_false")]
    pub continue_turn: bool,
}

/// How broad the standing allow an approval makes is. Ordered narrowest
/// first; [`ApprovalDecision::grant`] names the one the user chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantBreadth {
    /// Only the exact invocation the card showed.
    Exact,
    /// The program plus its subcommand words, as the arity table read them,
    /// with any further arguments. See `rb_tools::permissions::arity`.
    Prefix,
    /// Every plain command that starts with the program.
    Program,
}

impl ApprovalDecision {
    pub fn approve_once() -> Self {
        Self {
            approved: true,
            scope: ApprovalScope::Once,
            reason: None,
            choice: None,
            input: None,
            grant: None,
            continue_turn: false,
        }
    }

    pub fn deny() -> Self {
        Self {
            approved: false,
            scope: ApprovalScope::Once,
            reason: None,
            choice: None,
            input: None,
            grant: None,
            continue_turn: false,
        }
    }

    /// An approval that picks `choice` of the item's options.
    pub fn choose(choice: ApprovalChoice) -> Self {
        Self {
            choice: Some(choice),
            ..Self::approve_once()
        }
    }

    /// Whether this answer is a denial the turn goes on after: the user
    /// wrote a reason for the model and asked for [`Self::continue_turn`].
    pub fn continues_turn(&self) -> bool {
        !self.approved
            && self.continue_turn
            && self.reason.as_deref().is_some_and(|r| !r.trim().is_empty())
    }

    /// A denial that tells the model why. The turn still ends.
    pub fn deny_with_reason(reason: impl Into<String>) -> Self {
        Self {
            reason: Some(reason.into()),
            ..Self::deny()
        }
    }

    /// A denial in the user's own words: the model reads them as the call's
    /// result and the turn goes on.
    pub fn deny_and_continue(reason: impl Into<String>) -> Self {
        Self {
            continue_turn: true,
            ..Self::deny_with_reason(reason)
        }
    }
}

/// What an approval of a plan offers beyond yes and no. The daemon lists the
/// options an item offers in [`BatchApprovalItem::choices`], and the client
/// answers with one in [`ApprovalDecision::choice`].
///
/// Every choice is an answer that lets the call run, so the turn goes on.
/// A plain denial still ends it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalChoice {
    /// Approve the plan and switch to the `regular` mode.
    PlanRegular,
    /// Approve the plan and switch to the `auto` mode.
    PlanAuto,
    /// Approve the plan, leave plan mode, and continue in a fresh session
    /// whose first message is the plan. The session that planned ends.
    PlanFresh,
    /// Do not approve the plan yet. The decision's `reason` is the user's
    /// feedback, which the model reads as the call's result. The session
    /// stays in plan mode.
    PlanKeep,
}

/// One option of an approval card: what it does and the words it carries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalChoiceOption {
    pub choice: ApprovalChoice,
    pub label: String,
}

/// A complete, read-only proposed change, correlated to the exact pending call.
/// Clients must discard it when editing the arguments; it is not an execution result.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApprovalPreview {
    pub tool_use_id: String,
    pub args: serde_json::Value,
    /// File-tool marker diff, with all hunks (not the transcript's capped rendering).
    pub text: String,
    /// Digest of the file revision used to prepare an edit, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

/// Newly granted access for the displayed arguments, not access already allowed.
/// Once approves only this invocation. Session/project apply these standing
/// grants; project requests project storage, not a guarantee storage succeeded.
/// Clients must discard this preview when editing arguments.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalGrants {
    pub tool: Option<ApprovalToolGrant>,
    pub directories: Vec<ApprovalDirectoryGrant>,
    pub standing_scopes: Vec<ApprovalScope>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApprovalToolGrant {
    ExactCommand {
        tool: String,
        command: String,
    },
    /// Every plain command that starts with `program` and its `args` words,
    /// with any further arguments and no pipes, redirects or subshells. The
    /// arity table (`rb_tools::permissions::arity`) reads the words, so a
    /// subcommand is granted whole: `cargo nextest run -p a` offers
    /// `cargo nextest`. [`ExactCommand`] covers what the table cannot vouch
    /// for: command lists and lines with expansions.
    CommandPrefix {
        tool: String,
        program: String,
        args: Vec<String>,
    },
    Host {
        tool: String,
        host: String,
    },
    WriteDirectory {
        tool: String,
        directory: PathBuf,
    },
    WholeTool {
        tool: String,
    },
}

/// A root usable by other file tools too, not only the requesting tool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalDirectoryGrant {
    pub directory: PathBuf,
    pub access: ApprovalDirectoryAccess,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDirectoryAccess {
    Read,
    ReadWrite,
}

/// A single item within a batch approval request.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchApprovalItem {
    /// The exact call behind this decision, even without an edit preview.
    /// Reply with `approval_id`. Never guess the call from matching arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    /// Authoritative only for `args`; absent on older daemons and plan cards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grants: Option<ApprovalGrants>,
    /// Actual working directory of the requesting child, not the display session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub approval_id: String,
    pub tool_name: String,
    pub args: serde_json::Value,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub matched_rules: Vec<String>,
    /// Whether the correlated `tool_use` block carries a rendered
    /// preview (e.g. the `edit_file` unified diff) in the transcript
    /// above the prompt. When false, the tool produced no preview
    /// (read-cache gate failed, file changed, lock contended) so the
    /// approval card must not claim a diff is on screen — approving
    /// would apply the edit unseen. Defaults to false so older payloads
    /// deserialize without the flag.
    #[serde(default)]
    pub has_preview: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<ApprovalPreview>,
    /// The options the card offers instead of approve once, session and
    /// always, first one the default. Empty for an ordinary call. Absent
    /// from the wire when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<ApprovalChoiceOption>,
    /// The name of the one argument the user may edit before approving, such
    /// as a shell `command`. A client that can open an editor offers it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editable: Option<String>,
    /// The approval belongs to an independent call (an MCP client or a child
    /// agent), not to a turn the display session paused. A client keeps it beside the turn's
    /// batch, because a turn's `BatchApprovalRequested` replaces the batch
    /// of the turn and an item that is served only adds itself. Absent from
    /// the wire when false.
    #[serde(default, skip_serializing_if = "is_false")]
    pub served: bool,
    /// What the auto reviewer made of the call, when the call reached the
    /// card through auto review: the data a card renders, where `reason`
    /// carries the same as text for logs and other clients. Absent from the
    /// wire when the call was never up for review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_review: Option<AutoReviewSummary>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// The auto reviewer's part in a call that asks the owner, as data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoReviewSummary {
    pub outcome: AutoReviewOutcome,
    /// The review's reason code, as the audit records it (`uncertain`,
    /// `timed_out`, `rate_limited`, `explicit_checkpoint`, …).
    pub cause: String,
    /// What the cause means, in words the harness made, with what it knows
    /// of it (the deadline, an HTTP status, the circuit's next retry). Never
    /// provider text.
    pub cause_text: String,
    /// The reviewer's own sentence, sanitized and bounded. Absent when the
    /// reviewer was not asked or gave none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
    /// The typed cause of each failed attempt, in order, as short labels
    /// (`timeout`, `HTTP 429`, `invalid reply`). Empty when the first
    /// attempt answered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<String>,
    /// Why the permission policy asked about the call before any review:
    /// a checkpoint's or a rule's reason ("path is outside the workspace").
    /// The card shows it beside the review, since the review's words never
    /// say it. Absent when the policy gave none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_reason: Option<String>,
    pub provider: String,
    pub model: String,
    pub elapsed_ms: u64,
}

/// How an auto review ended for a call that reached the owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoReviewOutcome {
    Allowed,
    Denied,
    Deferred,
    Unavailable,
    Skipped,
    /// The review ran but the permission checkpoint changed under it, so its
    /// verdict does not apply.
    Discarded,
}

impl AutoReviewOutcome {
    pub fn label(self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::Denied => "denied",
            Self::Deferred => "deferred",
            Self::Unavailable => "unavailable",
            Self::Skipped => "skipped",
            Self::Discarded => "discarded",
        }
    }
}

/// A tool held pending batch approval (pre-approved via Allow rule,
/// waiting for the batch decision before execution).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HeldToolInfo {
    pub tool_use_id: String,
    pub tool_name: String,
    pub args: serde_json::Value,
}

/// What a tool call wants to do with a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PathAccess {
    Read,
    Write,
}

impl PathAccess {
    pub fn as_str(self) -> &'static str {
        match self {
            PathAccess::Read => "read",
            PathAccess::Write => "write",
        }
    }

    /// The access a `PermissionParamSpec::Path` names. Anything but `read`
    /// counts as a write, so a spelling mistake asks more, not less.
    pub fn from_spec(access: &str) -> Self {
        match access {
            "read" => PathAccess::Read,
            _ => PathAccess::Write,
        }
    }
}

/// A path of a tool call that is outside every root that allows the access.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeNeed {
    /// The directory approval would cover: the path itself when it is a
    /// directory, its parent otherwise.
    pub dir: PathBuf,
    pub access: PathAccess,
    /// The path as the model wrote it.
    pub path: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_denial_with_words_that_asks_to_continue_continues() {
        let words = |approved, continue_turn, reason: Option<&str>| ApprovalDecision {
            approved,
            continue_turn,
            reason: reason.map(str::to_string),
            ..ApprovalDecision::deny()
        };
        let rows = [
            (words(false, true, Some("use staging")), true),
            (words(false, true, Some("  ")), false),
            (words(false, true, None), false),
            (words(false, false, Some("use staging")), false),
            (words(true, true, Some("use staging")), false),
        ];
        for (decision, continues) in rows {
            assert_eq!(decision.continues_turn(), continues, "{decision:?}");
        }
        assert!(ApprovalDecision::deny_and_continue("x").continues_turn());
        assert!(!ApprovalDecision::deny_with_reason("x").continues_turn());
    }

    #[test]
    fn continue_turn_is_absent_from_the_wire_unless_set() {
        let old: ApprovalDecision =
            serde_json::from_value(serde_json::json!({ "approved": false })).unwrap();
        assert!(!old.continue_turn);
        let wire = serde_json::to_value(ApprovalDecision::deny()).unwrap();
        assert!(wire.get("continue_turn").is_none());
        let wire = serde_json::to_value(ApprovalDecision::deny_and_continue("x")).unwrap();
        assert_eq!(wire["continue_turn"], true);
    }

    #[test]
    fn approval_grants_are_optional_and_round_trip() {
        let mut item: BatchApprovalItem = serde_json::from_value(serde_json::json!({
            "approval_id": "a", "tool_name": "shell", "args": {}
        }))
        .unwrap();
        assert!(item.grants.is_none());
        assert!(serde_json::to_value(&item).unwrap().get("grants").is_none());
        item.grants = Some(ApprovalGrants {
            tool: Some(ApprovalToolGrant::ExactCommand {
                tool: "shell".into(),
                command: "echo hi".into(),
            }),
            directories: vec![],
            standing_scopes: vec![ApprovalScope::Session, ApprovalScope::Project],
        });
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(json["grants"]["tool"]["kind"], "exact_command");
        let back: BatchApprovalItem = serde_json::from_value(json).unwrap();
        assert_eq!(back.grants, item.grants);
    }

    #[test]
    fn approval_decision_with_project_scope() {
        let json = r#"{"approved": true, "scope": "project"}"#;
        let dec: ApprovalDecision = serde_json::from_str(json).unwrap();
        assert!(dec.approved);
        assert_eq!(dec.scope, ApprovalScope::Project);
        // The old spelling is gone: an answer for good everywhere does not
        // exist, and nothing reads "persist" as one for the project.
        let old = r#"{"approved": true, "scope": "persist"}"#;
        assert!(serde_json::from_str::<ApprovalDecision>(old).is_err());
    }

    #[test]
    fn approval_decision_reason_defaults_to_none_and_stays_off_the_wire() {
        // A client that predates the field sends no reason.
        let dec: ApprovalDecision = serde_json::from_str(r#"{"approved": false}"#).unwrap();
        assert_eq!(dec, ApprovalDecision::deny());
        assert_eq!(dec.reason, None);
        // And a decision without one serializes exactly as it did before.
        let json = serde_json::to_string(&ApprovalDecision::deny()).unwrap();
        assert_eq!(json, r#"{"approved":false,"scope":"once"}"#);
    }

    #[test]
    fn approval_decision_grant_defaults_to_none_and_round_trips() {
        // A client that predates pattern grants sends no breadth, and the
        // daemon takes the grant the card offered.
        let dec: ApprovalDecision =
            serde_json::from_str(r#"{"approved": true, "scope": "session"}"#).unwrap();
        assert_eq!(dec.grant, None);
        let narrowed = ApprovalDecision {
            grant: Some(GrantBreadth::Exact),
            ..dec.clone()
        };
        assert_eq!(
            serde_json::to_value(&narrowed).unwrap()["grant"],
            serde_json::json!("exact")
        );
        let widened = ApprovalDecision {
            grant: Some(GrantBreadth::Program),
            ..dec
        };
        assert_eq!(
            serde_json::to_value(&widened).unwrap()["grant"],
            serde_json::json!("program")
        );
        for breadth in [
            GrantBreadth::Exact,
            GrantBreadth::Prefix,
            GrantBreadth::Program,
        ] {
            let json = serde_json::to_string(&breadth).unwrap();
            assert_eq!(
                serde_json::from_str::<GrantBreadth>(&json).unwrap(),
                breadth
            );
        }
        // A spelling the enum does not have is a load error, not a guess.
        assert!(serde_json::from_str::<GrantBreadth>(r#""always""#).is_err());
    }

    #[test]
    fn command_prefix_grant_round_trips() {
        let item = BatchApprovalItem {
            tool_use_id: None,
            grants: Some(ApprovalGrants {
                tool: Some(ApprovalToolGrant::CommandPrefix {
                    tool: "shell".into(),
                    program: "cargo".into(),
                    args: vec!["nextest".into()],
                }),
                directories: vec![],
                standing_scopes: vec![ApprovalScope::Session],
            }),
            approval_id: "a".into(),
            tool_name: "shell".into(),
            args: serde_json::json!({ "command": "cargo nextest run -p rb-tools" }),
            cwd: None,
            reason: String::new(),
            mode: String::new(),
            matched_rules: Vec::new(),
            has_preview: false,
            preview: None,
            choices: Vec::new(),
            editable: None,
            served: false,
            auto_review: None,
        };
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(
            json["grants"]["tool"],
            serde_json::json!({
                "kind": "command_prefix",
                "tool": "shell",
                "program": "cargo",
                "args": ["nextest"],
            })
        );
        let back: BatchApprovalItem = serde_json::from_value(json).unwrap();
        assert_eq!(back.grants, item.grants);
    }
}
