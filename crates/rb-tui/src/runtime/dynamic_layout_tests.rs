use super::*;

fn configure(runtime: &TuiRuntime, measure: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.lua");
    std::fs::write(
        &path,
        format!(
            r#"
        rb.ui.panel.replace("footer", {{ render = function(ctx)
            return {{ kind = "text", text = "permissions\n界界界界界界界界\nactive\noverflow" }}
        end }})
        rb.ui.layout.replace("dynamic", {{ root = {{ direction = "vertical", children = {{
            {{ panel = "transcript", grow = 1 }},
            {{ panel = "footer", height = 3, measure = [==[{measure}]==] }},
            {{ panel = "input", height = 3 }},
        }} }} }})
        rb.ui.layout.activate("dynamic")
    "#
        ),
    )
    .unwrap();
    runtime.lua.run_test_file(&path).unwrap();
}

fn configure_fit(runtime: &TuiRuntime, extra: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.lua");
    std::fs::write(
        &path,
        format!(
            r#"
        {extra}
        rb.ui.layout.replace("fit", {{ root = {{ direction = "vertical", children = {{
            {{ panel = "transcript", grow = 1, fit_content = true }},
            {{ panel = "input", height = 3 }},
        }} }} }})
        rb.ui.layout.activate("fit")
    "#
        ),
    )
    .unwrap();
    runtime.lua.run_test_file(&path).unwrap();
}

#[tokio::test]
async fn fit_content_uses_current_rows_for_welcome_queue_stream_resize_and_shrink() {
    use rb_ipc::TranscriptMessage;
    let (_dir, mut runtime, _rx) = make_runtime().await;
    configure_fit(&runtime, "");
    draw(&mut runtime, 80, 40);
    let welcome = runtime.render_cache.areas["transcript"];
    assert!(welcome.height > 3 && welcome.height < 37);
    assert_eq!(
        runtime.surface.panel_state["transcript"]["total_rows"],
        welcome.height
    );
    runtime.snapshot.transcript.messages = vec![TranscriptMessage::assistant_text("short")];
    for (text, width) in [
        (String::new(), 80),
        ("live 日本語".into(), 20),
        ("long ".repeat(200), 20),
        (String::new(), 80),
    ] {
        runtime.snapshot.transcript.streaming.text = text;
        draw(&mut runtime, width, 40);
        let rect = runtime.render_cache.areas["transcript"];
        let rows = runtime.surface.panel_state["transcript"]["total_rows"]
            .as_u64()
            .unwrap();
        assert_eq!(rect.height as u64, rows.min(37));
        assert_eq!(runtime.render_cache.areas["input"].y, rect.bottom());
    }
    runtime.surface.deferred_commands.push("/help".into());
    draw(&mut runtime, 80, 40);
    let rect = runtime.render_cache.areas["transcript"];
    assert!(rect.height < 15, "queue filler is not intrinsic content");
    assert_eq!(
        runtime.surface.panel_state["transcript"]["total_rows"],
        rect.height
    );
    assert_eq!(runtime.render_cache.areas["input"].y, rect.bottom());
}

#[tokio::test]
async fn fit_content_approval_first_frame_resize_and_expanded_priority() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    configure_fit(&runtime, "");
    runtime.snapshot.transcript.messages = vec![rb_ipc::TranscriptMessage::assistant_text("short")];
    runtime.surface.mode = "approval".into();
    runtime
        .snapshot
        .approval
        .batch
        .push(crate::state::ApprovalRequestView {
            approval_id: "fit-approval".into(),
            tool_name: "shell".into(),
            args: serde_json::json!({"cmd": "echo REVIEW"}),
            ..Default::default()
        });
    for (width, height, long, expanded) in [
        (80, 30, false, false),
        (40, 25, true, false),
        (60, 35, false, false),
        (80, 30, false, true),
    ] {
        runtime.snapshot.transcript.messages =
            vec![rb_ipc::TranscriptMessage::assistant_text(if long {
                "long ".repeat(1000)
            } else {
                "short".into()
            })];
        runtime.surface.approval_expanded = expanded;
        draw(&mut runtime, width, height);
        let input = runtime.render_cache.areas["input"];
        let transcript = runtime.render_cache.areas["transcript"];
        assert_eq!(input.y, transcript.bottom());
        if long || expanded {
            assert_eq!(input.bottom(), height);
        } else {
            assert!(input.bottom() < height);
            assert_eq!(
                runtime.surface.panel_state["transcript"]["total_rows"],
                transcript.height
            );
        }
        assert!(input.height >= 5);
        assert!(
            runtime.render_cache.areas["transcript"]
                .intersection(input)
                .is_empty()
        );
    }
}

