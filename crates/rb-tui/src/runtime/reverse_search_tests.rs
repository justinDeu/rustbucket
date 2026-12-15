//! Exercise the shipped bindings, including responses arriving between keys.

use super::*;
use rb_ipc::TranscriptMessage;

fn conversation(messages: Vec<TranscriptMessage>) -> (TuiRuntime, MemoryDaemon) {
    let (link, daemon) = memory_link(TEST_BUILD);
    let mut rt = make_runtime_with_client(link);
    rt.surface.mode = "insert".into();
    rt.snapshot.transcript.messages = messages;
    (rt, daemon)
}

async fn key(rt: &mut TuiRuntime, code: KeyCode, modifiers: KeyModifiers) {
    rt.handle_key(make_key(code, modifiers)).await.unwrap();
}

async fn control(rt: &mut TuiRuntime, ch: char) {
    key(rt, KeyCode::Char(ch), KeyModifiers::CONTROL).await;
}

fn selected(rt: &TuiRuntime, index: usize) {
    let at = rt.surface.current_match_idx.expect("a selected match");
    assert_eq!(rt.surface.search_matches[at], index);
    assert_eq!(
        rt.surface.transcript_cursor.as_ref(),
        Some(&rt.snapshot.transcript.messages[index].id),
        "the navigation cursor follows the selected message"
    );
}

#[tokio::test]
async fn reverse_search_tracks_the_newest_hit_while_typing_pasting_and_deleting() {
    let (mut rt, _daemon) = conversation(vec![
        TranscriptMessage::user_text("Needle in a question"),
        TranscriptMessage::assistant_text("the NEEDLE in the reply"),
        TranscriptMessage::user_text("neon"),
    ]);
    control(&mut rt, 'r').await;
    assert_eq!(rt.surface.mode, "search");
    key(&mut rt, KeyCode::Char('n'), KeyModifiers::NONE).await;
    selected(&rt, 2);
    rt.handle_paste("eedle\r\n").await.unwrap();
    assert_eq!(rt.surface.mode, "search");
    assert_eq!(rt.surface.search_input, "needle");
    assert_eq!(rt.surface.search_matches, [0, 1]);
    selected(&rt, 1);
    key(&mut rt, KeyCode::Char('x'), KeyModifiers::NONE).await;
    assert!(rt.surface.search_matches.is_empty());
    assert_eq!(rt.surface.current_match_idx, None);
    key(&mut rt, KeyCode::Backspace, KeyModifiers::NONE).await;
    selected(&rt, 1);
}

#[tokio::test]
async fn reverse_search_navigates_both_ways_and_commits_the_selected_hit() {
    let (mut rt, _daemon) = conversation(vec![
        TranscriptMessage::user_text("first hit"),
        TranscriptMessage::assistant_text("second hit"),
        TranscriptMessage::user_text("unrelated"),
        TranscriptMessage::assistant_text("last hit"),
    ]);
    control(&mut rt, 'r').await;
    rt.handle_paste("hit").await.unwrap();
    selected(&rt, 3);
    control(&mut rt, 'r').await;
    selected(&rt, 1);
    key(&mut rt, KeyCode::Up, KeyModifiers::NONE).await;
    selected(&rt, 0);
    control(&mut rt, 'r').await;
    selected(&rt, 3);
    key(&mut rt, KeyCode::Down, KeyModifiers::NONE).await;
    selected(&rt, 0);
    control(&mut rt, 'f').await;
    selected(&rt, 1);
    key(&mut rt, KeyCode::Enter, KeyModifiers::NONE).await;
    assert_eq!(rt.surface.mode, "normal");
    assert_eq!(rt.surface.search_query.as_deref(), Some("hit"));
    selected(&rt, 1);
    // The most recent step was newer, but n follows the original search.
    key(&mut rt, KeyCode::Char('n'), KeyModifiers::NONE).await;
    selected(&rt, 0);
    key(&mut rt, KeyCode::Char('N'), KeyModifiers::SHIFT).await;
    selected(&rt, 1);
    key(&mut rt, KeyCode::Char('i'), KeyModifiers::NONE).await;
    assert_eq!(rt.surface.mode, "insert");
    assert!(rt.surface.search_query.is_none());
    assert!(rt.surface.search_matches.is_empty());
}

