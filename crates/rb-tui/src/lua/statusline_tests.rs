//! The status line segments and how the default composition lays out.

use super::*;
use rb_schema::status::{ContextStatus, GitChanges, GitHead, GitStatus, StatusSnapshot};
use serde_json::{Value as Json, json};
use unicode_width::UnicodeWidthStr;

fn host() -> UiLuaHost {
    let host = UiLuaHost::new().expect("host");
    host.load_stdlib().expect("stdlib");
    host
}

fn segment(host: &UiLuaHost, id: &str, state: Json) -> SegmentRender {
    host.call_statusline_segment(&format!("statusline.segment.{id}.render"), state)
        .unwrap_or_else(|e| panic!("segment {id}: {e}"))
}

fn text(host: &UiLuaHost, id: &str, state: Json) -> String {
    segment(host, id, state).text
}

// The context, cost, limits and cache segments belong to the usage-status
// plugin, whose specs cover them. The tests below drive them through the
// default line and the client's view of the daemon's status.

// --- scroll ------------------------------------------------------------

#[test]
fn scroll_is_quiet_at_the_live_bottom_and_says_how_far_up_otherwise() {
    let host = host();
    let scroll = |pct: Json| json!({ "transcript": { "scroll_pct": pct } });
    assert_eq!(text(&host, "scroll", scroll(Json::Null)), "");
    assert_eq!(text(&host, "scroll", scroll(json!(0.0))), "");
    assert_eq!(text(&host, "scroll", json!({})), "");
    assert_eq!(text(&host, "scroll", scroll(json!(0.42))), "\u{2191}42%");
    assert_eq!(text(&host, "scroll", scroll(json!(1.0))), "\u{2191}100%");
}

// --- connection and status ---------------------------------------------

fn link(phase: &str) -> Json {
    json!({ "daemon": { "status": "ready", "connection": {
        "phase": phase, "attempt": 3, "max_attempts": 8,
    } } })
}

#[test]
fn connection_is_quiet_while_connected() {
    let host = host();
    assert_eq!(text(&host, "connection", link("connected")), "");
    assert_eq!(text(&host, "connection", json!({})), "");
}

#[test]
fn connection_shows_the_reconnect_attempt() {
    let host = host();
    let seg = segment(&host, "connection", link("reconnecting"));
    assert_eq!(seg.text, "reconnecting 3/8");
    assert_eq!(seg.style.as_deref(), Some("status.warn"));
}

#[test]
fn connection_says_offline_after_giving_up() {
    let host = host();
    let seg = segment(&host, "connection", link("gave_up"));
    assert_eq!(seg.text, "offline");
    assert_eq!(seg.style.as_deref(), Some("status.err"));
}

#[test]
fn a_compatible_build_difference_does_not_occupy_the_status_bar() {
    let host = host();
    let mut state = link("connected");
    state["daemon"]["connection"]["build_mismatch"] =
        json!({ "daemon": "0.1.0+old", "client": "0.1.0+new" });
    assert_eq!(text(&host, "connection", state), "");
}

#[test]
fn the_center_status_stays_quiet_while_the_connection_segment_speaks() {
    let host = host();
    assert_eq!(text(&host, "status", link("reconnecting")), "");
    assert_eq!(text(&host, "status", link("gave_up")), "");
    assert_eq!(text(&host, "status", link("connected")), "");
}

#[test]
fn the_status_does_not_narrate_the_models_own_work() {
    let host = host();
    let streaming = |extra: Json| {
        let mut streaming = json!({ "tools_executing": true });
        for (key, value) in extra.as_object().unwrap() {
            streaming[key] = value.clone();
        }
        json!({
            "daemon": { "status": "ready", "connection": { "phase": "connected" } },
            "transcript": { "streaming": streaming },
        })
    };
    // The transcript's spinner and tool cards show these; the line is quiet.
    assert_eq!(text(&host, "status", streaming(json!({}))), "");
    let live = json!({ "live_output": [{ "tool_use_id": "t", "lines": ["x"] }] });
    assert_eq!(text(&host, "status", streaming(live)), "");
    let tools = json!({ "tool_uses": { "t": { "name": "shell" } }, "waiting": true });
    assert_eq!(text(&host, "status", streaming(tools)), "");
}