#[tokio::test]
async fn fit_content_approval_prepares_once_and_failure_keeps_reservation() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "approval".into();
    runtime
        .snapshot
        .approval
        .batch
        .push(crate::state::ApprovalRequestView {
            approval_id: "fit-approval".into(),
            tool_name: "shell".into(),
            args: serde_json::json!({"cmd": "echo REVIEW"}),
            ..Default::default()
        });
    configure_fit(
        &runtime,
        r#"
        local preparations, renders = 0, 0
        rb.ui.panel.replace("transcript", {
            prepare = function(ctx)
                preparations = preparations + 1
                assert(ctx.area.height == 0)
                if ctx.area.width == 50 then error("failed resize") end
                return 2, function(final)
                    renders = renders + 1
                    assert(preparations == renders)
                    assert(final.area.height == 2)
                    rb.ui.state.set_panel("transcript", {count = renders})
                    return {kind = "text", text = "prepared"}
                end
            end,
            render = function() return {kind = "text", text = "fallback"} end,
        })
    "#,
    );
    for (count, width) in [(1, 80), (2, 40)] {
        let buffer = draw(&mut runtime, width, 30);
        assert_eq!(runtime.render_cache.areas["input"].y, 2);
        assert_eq!(runtime.surface.panel_state["transcript"]["count"], count);
        assert_eq!(buffer[(0, 0)].symbol(), "p");
    }
    let buffer = draw(&mut runtime, 50, 30);
    let input = runtime.render_cache.areas["input"];
    assert_eq!(input.bottom(), 30);
    assert_eq!(runtime.render_cache.areas["transcript"].bottom(), input.y);
    assert_eq!(buffer[(0, 0)].symbol(), "f");
}

#[tokio::test]
async fn fit_content_prepares_once_and_renders_once_at_final_geometry() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    configure_fit(
        &runtime,
        r#"
        local preparations, renders = 0, 0
        rb.ui.panel.replace("transcript", {
            prepare = function(ctx)
                preparations = preparations + 1
                assert(ctx.area.width == 40 and ctx.area.height == 0)
                return 2, function(final)
                    renders = renders + 1
                    assert(preparations == renders)
                    assert(final.area.height == 2)
                    rb.ui.state.set_panel("transcript", { total_rows = 2, count = renders })
                    return { kind = "text", text = "prepared\nrows" }
                end
            end,
            render = function() error("must use prepared content") end,
        })
    "#,
    );
    for count in 1..=2 {
        let buffer = draw(&mut runtime, 40, 20);
        assert_eq!(runtime.render_cache.areas["input"].y, 2);
        assert_eq!(runtime.surface.panel_state["transcript"]["count"], count);
        assert_eq!(buffer[(0, 0)].symbol(), "p");
    }
}