#[tokio::test]
async fn n_and_uppercase_n_edit_the_query_until_commit_then_follow_the_search_direction() {
    for (start, first, next) in [('f', 0, 1), ('r', 2, 1)] {
        let (mut rt, _daemon) = conversation(vec![
            TranscriptMessage::user_text("annex"),
            TranscriptMessage::assistant_text("MINNOW"),
            TranscriptMessage::user_text("pinned"),
        ]);
        control(&mut rt, start).await;
        key(&mut rt, KeyCode::Char('n'), KeyModifiers::NONE).await;
        key(&mut rt, KeyCode::Char('N'), KeyModifiers::SHIFT).await;
        assert_eq!(rt.surface.search_input, "nN");
        assert_eq!(rt.surface.search_matches, [0, 1, 2]);
        assert_eq!(rt.surface.current_match_idx, Some(first));
        key(&mut rt, KeyCode::Enter, KeyModifiers::NONE).await;
        assert_eq!(rt.surface.search_query.as_deref(), Some("nN"));
        selected(&rt, first);
        key(&mut rt, KeyCode::Char('n'), KeyModifiers::NONE).await;
        selected(&rt, next);
        key(&mut rt, KeyCode::Char('N'), KeyModifiers::SHIFT).await;
        selected(&rt, first);
    }
}

#[tokio::test]
async fn reverse_search_cancel_restores_the_draft_cursor_and_scroll_before_forward_search() {
    let mut messages = vec![TranscriptMessage::user_text("old hit")];
    messages.extend((0..30).map(|i| TranscriptMessage::assistant_text(format!("padding {i}"))));
    messages.push(TranscriptMessage::assistant_text("new hit"));
    let (mut rt, _daemon) = conversation(messages);
    rt.surface.input.text = "draft 🙂".into();
    rt.surface.input.cursor = 3;
    let origin = rt.snapshot.transcript.messages[0].id.clone();
    rt.surface.transcript_cursor = Some(origin.clone());
    rt.surface.scroll_offsets.insert("transcript".into(), 20);
    let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 20)).unwrap();
    terminal.draw(|frame| rt.draw(frame).unwrap()).unwrap();

    control(&mut rt, 'r').await;
    rt.handle_paste("hit").await.unwrap();
    selected(&rt, 31);
    paint_search(&mut rt, &mut terminal).await;
    assert_ne!(rt.surface.scroll_offsets.get("transcript"), Some(&20));
    key(&mut rt, KeyCode::Esc, KeyModifiers::NONE).await;
    paint_search(&mut rt, &mut terminal).await;
    assert_eq!(rt.surface.mode, "insert");
    assert_eq!(rt.surface.input.text, "draft 🙂");
    assert_eq!(rt.surface.input.cursor, 3);
    assert_eq!(rt.surface.transcript_cursor, Some(origin));
    assert_eq!(rt.surface.scroll_offsets["transcript"], 20);
    assert!(rt.surface.pending_cursor_visibility.is_none());
    assert!(rt.surface.search_input.is_empty());
    assert!(rt.surface.search_query.is_none());
    assert!(rt.surface.search_matches.is_empty());

    control(&mut rt, 'f').await;
    rt.handle_paste("hit").await.unwrap();
    key(&mut rt, KeyCode::Enter, KeyModifiers::NONE).await;
    selected(&rt, 0);
}

async fn earlier_page(
    rt: &mut TuiRuntime,
    daemon: &mut MemoryDaemon,
    messages: Vec<TranscriptMessage>,
    earlier: usize,
) {
    use futures_util::FutureExt;
    rt.pump_ui_effects().await.unwrap();
    let (id, request) = daemon
        .next_request()
        .now_or_never()
        .flatten()
        .expect("the search asked for older history");
    let first = rt.snapshot.transcript.messages[0].id.clone();
    assert!(
        matches!(request, ClientRequest::LoadTranscript { session_id, before, .. }
        if session_id == "s-1" && before == first)
    );
    daemon.reply(
        id,
        vec![ServerEvent::TranscriptPage {
            session_id: "s-1".into(),
            before: first,
            messages,
            earlier,
            missing: false,
        }],
    );
    let reply = rt.lua_ui.earlier.reply.take().expect("a pending page");
    rt.earlier_answered(reply.await).await.unwrap();
}