#[test]
fn a_status_that_is_an_event_does_not_reach_the_line() {
    let host = host();
    // The last event of the daemon is stale a moment later: the transcript
    // and the notices show it, and the line does not keep it.
    for event in [
        "provider: zai-coding | model: glm-4.7",
        "permission mode: plan",
        "tool ran: read_file",
        "permissions reloaded (mode: plan)",
        "renamed: a title",
        "2 agents",
        "error (see transcript)",
        "tool error (shell): exit 1",
        "ready",
    ] {
        let mut state = link("connected");
        state["daemon"]["status"] = json!(event);
        assert_eq!(text(&host, "status", state), "", "{event}");
    }
}

#[test]
fn a_status_that_is_a_standing_state_shows_in_the_dim_color() {
    let host = host();
    for standing in [
        "cancelling\u{2026}",
        "interrupting\u{2026}",
        "running /compact",
        "compacting conversation\u{2026}",
        "Press Ctrl-C again to exit",
    ] {
        let mut state = link("connected");
        state["daemon"]["status"] = json!(standing);
        let seg = segment(&host, "status", state);
        assert_eq!(seg.text, standing);
        assert_eq!(seg.style.as_deref(), Some("body.dim"), "{standing}");
    }
}

#[test]
fn the_status_says_paused_while_a_card_waits_whatever_the_daemon_said() {
    let host = host();
    let mut state = link("connected");
    state["daemon"]["status"] = json!("running tools");
    state["transcript"] = json!({ "streaming": {
        "tools_executing": true,
        "pending_tools": [{ "tool_use_id": "t1" }],
    } });
    state["approval"] = json!({ "batch": [{ "approval_id": "ap1", "tool_name": "shell" }] });
    let seg = segment(&host, "status", state);
    assert_eq!(seg.text, "paused");
    assert_eq!(seg.style.as_deref(), Some("status.warn"));
}

#[test]
fn the_status_names_the_auto_reviewer_while_it_judges_the_batch() {
    let host = host();
    let state = |reviewing: Json| {
        json!({
            "daemon": { "status": "ready", "connection": { "phase": "connected" } },
            "transcript": {
                "streaming": {
                    "tools_executing": true,
                    "pending_tools": [{ "tool_use_id": "t1" }],
                },
                "reviewing": reviewing,
            },
        })
    };
    assert_eq!(
        text(&host, "status", state(json!(["t1"]))),
        // `reviewing` is a bare list of tool-use ids in the client's view.
        "reviewing"
    );
    assert_eq!(text(&host, "status", state(json!([]))), "");
}

#[test]
fn the_auto_review_segment_names_an_open_circuit_only() {
    let host = host();
    let seg = segment(
        &host,
        "auto_review",
        json!({ "permission": { "current_mode": "auto", "auto_review_blocked": true } }),
    );
    assert_eq!(seg.text, "auto review blocked");
    assert_eq!(seg.style.as_deref(), Some("status.err"));
    assert_eq!(
        text(
            &host,
            "auto_review",
            json!({ "permission": { "current_mode": "auto" } })
        ),
        ""
    );
}

#[test]
fn team_and_pipeline_segments_hide_when_there_is_nothing_to_show() {
    let host = host();
    assert_eq!(text(&host, "team_status", json!({ "teams": {} })), "");
    // A team with no member is not worth a count.
    assert_eq!(
        text(
            &host,
            "team_status",
            json!({ "teams": { "by_id": { "t1": { "member_count": 0 } } } })
        ),
        ""
    );
    let seg = segment(
        &host,
        "team_status",
        json!({ "teams": { "by_id": { "t1": { "member_count": 2 } } } }),
    );
    assert_eq!(seg.text, "teams: 1");
    assert_eq!(seg.style.as_deref(), Some("body.dim"));
    assert_eq!(
        text(&host, "pipeline_status", json!({ "pipelines": {} })),
        ""
    );
    assert_eq!(
        text(
            &host,
            "pipeline_status",
            json!({ "pipelines": { "active_count": 2 } })
        ),
        "pipes: 2"
    );
}