#[tokio::test]
async fn fit_content_failure_falls_back_and_horizontal_width_is_not_fitted() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    for bad in [
        "error('broken')",
        "return -1, function() end",
        "return 1.5, function() end",
        "return 0/0, function() end",
    ] {
        configure_fit(
            &runtime,
            &format!(
                r#"
            rb.ui.panel.replace("transcript", {{
                prepare = function() {bad} end,
                render = function() return {{kind = "text", text = "fallback"}} end,
            }})
        "#
            ),
        );
        let buffer = draw(&mut runtime, 40, 20);
        assert_eq!(runtime.render_cache.areas["transcript"].height, 17);
        assert_eq!(buffer[(0, 0)].symbol(), "f");
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.lua");
    std::fs::write(
        &path,
        r#"
        rb.ui.panel.replace("transcript", {
            prepare = function(ctx)
                assert(ctx.area.width == 20)
                return 2, function() return {kind = "text", text = "fit"} end
            end,
            render = function() return {kind = "text", text = "ordinary"} end,
        })
        rb.ui.layout.replace("fit", {root = {direction = "horizontal", children = {
            {direction = "vertical", percent = 50, children = {
                {panel = "transcript", grow = 1, fit_content = true},
                {panel = "input", height = 3},
            }},
            {panel = "side", grow = 1, fit_content = true},
        }}})
    "#,
    )
    .unwrap();
    runtime.lua.run_test_file(&path).unwrap();
    draw(&mut runtime, 40, 20);
    assert_eq!(
        runtime.render_cache.areas["transcript"],
        Rect::new(0, 0, 20, 2)
    );
    assert_eq!(runtime.render_cache.areas["input"], Rect::new(0, 2, 20, 3));
    assert_eq!(runtime.render_cache.areas["side"], Rect::new(20, 0, 20, 20));
}

#[tokio::test]
async fn fit_content_long_transcript_preserves_scroll_growth_once() {
    use rb_ipc::TranscriptMessage;
    let (_dir, mut fit, _rx) = make_runtime().await;
    let (_dir2, mut full, _rx2) = make_runtime().await;
    configure_fit(&fit, "");
    configure_fit(&full, "");
    // Disable fitting on the reference without changing its siblings.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.lua");
    std::fs::write(
        &path,
        r#"rb.ui.layout.replace("fit", {root = {direction = "vertical", children = {
        {panel = "transcript", grow = 1}, {panel = "input", height = 3}
    }}})"#,
    )
    .unwrap();
    full.lua.run_test_file(&path).unwrap();
    let messages: Vec<_> = (0..30)
        .map(|i| TranscriptMessage::assistant_text(format!("row {i}")))
        .collect();
    for runtime in [&mut fit, &mut full] {
        runtime.snapshot.transcript.messages = messages.clone();
        draw(runtime, 40, 15);
        runtime
            .surface
            .scroll_offsets
            .insert("transcript".into(), 8);
    }
    for text in ["live", "live\n\nmore", "live\n\nmore\n\nlast"] {
        for runtime in [&mut fit, &mut full] {
            runtime.snapshot.transcript.streaming.text = text.into();
            draw(runtime, 40, 15);
        }
        assert_eq!(fit.render_cache.areas, full.render_cache.areas);
        assert_eq!(fit.surface.scroll_offsets, full.surface.scroll_offsets);
        assert_eq!(
            fit.surface.panel_state["transcript"],
            full.surface.panel_state["transcript"]
        );
    }
}

fn draw(runtime: &mut TuiRuntime, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    terminal.backend().buffer().clone()
}