#[tokio::test]
async fn reverse_search_finds_the_latest_hit_on_an_older_page_and_keeps_the_selection() {
    let (mut rt, mut daemon) = conversation(vec![TranscriptMessage::user_text("unrelated tail")]);
    rt.snapshot.transcript.earlier = 3;
    control(&mut rt, 'r').await;
    rt.handle_paste("hit").await.unwrap();
    assert!(rt.surface.search_matches.is_empty());
    earlier_page(
        &mut rt,
        &mut daemon,
        vec![
            TranscriptMessage::user_text("second hit and third hit"),
            TranscriptMessage::assistant_text("fourth hit"),
        ],
        1,
    )
    .await;
    selected(&rt, 1);
    assert_eq!(rt.surface.search_matches, [0, 0, 1]);
    control(&mut rt, 'r').await;
    selected(&rt, 0);
    control(&mut rt, 'r').await;
    assert_eq!(rt.surface.current_match_idx, Some(0));
    let id = rt.surface.transcript_cursor.clone();
    earlier_page(
        &mut rt,
        &mut daemon,
        vec![TranscriptMessage::user_text("first hit")],
        0,
    )
    .await;
    assert_eq!(rt.surface.transcript_cursor, id);
    assert_eq!(rt.surface.search_matches, [0, 1, 1, 2]);
    assert_eq!(
        rt.surface.current_match_idx,
        Some(1),
        "still the first hit within this message"
    );
    selected(&rt, 1);
    control(&mut rt, 'r').await;
    selected(&rt, 0);
}

#[tokio::test]
async fn reverse_search_waits_for_an_older_match_before_wrapping() {
    let (mut rt, mut daemon) = conversation(vec![
        TranscriptMessage::user_text("older hit"),
        TranscriptMessage::assistant_text("newer hit"),
    ]);
    rt.snapshot.transcript.earlier = 2;
    control(&mut rt, 'r').await;
    rt.handle_paste("hit").await.unwrap();
    control(&mut rt, 'r').await;
    selected(&rt, 0);
    // At the oldest loaded match, queue one step past it. A page with
    // no matches cannot settle this step or wrap it back to the latest.
    control(&mut rt, 'r').await;
    selected(&rt, 0);
    earlier_page(
        &mut rt,
        &mut daemon,
        vec![TranscriptMessage::user_text("unrelated")],
        1,
    )
    .await;
    selected(&rt, 1);
    earlier_page(
        &mut rt,
        &mut daemon,
        vec![TranscriptMessage::user_text("first hit")],
        0,
    )
    .await;
    selected(&rt, 0);
    control(&mut rt, 'r').await;
    selected(&rt, 3);
}

async fn paint_search(rt: &mut TuiRuntime, terminal: &mut ratatui::Terminal<TestBackend>) {
    // The first draw can publish a new row map and schedule a scroll.
    for _ in 0..2 {
        terminal.draw(|frame| rt.draw(frame).unwrap()).unwrap();
        rt.pump_ui_effects().await.unwrap();
    }
}

#[tokio::test]
async fn reverse_search_reveals_each_occurrence_inside_one_tall_reply() {
    let reply = (0..100)
        .map(|i| match i {
            25 => "earlier marker needle".into(),
            70 => "later marker NEEDLE".into(),
            _ => format!("paragraph {i}"),
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let (mut rt, _daemon) = conversation(vec![TranscriptMessage::assistant_text(reply)]);
    let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 20)).unwrap();
    terminal.draw(|frame| rt.draw(frame).unwrap()).unwrap();
    assert!(!screen_rows(&terminal).join("\n").contains("later marker"));
    control(&mut rt, 'r').await;
    rt.handle_paste("needle").await.unwrap();
    assert_eq!(rt.surface.search_matches, [0, 0]);
    assert_eq!(rt.surface.current_match_idx, Some(1));
    paint_search(&mut rt, &mut terminal).await;
    let screen = screen_rows(&terminal).join("\n");
    assert!(screen.contains("later marker NEEDLE"), "{screen}");
    key(&mut rt, KeyCode::Enter, KeyModifiers::NONE).await;
    key(&mut rt, KeyCode::Char('n'), KeyModifiers::NONE).await;
    assert_eq!(rt.surface.current_match_idx, Some(0));
    paint_search(&mut rt, &mut terminal).await;
    let screen = screen_rows(&terminal).join("\n");
    assert!(screen.contains("earlier marker needle"), "{screen}");
    key(&mut rt, KeyCode::Char('N'), KeyModifiers::SHIFT).await;
    assert_eq!(rt.surface.current_match_idx, Some(1));
    paint_search(&mut rt, &mut terminal).await;
    let screen = screen_rows(&terminal).join("\n");
    assert!(screen.contains("later marker NEEDLE"), "{screen}");
}