#[test]
fn spawn_activity_names_only_the_background_child() {
    use rb_client::view::{SessionView, reduce};
    use rb_ipc::{ContentBlock, Role, ServerEvent, TranscriptMessage};
    let host = host();
    let mut view = SessionView::default();
    let status = |view: &SessionView| text(&host, "status", serde_json::to_value(view).unwrap());
    reduce(&mut view, ServerEvent::AssistantMessageStart).unwrap();
    assert_eq!(status(&view), "");
    reduce(
        &mut view,
        ServerEvent::AssistantToolUseStart {
            id: "call".into(),
            name: "spawn".into(),
        },
    )
    .unwrap();
    assert_eq!(status(&view), "");
    reduce(
        &mut view,
        ServerEvent::AssistantMessageFinished {
            message: TranscriptMessage::new(
                Role::Assistant,
                vec![ContentBlock::ToolUse {
                    id: "call".into(),
                    name: "spawn".into(),
                    input: json!({}),
                    preview: None,
                }],
            ),
        },
    )
    .unwrap();
    assert_eq!(status(&view), "");
    reduce(
        &mut view,
        ServerEvent::ChildSpawned {
            parent_session_id: "parent".into(),
            child_session_id: "child".into(),
            agent: "explore".into(),
            focus: None,
            parent_tool_use_id: Some("call".into()),
            surface: Default::default(),
        },
    )
    .unwrap();
    assert_eq!(status(&view), "agents: 1");
    reduce(
        &mut view,
        ServerEvent::MessageAdded {
            message: TranscriptMessage::new(
                Role::User,
                vec![ContentBlock::ToolResult {
                    tool_use_id: "call".into(),
                    output: "started".into(),
                    is_error: false,
                    tool_name: None,
                    input: None,
                    display: None,
                    modified_by: vec![],
                    cleared_at: None,
                    images: vec![],
                }],
            ),
        },
    )
    .unwrap();
    assert_eq!(status(&view), "agents: 1");
    reduce(
        &mut view,
        ServerEvent::TurnReady {
            session_id: "parent".into(),
        },
    )
    .unwrap();
    assert_eq!(status(&view), "agents: 1");
    assert!(!view.transcript.streaming.tools_executing);
    for ending in [
        ServerEvent::TurnCancelled {
            session_id: "parent".into(),
        },
        ServerEvent::Error {
            message: "failed".into(),
            code: None,
        },
    ] {
        reduce(&mut view, ServerEvent::AssistantMessageStart).unwrap();
        reduce(&mut view, ending).unwrap();
        assert!(!view.transcript.streaming.waiting);
        assert!(view.transcript.streaming.pending_tools.is_empty());
        assert_eq!(status(&view), "agents: 1");
    }
}

// --- model and permission mode -----------------------------------------

#[test]
fn model_includes_effort_and_the_effort_segment_stays_available() {
    let host = host();
    let state = json!({ "model": { "current": "glm-4.7", "reasoning_effort": "high" } });
    assert_eq!(text(&host, "model", state.clone()), "glm-4.7 (high)");
    assert_eq!(text(&host, "effort", state), "high");
    assert_eq!(
        text(
            &host,
            "effort",
            json!({ "model": { "current": "glm-4.7" } })
        ),
        ""
    );
}