#[tokio::test]
async fn responsive_container_switches_home_session_and_resize_geometry() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let path = _dir.path().join("responsive.lua");
    std::fs::write(&path, r#"
        rb.ui.layout.replace('responsive', {root={direction='vertical',children={
            {container={direction='vertical',children={
                {panel='input',height=3,measure='function(s) return math.min(8,s.input.visual_rows+s.input.frame_rows) end'},
            }},max_width=75,max_height=10,align_x='center',align_y='center',
                when=function(s) return s.conversation_empty end},
            {container={direction='horizontal',children={
                {direction='vertical',grow=1,children={
                    {panel='transcript',grow=1},{panel='input',height=3},
                }},
                {container={panel='agents'},width=42,when=function(s) return s.viewport.width>120 end},
            }},when=function(s) return not s.conversation_empty end},
        }}})
        rb.ui.layout.activate('responsive')
    "#).unwrap();
    runtime.lua.run_test_file(&path).unwrap();
    runtime.surface.input.text = "日本語 draft".into();
    runtime.surface.input.cursor = runtime.surface.input.text.len();
    for width in [160, 120, 76, 30, 1, 160] {
        draw(&mut runtime, width, 30);
        let input = runtime.render_cache.areas["input"];
        assert_eq!(input.width, width.min(75));
        assert_eq!(input.x, width.saturating_sub(75) / 2);
        assert_eq!(input.y, 10);
        assert!(!runtime.render_cache.areas.contains_key("transcript"));
        assert!(!runtime.render_cache.areas.contains_key("agents"));
        assert_eq!(runtime.surface.input.text, "日本語 draft");
    }
    runtime.snapshot.transcript.streaming.waiting = true;
    for width in [160, 120, 30, 160] {
        draw(&mut runtime, width, 30);
        let input = runtime.render_cache.areas["input"];
        assert_eq!(input.bottom(), 30);
        assert_eq!(input.width, if width > 120 { width - 42 } else { width });
        assert_eq!(
            runtime.render_cache.areas.contains_key("agents"),
            width > 120
        );
    }
    runtime.snapshot.transcript.streaming.waiting = false;
    runtime.surface.deferred_commands.push("/help".into());
    draw(&mut runtime, 160, 30);
    assert_eq!(runtime.render_cache.areas["input"].bottom(), 30);
    runtime.surface.deferred_commands.clear();
    draw(&mut runtime, 160, 30);
    assert_eq!(runtime.render_cache.areas["input"].y, 10);
    assert!(runtime.lua.panel_state("transcript").is_none());
    assert!(runtime.lua.panel_state("agents").is_none());
}

#[tokio::test]
async fn measured_input_grows_with_native_unicode_wrap_and_shrinks() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.lua.registries.options.lock().unwrap().input.border = "horizontal".into();
    let config = tempfile::tempdir().unwrap();
    let path = config.path().join("test.lua");
    std::fs::write(
        &path,
        r#"
        rb.ui.layout.replace("autogrow", { root = { direction = "vertical", children = {
            { panel = "transcript", grow = 1 },
            { panel = "input", height = 3, measure = [[function(s)
                assert(s.input.text == nil)
                return math.min(8, s.input.visual_rows + 2)
            end]] },
        } } })
        rb.ui.layout.activate("autogrow")
    "#,
    )
    .unwrap();
    runtime.lua.run_test_file(&path).unwrap();
    for (text, width, expected) in [
        ("", 40, 3),
        ("a\nb\n", 40, 5),
        ("abcdefgh", 7, 4),
        ("日本語", 7, 4),
        ("e\u{301}e\u{301}e\u{301}", 5, 4),
        ("日本", 2, 4),
        ("a\nb\nc\nd\ne\nf\ng\nh", 40, 8),
        ("", 40, 3),
    ] {
        runtime.surface.input.text = text.into();
        runtime.surface.input.cursor = text.len();
        draw(&mut runtime, width, 24);
        assert_eq!(
            runtime.render_cache.areas["input"].height, expected,
            "{text:?} width {width}"
        );
    }
}

#[tokio::test]
async fn measured_footer_tracks_live_state_width_and_completion_in_final_renderer() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    configure(
        &runtime,
        "function(state, width) return 1 + state.runs.active_count + (width < 20 and 1 or 0) end",
    );
    for (active, width, expected) in [(0, 40, 1), (2, 40, 3), (0, 40, 1), (0, 16, 2), (0, 40, 1)] {
        runtime.snapshot.runs.active_count = active;
        let buffer = draw(&mut runtime, width, 12);
        let footer = runtime.render_cache.areas["footer"];
        assert_eq!(footer.height, expected);
        assert_eq!(footer.width, width);
        assert_eq!(footer.bottom(), runtime.render_cache.areas["input"].y);
        assert_eq!(buffer[(0, footer.y)].symbol(), "p");
        assert_ne!(buffer[(0, footer.bottom())].symbol(), "界");
    }
    for (width, height) in [(1, 1), (2, 2), (10, 3)] {
        draw(&mut runtime, width, height);
        for rect in runtime.render_cache.areas.values() {
            assert!(rect.right() <= width && rect.bottom() <= height);
        }
    }
}