#[tokio::test]
async fn reverse_search_previews_folded_tool_results_and_thinking_without_changing_preferences() {
    use rb_ipc::{ContentBlock, Role};
    let call = TranscriptMessage::new(
        Role::Assistant,
        vec![
            ContentBlock::Thinking {
                text: "match in reasoning".into(),
                signature: None,
                replay: None,
            },
            ContentBlock::ToolUse {
                id: "read".into(),
                name: "read_file".into(),
                input: serde_json::json!({"path": "notes.txt"}),
                preview: None,
            },
        ],
    );
    let thinking = format!("{}:1", call.id);
    let result = TranscriptMessage::new(
        Role::Tool,
        vec![
            serde_json::from_value(serde_json::json!({
                "type": "tool_result", "tool_use_id": "read", "output": "match in output"
            }))
            .unwrap(),
        ],
    );
    let (mut rt, _daemon) = conversation(vec![call, result]);
    rt.surface.folds.insert("read".into(), false);
    let before = rt.surface.folds.clone();
    control(&mut rt, 'r').await;
    rt.handle_paste("match").await.unwrap();
    assert_eq!(rt.surface.search_matches, [1], "the reasoning is folded");
    assert_eq!(rt.surface.transcript_cursor.as_deref(), Some("read"));
    assert_eq!(rt.surface.folds.get("read"), Some(&true));
    control(&mut rt, 'o').await;
    assert_eq!(rt.surface.search_matches, [0, 1]);
    assert!(!rt.surface.thinking_flipped);
    control(&mut rt, 'r').await;
    assert_eq!(rt.surface.transcript_cursor.as_ref(), Some(&thinking));
    assert_eq!(rt.surface.folds.get(&thinking), Some(&true));
    assert_eq!(rt.surface.folds.get("read"), Some(&false));
    key(&mut rt, KeyCode::Esc, KeyModifiers::NONE).await;
    assert_eq!(rt.surface.folds, before);
    assert!(!rt.surface.thinking_flipped);
    control(&mut rt, 'r').await;
    rt.handle_paste("match").await.unwrap();
    assert_eq!(rt.surface.search_matches, [1]);
}

#[tokio::test]
async fn reverse_search_counts_occurrences_across_thinking_and_prose_even_when_expanded() {
    use rb_ipc::{ContentBlock, Role};
    let message = TranscriptMessage::new(
        Role::Assistant,
        vec![
            ContentBlock::Thinking {
                text: format!("first echo\n{}second ECHO", "details\n".repeat(40)),
                signature: None,
                replay: None,
            },
            ContentBlock::Text {
                text: "final echo".into(),
            },
        ],
    );
    let fold = format!("{}:1", message.id);
    for expanded in [false, true] {
        let (mut rt, _daemon) = conversation(vec![message.clone()]);
        rt.surface.folds.insert(fold.clone(), expanded);
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal.draw(|frame| rt.draw(frame).unwrap()).unwrap();
        control(&mut rt, 'r').await;
        rt.handle_paste("echo").await.unwrap();
        if !expanded {
            // Only the prose counts, even when a collapsed preview shows
            // part of the second reasoning hit.
            assert_eq!(rt.surface.search_matches, [0]);
            assert_eq!(rt.surface.current_match_idx, Some(0));
            selected(&rt, 0);
            control(&mut rt, 'o').await;
        }
        assert_eq!(rt.surface.search_matches, [0, 0, 0]);
        assert_eq!(rt.surface.current_match_idx, Some(2));
        selected(&rt, 0);
        for (index, marker) in [(1, "second ECHO"), (0, "first echo")] {
            control(&mut rt, 'r').await;
            assert_eq!(rt.surface.current_match_idx, Some(index));
            assert_eq!(rt.surface.transcript_cursor.as_ref(), Some(&fold));
            assert_eq!(rt.surface.folds.get(&fold), Some(&true));
            paint_search(&mut rt, &mut terminal).await;
            let screen = screen_rows(&terminal).join("\n");
            assert!(
                screen.contains(marker),
                "initially expanded={expanded}\n{screen}"
            );
        }
        control(&mut rt, 'f').await;
        assert_eq!(rt.surface.current_match_idx, Some(1));
        if !expanded {
            // A fold opened for a preview is still hidden by preference.
            // Switching off the wider scope must drop both reasoning hits.
            control(&mut rt, 'o').await;
            assert_eq!(rt.surface.search_matches, [0]);
            selected(&rt, 0);
            assert_eq!(rt.surface.folds.get(&fold), Some(&false));
        }
        key(&mut rt, KeyCode::Esc, KeyModifiers::NONE).await;
        assert_eq!(rt.surface.folds.get(&fold), Some(&expanded));
    }
}