#[test]
fn permission_mode_shows_the_current_mode() {
    let host = host();
    for mode in ["plan", "regular", "auto", "dangerous"] {
        let seg = segment(
            &host,
            "permission_mode",
            json!({ "permission": { "current_mode": mode } }),
        );
        assert_eq!(seg.text, mode);
        assert_eq!(seg.style, Some(format!("ui.statusline.perm.{mode}")));
    }
}

// --- dictation ---------------------------------------------------------

#[test]
fn dictation_is_a_quiet_mark_when_armed_and_idle() {
    let host = host();
    let idle =
        json!({ "dictation": { "enabled": true, "phase": "idle", "engine": "whisper-cpp" } });
    assert_eq!(text(&host, "dictation", idle), "🎙");
    let off = json!({ "dictation": { "enabled": false } });
    assert_eq!(text(&host, "dictation", off), "");
    let rec = json!({ "dictation": { "enabled": true, "phase": "recording", "spinner": "⠋" } });
    assert!(text(&host, "dictation", rec).contains("REC"));
}

// --- the composed line -------------------------------------------------

/// A repository with `files` changed in its work tree.
fn repo(head: GitHead, files: u32) -> GitStatus {
    GitStatus {
        root: "/repo/rustbucket".into(),
        head,
        upstream: None,
        changes: GitChanges {
            unstaged: files,
            paths: files,
            ..GitChanges::default()
        },
        operation: None,
        linked_worktree: false,
        stale: false,
    }
}

fn full_state() -> Json {
    json!({
        "ui": { "mode": "insert" },
        "working_dir": "/repo/rustbucket",
        "provider": { "current": "anthropic" },
        "model": {
            "current": "sonnet",
            "context_window": 200_000,
            "reasoning_effort": "high",
        },
        "permission": { "current_mode": "regular" },
        "status": StatusSnapshot {
            context: ContextStatus::of(84_000, Some(200_000)),
            session_cost: Some(4.5),
            git: Some(repo(GitHead::Branch { name: "main".into() }, 1)),
            ..StatusSnapshot::default()
        },
        "daemon": { "status": "ready", "connection": { "phase": "connected" } },
        "transcript": {},
        "teams": {},
        "pipelines": {},
        "runs": {},
        "diagnostics": {},
    })
}

fn render(host: &UiLuaHost, state: &Json, width: u16) -> RenderNode {
    let state = json_to_lua_value(&host.lua, state).unwrap();
    let rendered: Value = host
        .lua
        .load("local state, width = ...; return rb.ui.statusline.render('default', state, width)")
        .call((state, width))
        .expect("render");
    render_node_from_lua_value(rendered).expect("node")
}

fn line_text(node: &RenderNode) -> String {
    match node {
        RenderNode::Line(line) => line.spans.iter().map(|s| s.text.as_str()).collect(),
        other => panic!("expected one line, got {other:?}"),
    }
}

#[test]
fn the_default_line_shows_every_segment_when_there_is_room() {
    let host = host();
    let line = line_text(&render(&host, &full_state(), 140));
    for want in [
        "sonnet (high) │ rustbucket │ main ●1 │ ctx 84k/200k (42%) │ $4.50",
        "? shortcuts │ regular",
    ] {
        assert!(line.contains(want), "{want:?} missing from {line:?}");
    }
    // Idle says nothing: the status shows only while something happens.
    for gone in ["INSERT", "anthropic", "/repo", "idle"] {
        assert!(!line.contains(gone), "{gone:?} in {line:?}");
    }
}

// Regression: the default composition dropped `limits`, so a ChatGPT
// plan user (whose cost segment is hidden on purpose) lost the only spend
// indicator and its warning colors.
#[test]
fn a_plan_user_keeps_the_quota_in_the_default_line() {
    let host = host();
    let mut state = full_state();
    state["status"]["session_cost"] = json!(0.0);
    state["status"]["rate_limits"] = json!({
        "five_hour": { "percent_left": 12.0 },
        "weekly": { "percent_left": 80.0 },
    });
    let line = line_text(&render(&host, &state, 140));
    assert!(line.contains("5h 12% left · wk 80% left"), "{line:?}");
    assert!(!line.contains('$'), "{line:?}");
    // 88% of the window is used: the warning color. From 95% it is the error.
    assert_eq!(
        segment(&host, "limits", state.clone()).style.as_deref(),
        Some("status.warn")
    );
    state["status"]["rate_limits"]["five_hour"]["percent_left"] = json!(4.0);
    assert_eq!(
        segment(&host, "limits", state).style.as_deref(),
        Some("status.err")
    );
}