#[tokio::test]
async fn measured_hidden_panels_clear_geometry_state_and_cached_render_nodes() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    configure(
        &runtime,
        "function(state) return state.runs.active_count end",
    );
    runtime.snapshot.runs.active_count = 2;
    draw(&mut runtime, 40, 12);
    assert!(runtime.render_cache.get("footer").is_some());
    runtime.snapshot.runs.active_count = 0;
    draw(&mut runtime, 40, 12);
    assert!(!runtime.render_cache.areas.contains_key("footer"));
    assert!(runtime.render_cache.get("footer").is_none());
    assert!(runtime.lua.panel_state("footer").is_none());
    assert!(!runtime.surface.panel_state.contains_key("footer"));
    runtime
        .surface
        .hidden_panels
        .extend(["input".into(), "transcript".into()]);
    draw(&mut runtime, 40, 12);
    assert!(runtime.render_cache.areas.is_empty());
    assert!(runtime.lua.panel_state("input").is_none());
}

#[tokio::test]
async fn measured_errors_use_declared_geometry_and_oversize_is_clamped() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    for source in [
        "function() error('broken') end",
        "function() return -1 end",
        "function() return '3' end",
        "function() return 1.5 end",
        "function() return 0/0 end",
        "function() rb.ui.layout.activate('default') return 0 end",
        "function() while true do end end",
        "function() return loadfile('/not-allowed') end",
    ] {
        configure(&runtime, source);
        draw(&mut runtime, 40, 12);
        assert_eq!(runtime.render_cache.areas["footer"].height, 3, "{source}");
    }
    configure(&runtime, "function() return 999999999 end");
    draw(&mut runtime, 40, 5);
    assert!(runtime.render_cache.areas["footer"].height <= 5);
}

#[tokio::test]
async fn measured_footer_cannot_cover_expanded_approval() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    configure(&runtime, "function() return 3 end");
    draw(&mut runtime, 40, 14);
    runtime.surface.mode = "approval".into();
    runtime.surface.approval_expanded = true;
    runtime
        .snapshot
        .approval
        .batch
        .push(crate::state::ApprovalRequestView {
            approval_id: "approval".into(),
            tool_name: "shell".into(),
            args: serde_json::json!({"cmd": "long\n".repeat(30)}),
            ..Default::default()
        });
    draw(&mut runtime, 40, 14);
    assert!(!runtime.render_cache.areas.contains_key("footer"));
    assert!(runtime.render_cache.get("footer").is_none());
    let input = runtime.render_cache.areas["input"];
    for (id, rect) in &runtime.render_cache.areas {
        assert!(id == "input" || rect.intersection(input).is_empty());
    }
}