fn reasoning(text: &str) -> TranscriptMessage {
    TranscriptMessage::new(
        rb_ipc::Role::Assistant,
        vec![rb_ipc::ContentBlock::Thinking {
            text: text.into(),
            signature: None,
            replay: None,
        }],
    )
}

#[tokio::test]
async fn reverse_search_releases_temporary_folds_on_movement_and_return_to_insert() {
    let first = reasoning("first trace");
    let last = reasoning("second trace");
    let first_fold = format!("{}:1", first.id);
    let last_fold = format!("{}:1", last.id);
    let (mut rt, _daemon) = conversation(vec![first, last]);
    rt.surface.folds.insert(last_fold.clone(), false);
    let before = rt.surface.folds.clone();

    control(&mut rt, 'r').await;
    rt.handle_paste("trace").await.unwrap();
    assert!(rt.surface.search_matches.is_empty());
    assert_eq!(rt.surface.current_match_idx, None);
    control(&mut rt, 'o').await;
    assert_eq!(rt.surface.search_matches, [0, 1]);
    assert_eq!(rt.surface.folds.get(&last_fold), Some(&true));
    assert!(!rt.surface.folds.contains_key(&first_fold));

    key(&mut rt, KeyCode::Enter, KeyModifiers::NONE).await;
    assert_eq!(rt.surface.transcript_cursor.as_ref(), Some(&last_fold));
    assert_eq!(rt.surface.folds.get(&last_fold), Some(&true));
    key(&mut rt, KeyCode::Char('n'), KeyModifiers::NONE).await;
    assert_eq!(rt.surface.transcript_cursor.as_ref(), Some(&first_fold));
    assert_eq!(rt.surface.folds.get(&first_fold), Some(&true));
    assert_eq!(rt.surface.folds.get(&last_fold), Some(&false));

    key(&mut rt, KeyCode::Char('i'), KeyModifiers::NONE).await;
    assert_eq!(rt.surface.mode, "insert");
    assert_eq!(rt.surface.folds, before);
    assert!(!rt.surface.thinking_flipped);
    control(&mut rt, 'r').await;
    rt.handle_paste("trace").await.unwrap();
    assert!(
        rt.surface.search_matches.is_empty(),
        "the wider scope lasted one search"
    );
}

#[tokio::test]
async fn reverse_search_follows_global_thinking_toggles_from_insert_and_normal_mode() {
    let (mut rt, _daemon) = conversation(vec![
        reasoning("first trace and second trace"),
        TranscriptMessage::user_text("visible trace"),
    ]);
    let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 20)).unwrap();
    terminal.draw(|frame| rt.draw(frame).unwrap()).unwrap();
    control(&mut rt, 'o').await;
    assert!(rt.surface.thinking_flipped);
    paint_search(&mut rt, &mut terminal).await;

    control(&mut rt, 'r').await;
    rt.handle_paste("trace").await.unwrap();
    assert_eq!(rt.surface.search_matches, [0, 0, 1]);
    key(&mut rt, KeyCode::Enter, KeyModifiers::NONE).await;
    paint_search(&mut rt, &mut terminal).await;
    assert_eq!(rt.surface.mode, "normal");
    control(&mut rt, 'o').await;
    assert!(!rt.surface.thinking_flipped);
    paint_search(&mut rt, &mut terminal).await;
    assert_eq!(rt.surface.search_matches, [1]);
    assert_eq!(rt.surface.current_match_idx, Some(0));
    selected(&rt, 1);
}