#[test]
fn background_work_stays_visible_in_the_default_line() {
    let host = host();
    let mut state = full_state();
    state["teams"] = json!({ "by_id": { "t1": { "member_count": 1 } } });
    state["pipelines"] = json!({ "active_count": 2 });
    let line = line_text(&render(&host, &state, 140));
    assert!(line.contains("teams: 1"), "{line:?}");
    assert!(line.contains("pipes: 2"), "{line:?}");
}

// A user who replaces the statusline panel (a `init.lua` that draws its own
// line) has no way to the default segments through the panel. A line of its
// own had no jobs count at all, and none of the git branch.
// `segment_render` hands the user's line the live segments, so it shows the
// same branch and job count the default does.
#[test]
fn a_replaced_statusline_reuses_the_git_and_jobs_segments() {
    let host = host();
    host.lua
        .load(
            r#"
                rb.ui.panel.replace("statusline", {
                    description = "mine",
                    render = function(ctx)
                        local spans = {}
                        for _, name in ipairs({ "git", "jobs", "nope" }) do
                            local seg = rb.ui.statusline.segment_render(name, ctx.state)
                            spans[#spans + 1] = {
                                text = "[" .. (seg and seg.text or "-") .. "]",
                                style = seg and seg.style,
                            }
                        end
                        return { kind = "line", spans = spans }
                    end,
                })
            "#,
        )
        .exec()
        .expect("replace ok");
    let id = host
        .registries
        .panels
        .lock()
        .unwrap()
        .get("statusline")
        .and_then(|panel| panel.renderer_id.clone())
        .expect("statusline renderer");
    let draw = |state: Json| {
        let node = host
            .call_panel_render(
                &id,
                json!({
                    "panel_id": "statusline",
                    "area": { "width": 80, "height": 1 },
                    "scroll_offset": 0,
                    "mode": "insert",
                    "state": state,
                }),
            )
            .expect("panel render ok");
        line_text(&node)
    };

    // A detached head in a linked worktree: the short commit id, marked.
    let detached = json!({
        "status": StatusSnapshot {
            git: Some(repo(GitHead::Detached { commit: "1bce100".into() }, 1)),
            ..StatusSnapshot::default()
        },
        "jobs": { "items": [], "running_count": 2 },
    });
    assert_eq!(draw(detached), "[@1bce100 ●1][jobs:2][-]");
    // A checkout moves the branch, and the job count drops to nothing.
    let checked_out = json!({
        "status": StatusSnapshot {
            git: Some(repo(GitHead::Branch { name: "review/x".into() }, 0)),
            ..StatusSnapshot::default()
        },
        "jobs": { "items": [], "running_count": 0 },
    });
    assert_eq!(draw(checked_out), "[review/x][-][-]");
}

#[test]
fn the_line_fills_the_width_and_keeps_the_mode_at_the_right_edge() {
    let host = host();
    for width in [140u16, 100, 80, 60, 40] {
        let line = line_text(&render(&host, &full_state(), width));
        assert_eq!(
            UnicodeWidthStr::width(line.as_str()),
            usize::from(width),
            "{line:?}"
        );
        assert!(line.ends_with("regular "), "width {width}: {line:?}");
        assert!(line.starts_with(" sonnet"), "width {width}: {line:?}");
    }
}