#[tokio::test]
async fn hidden_input_is_restored_for_review_and_tiny_geometry_cannot_authorize() {
    use rb_ipc::{ApprovalChoice, ApprovalChoiceOption};
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let config = tempfile::tempdir().unwrap();
    let path = config.path().join("test.lua");
    for input_node in [
        "{ panel='input', height=3, measure='function() return 0 end' }",
        "{ panel='input', height=3, when=function() return false end }",
        "{ container={panel='input'}, height=3, when=function() return false end }",
        "{ container={panel='input'}, height=8, max_width=75, max_height=5, align_x='center', align_y='center' }",
    ] {
        std::fs::write(
            &path,
            format!(
                r#"
            rb.ui.layout.replace("hidden-input", {{ root = {{ direction = "vertical", children = {{
                {{ panel = "transcript", grow = 1 }},
                {input_node},
            }} }} }})
            rb.ui.layout.activate("hidden-input")
        "#
            ),
        )
        .unwrap();
        runtime.lua.run_test_file(&path).unwrap();
        runtime.surface.mode = "approval".into();
        runtime.snapshot.approval.batch = vec![crate::state::ApprovalRequestView {
            approval_id: "hidden".into(),
            tool_name: "shell".into(),
            args: serde_json::json!({"cmd": "echo REVIEW_COMMAND"}),
            ..Default::default()
        }];
        for (expanded, comment, choice) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            runtime.surface.approval_expanded = expanded;
            runtime.surface.approval_feedback = comment.then(|| "REVIEW_COMMENT".into());
            runtime.snapshot.approval.batch[0].choices = if choice {
                vec![ApprovalChoiceOption {
                    choice: ApprovalChoice::PlanRegular,
                    label: "REVIEW_CHOICE".into(),
                }]
            } else {
                vec![]
            };
            let buffer = draw(&mut runtime, 100, 30);
            let cells: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
            assert!(
                cells.contains(if comment {
                    "REVIEW_COMMENT"
                } else if choice {
                    "REVIEW_CHOICE"
                } else {
                    "REVIEW_COMMAND"
                }),
                "{cells}"
            );
            assert!(runtime.render_cache.areas["input"].height >= 5);
        }
        for (width, height) in [(1, 1), (2, 2), (19, 10), (80, 3)] {
            let buffer = draw(&mut runtime, width, height);
            assert_eq!(buffer.area, Rect::new(0, 0, width, height));
            let input = runtime.render_cache.areas["input"];
            assert!(!input.is_empty());
            assert!(input.right() <= width && input.bottom() <= height);
            runtime
                .handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
                .await
                .unwrap();
            assert_eq!(runtime.snapshot.approval.batch.len(), 1);
            assert!(runtime.surface.staged_approvals.is_empty());
        }
    }
}

#[tokio::test]
async fn the_shipped_default_layout_stacks_transcript_todo_input_statusline() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let placed = |runtime: &TuiRuntime| {
        let mut ids: Vec<String> = runtime.render_cache.areas.keys().cloned().collect();
        ids.sort();
        ids
    };
    draw(&mut runtime, 160, 40);
    assert_eq!(placed(&runtime), ["input", "statusline", "transcript"]);
    let empty_input = runtime.render_cache.areas["input"];
    assert_eq!(empty_input.height, 3, "one text row and a border each side");
    let statusline = runtime.render_cache.areas["statusline"];
    assert_eq!(statusline.height, 1);
    assert_eq!(statusline.bottom(), 40, "the status line is the last row");
    assert_eq!(empty_input.bottom(), statusline.y, "directly under the box");

    runtime
        .handle_server_event(ServerEvent::Plugin {
            session_id: None,
            plugin: "todo".to_string(),
            name: "items".to_string(),
            payload: serde_json::json!([
                { "content": "Write it", "status": "in_progress", "active_form": "Writing it" },
                { "content": "Test it", "status": "pending" }
            ]),
        })
        .await
        .unwrap();
    draw(&mut runtime, 160, 40);
    assert_eq!(
        placed(&runtime),
        ["input", "statusline", "todo", "transcript"]
    );
    let todo = runtime.render_cache.areas["todo"];
    assert_eq!(todo.height, 3, "the header and two items");
    let transcript = runtime.render_cache.areas["transcript"];
    assert_eq!(transcript.width, 160, "the transcript takes the full width");
    assert_eq!(
        transcript.bottom(),
        todo.y,
        "the checklist is under the transcript"
    );
    assert_eq!(todo.bottom(), runtime.render_cache.areas["input"].y);
    assert_eq!(
        runtime.render_cache.areas["input"].bottom(),
        runtime.render_cache.areas["statusline"].y
    );
    assert_eq!(runtime.render_cache.areas["statusline"].bottom(), 40);

    runtime
        .handle_server_event(ServerEvent::Plugin {
            session_id: None,
            plugin: "todo".to_string(),
            name: "items".to_string(),
            payload: serde_json::Value::Null,
        })
        .await
        .unwrap();
    draw(&mut runtime, 160, 40);
    assert_eq!(placed(&runtime), ["input", "statusline", "transcript"]);
}