// Regression: the status segment (idle, thinking, errors) was dropped
// before any right segment, so it never showed at 100 to 120 columns.
#[test]
fn the_status_stays_visible_at_common_widths_with_a_long_cwd() {
    let host = host();
    let mut state = full_state();
    state["working_dir"] = json!("/home/someone/projects/a-long-workspace-name/deep/inside");
    state["model"]["current"] = json!("claude-sonnet-4-5");
    for width in [100u16, 120] {
        let line = line_text(&render(&host, &state, width));
        assert!(
            line.contains("claude-sonnet-4-5 (high) │ inside"),
            "width {width}: {line:?}"
        );
        assert!(
            line.ends_with("? shortcuts │ regular "),
            "width {width}: {line:?}"
        );
        assert_eq!(
            UnicodeWidthStr::width(line.as_str()),
            usize::from(width),
            "{line:?}"
        );
    }
}

#[test]
fn a_narrow_line_drops_the_hint_before_the_mode_and_the_tail_of_the_left_group() {
    let host = host();
    let wide = line_text(&render(&host, &full_state(), 100));
    assert!(wide.contains("? shortcuts"), "{wide:?}");
    let narrow = line_text(&render(&host, &full_state(), 56));
    assert!(!narrow.contains("? shortcuts"), "{narrow:?}");
    assert!(narrow.ends_with("regular "), "{narrow:?}");
    assert!(narrow.contains("sonnet"), "{narrow:?}");
}

#[test]
fn hidden_segments_leave_no_empty_separators() {
    let host = host();
    let mut state = full_state();
    state["status"]["git"] = json!(null);
    state["status"]["session_cost"] = json!(null);
    let line = line_text(&render(&host, &state, 140));
    assert!(!line.contains("·  ·"), "{line:?}");
    assert!(!line.contains("· ·"), "{line:?}");
    assert!(!line.contains("│  │"), "{line:?}");
    assert!(!line.contains("│ │"), "{line:?}");
    assert!(!line.contains("$"), "{line:?}");
}

#[test]
fn segments_can_be_reordered_or_dropped_from_the_composition() {
    let host = host();
    host.lua
        .load(r#"rb.ui.statusline.patch("default", { left = { "cwd" }, right = { "context", "git" } })"#)
        .exec()
        .unwrap();
    let line = line_text(&render(&host, &full_state(), 120));
    assert!(
        line.find("ctx 84k/200k (42%)").unwrap() < line.find("main ●1").unwrap(),
        "{line:?}"
    );
    assert!(!line.contains("sonnet"), "{line:?}");
    assert!(!line.contains("$4.50"), "{line:?}");
}

// Regression: a patch that named no separator reset the composition's own to
// the built-in default.
#[test]
fn patching_the_segments_keeps_the_separator() {
    let host = host();
    host.lua
        .load(
            r#"
            rb.ui.statusline.register("sep-test", { left = { "model" }, separator = " | " })
            rb.ui.statusline.patch("sep-test", { left = { "model", "permission_mode" } })
            "#,
        )
        .exec()
        .unwrap();
    let state = json_to_lua_value(&host.lua, &full_state()).unwrap();
    let rendered: Value = host
        .lua
        .load("local state = ...; return rb.ui.statusline.render('sep-test', state, 60)")
        .call(state)
        .unwrap();
    let line = line_text(&render_node_from_lua_value(rendered).unwrap());
    assert!(line.contains("sonnet (high) | regular"), "{line:?}");
}

#[test]
fn a_user_segment_joins_the_line() {
    let host = host();
    host.lua
        .load(
            r#"
            rb.ui.statusline.segment("clock", { render = function() return "12:00" end })
            rb.ui.statusline.patch("default", { right = { "clock", "context" } })
            "#,
        )
        .exec()
        .unwrap();
    let line = line_text(&render(&host, &full_state(), 120));
    assert!(line.contains("12:00 │ ctx 84k/200k (42%)"), "{line:?}");
}

#[test]
fn the_offline_line_shows_the_connection_in_place_of_the_status() {
    let host = host();
    let mut state = full_state();
    state["daemon"]["connection"] =
        json!({ "phase": "reconnecting", "attempt": 2, "max_attempts": 8 });
    let line = line_text(&render(&host, &state, 120));
    assert!(line.contains("reconnecting 2/8"), "{line:?}");
    assert!(!line.contains("idle"), "{line:?}");
}

#[test]
fn the_panel_passes_its_width_to_the_line() {
    let host = host();
    let id = {
        let panels = host.registries.panels.lock().unwrap();
        panels
            .get("statusline")
            .unwrap()
            .renderer_id
            .clone()
            .unwrap()
    };
    let node = host
        .call_panel_render(
            &id,
            json!({
                "panel_id": "statusline",
                "area": { "x": 0, "y": 0, "width": 90, "height": 1 },
                "mode": "insert",
                "state": full_state(),
            }),
        )
        .expect("panel render");
    let line = line_text(&node);
    assert_eq!(UnicodeWidthStr::width(line.as_str()), 90, "{line:?}");
}

#[test]
fn without_a_width_the_groups_come_back_as_an_hstack() {
    let host = host();
    let state = json_to_lua_value(&host.lua, &full_state()).unwrap();
    let rendered: Value = host
        .lua
        .load("local state = ...; return rb.ui.statusline.render('default', state)")
        .call(state)
        .unwrap();
    assert!(matches!(
        render_node_from_lua_value(rendered).unwrap(),
        RenderNode::HStack(_)
    ));
}

// --- the status the daemon sends ---------------------------------------

/// The usage segments of a session whose daemon sent `status`, as the line
/// draws them: through the view the terminal keeps from the event.
fn usage_line(status: StatusSnapshot) -> String {
    let host = host();
    host.lua
        .load(
            r#"rb.ui.statusline.register("usage", {
                 right = { "limits", "cost", "context" },
                 separator = " · ",
               })"#,
        )
        .exec()
        .unwrap();
    let mut snapshot = crate::state::TuiSnapshot::default();
    rb_client::view::reduce(
        &mut snapshot.view,
        rb_ipc::ServerEvent::StatusChanged { status },
    )
    .unwrap();
    let state = json_to_lua_value(&host.lua, &snapshot.to_json().unwrap()).unwrap();
    let rendered: Value = host
        .lua
        .load("local state = ...; return rb.ui.statusline.render('usage', state, 80)")
        .call(state)
        .unwrap();
    line_text(&render_node_from_lua_value(rendered).unwrap())
        .trim()
        .to_string()
}

/// Fixture: an Anthropic session whose prompt is mostly read from the cache.
/// The cached tokens fill the window all the same.
#[test]
fn an_anthropic_session_with_cache_tokens_shows_context_and_cost() {
    let status = StatusSnapshot {
        provider: "anthropic".into(),
        model: "claude-sonnet-5".into(),
        context: ContextStatus::of(84_120, Some(200_000)),
        last_usage: Some(rb_schema::status::UsageSplit {
            input: 100,
            cache_read: 79_900,
            cache_write: 4_000,
            output: 120,
        }),
        session_cost: Some(0.84),
        ..StatusSnapshot::default()
    };
    assert_eq!(usage_line(status), "$0.84 · ctx 84.1k/200k (42%)");
}

/// Fixture: a Codex subscription session. A plan has no dollar cost, and the
/// account windows show in its place.
#[test]
fn a_codex_subscription_session_shows_its_windows_and_no_cost() {
    use rb_schema::usage::{SubscriptionUsage, SubscriptionWindow};
    let status = StatusSnapshot {
        provider: "openai-chatgpt".into(),
        model: "gpt-5.4".into(),
        context: ContextStatus::of(27_200, Some(272_000)),
        session_cost: Some(0.0),
        rate_limits: Some(SubscriptionUsage {
            five_hour: Some(SubscriptionWindow {
                percent_left: Some(62.0),
                reset_at_ms: None,
                limit_window_seconds: Some(18_000),
            }),
            weekly: Some(SubscriptionWindow {
                percent_left: Some(80.4),
                reset_at_ms: None,
                limit_window_seconds: Some(604_800),
            }),
        }),
        ..StatusSnapshot::default()
    };
    assert_eq!(
        usage_line(status),
        "5h 62% left · wk 80% left · ctx 27.2k/272k (10%)"
    );
}

/// Fixture: a model the catalog has no window for. The share is unknown, so
/// the segment shows the count alone rather than a made-up number.
#[test]
fn a_model_with_no_known_window_shows_the_count_alone() {
    let status = StatusSnapshot {
        provider: "local".into(),
        model: "tiny".into(),
        context: ContextStatus::of(5_050, None),
        session_cost: None,
        ..StatusSnapshot::default()
    };
    assert_eq!(usage_line(status), "ctx 5k");
}

// --- the surface's options ---------------------------------------------

/// One segment through the surface binding, the way the line draws it: its
/// option overrides, its hook chain and its `ui.statusline.seg.<id>` base
/// group included. `(text, style)`, or `None` when it has nothing to show.
fn rendered_segment(host: &UiLuaHost, id: &str, state: &Json) -> Option<(String, Option<String>)> {
    let state = json_to_lua_value(&host.lua, state).unwrap();
    let out: Value = host
        .lua
        .load("local id, s = ...; return rb.ui.statusline.segment_render(id, s)")
        .call((id, state))
        .expect("segment_render");
    match out {
        Value::Nil => None,
        Value::Table(t) => Some((
            t.get::<String>("text").expect("text"),
            t.get::<Option<String>>("style").expect("style"),
        )),
        other => panic!("expected a segment table, got {other:?}"),
    }
}

#[test]
fn the_mode_chip_takes_its_words_from_the_options() {
    let host = host();
    let typing = json!({ "ui": { "mode": "insert" } });
    assert_eq!(
        rendered_segment(&host, "mode", &typing),
        None,
        "the chip stays hidden while typing by default"
    );
    host.lua
        .load(
            r#"rb.opt.ui.statusline = {
              mode = { show_insert = true, text = { insert = " TYPING " } },
            }"#,
        )
        .eval::<()>()
        .expect("option");
    assert_eq!(
        rendered_segment(&host, "mode", &typing),
        Some((
            " TYPING ".into(),
            Some("ui.statusline.mode.insert+ui.statusline.seg.mode".into())
        )),
        "the option's words, on the segment's base group"
    );
    assert_eq!(
        rendered_segment(&host, "mode", &json!({ "ui": { "mode": "search" } })),
        Some((
            " SEARCH ".into(),
            Some("ui.statusline.mode.search+ui.statusline.seg.mode".into())
        )),
        "a mode the option does not word falls back to its name"
    );
}

#[test]
fn a_segment_render_applies_its_overrides_and_its_base() {
    let host = host();
    host.lua
        .load(
            r#"rb.opt.ui.statusline = {
              segments = { cwd = { prefix = "@", suffix = "/", min_width = 12 } },
            }"#,
        )
        .eval::<()>()
        .expect("option");
    let (text, style) = rendered_segment(&host, "cwd", &json!({ "working_dir": "/me/proj" }))
        .expect("the segment shows");
    assert_eq!(
        text, "@proj/      ",
        "the prefix, the render, the suffix, padded"
    );
    assert_eq!(style.as_deref(), Some("body.dim+ui.statusline.seg.cwd"));
    // `hide` drops it before anything runs, and an unknown id never had one.
    host.lua
        .load(r#"rb.opt.ui.statusline = { segments = { cwd = { hide = true } } }"#)
        .eval::<()>()
        .expect("option");
    assert_eq!(
        rendered_segment(&host, "cwd", &json!({ "working_dir": "/me/proj" })),
        None
    );
    assert_eq!(rendered_segment(&host, "no-such-segment", &json!({})), None);
}
