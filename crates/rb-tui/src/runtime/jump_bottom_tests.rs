//! A transcript scrolled away from the live bottom: sending, a key and a
//! click on the pill bring it back, and the pill says it is away.

use super::tests::make_runtime;
use super::*;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::backend::TestBackend;
use rb_ipc::TranscriptMessage;

fn press(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

fn offset(rt: &TuiRuntime) -> u16 {
    rt.surface
        .scroll_offsets
        .get("transcript")
        .copied()
        .unwrap_or(0)
}

/// A runtime whose transcript is far taller than the screen, so it can scroll.
async fn tall() -> (tempfile::TempDir, TuiRuntime) {
    let (dir, mut rt, _rx) = make_runtime().await;
    rt.surface.mode = "insert".into();
    rt.surface.hidden_panels = default_hidden_panels(&rt.lua);
    rt.snapshot.transcript.messages = (0..60)
        .map(|n| TranscriptMessage::assistant_text(format!("message number {n}")))
        .collect();
    (dir, rt)
}

fn draw(rt: &mut TuiRuntime) -> String {
    let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| rt.draw(frame).unwrap()).unwrap();
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn click(column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

#[tokio::test]
async fn sending_input_follows_the_live_output_again() {
    for action in [
        InputAction::Submit,
        InputAction::Queue,
        InputAction::SendNow,
    ] {
        let (_dir, mut rt, _rx) = make_runtime().await;
        rt.surface.mode = "insert".into();
        rt.surface.scroll_offsets.insert("transcript".into(), 40);
        rt.surface.input.text = "hello".into();
        rt.surface.input.cursor = 5;
        rt.dispatch_action(UiAction::Input(action.clone()))
            .await
            .unwrap();
        assert_eq!(offset(&rt), 0, "{action:?}");
        assert!(rt.surface.input.text.is_empty(), "{action:?} sent it");
    }
}

#[tokio::test]
async fn an_empty_input_leaves_the_scroll_where_it_is() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    rt.surface.mode = "insert".into();
    rt.surface.scroll_offsets.insert("transcript".into(), 40);
    rt.dispatch_action(UiAction::Input(InputAction::Submit))
        .await
        .unwrap();
    assert_eq!(offset(&rt), 40);
}

#[tokio::test]
async fn a_submit_hook_that_leaves_nothing_to_send_keeps_the_scroll() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    rt.surface.mode = "insert".into();
    rt.surface.input.text = "draft".into();
    rt.surface.input.cursor = 5;
    rt.surface.scroll_offsets.insert("transcript".into(), 40);
    rt.lua
        .raw()
        .load("rb.ui.on_submit(function() return { text = ' ' } end)")
        .exec()
        .unwrap();
    rt.dispatch_action(UiAction::Input(InputAction::Submit))
        .await
        .unwrap();
    assert_eq!(offset(&rt), 40);
}

#[tokio::test]
async fn ctrl_end_jumps_to_the_bottom_while_typing() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    rt.surface.mode = "insert".into();
    rt.surface.input.text = "half a thought".into();
    rt.surface.input.cursor = 4;
    rt.surface.scroll_offsets.insert("transcript".into(), 40);
    rt.handle_key(press(KeyCode::End, KeyModifiers::CONTROL))
        .await
        .unwrap();
    assert_eq!(offset(&rt), 0);
    assert_eq!(rt.surface.mode, "insert");
    assert_eq!(rt.surface.input.text, "half a thought");
    assert_eq!(rt.surface.input.cursor, 4, "the cursor stays");
}

#[tokio::test]
async fn ctrl_end_jumps_to_the_bottom_in_normal_mode_too() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    rt.surface.mode = "normal".into();
    rt.surface.scroll_offsets.insert("transcript".into(), 40);
    rt.handle_key(press(KeyCode::End, KeyModifiers::CONTROL))
        .await
        .unwrap();
    assert_eq!(offset(&rt), 0);
}

#[tokio::test]
async fn the_wheel_down_to_the_bottom_follows_again() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    rt.surface.scroll_offsets.insert("transcript".into(), 5);
    let mut wheel = click(12, 7);
    wheel.kind = MouseEventKind::ScrollDown;
    for expected in [2, 0, 0] {
        rt.surface.transcript_mouse_area = Some(Rect::new(10, 5, 40, 10));
        assert!(rt.handle_mouse(wheel).await.unwrap());
        assert_eq!(offset(&rt), expected);
    }
}

#[tokio::test]
async fn a_scrolled_transcript_shows_the_pill_and_the_bottom_does_not() {
    let (_dir, mut rt) = tall().await;
    let live = draw(&mut rt);
    assert!(!live.contains("more rows"), "{live}");
    assert!(rt.surface.transcript_jump_hint.is_none());

    rt.surface.scroll_offsets.insert("transcript".into(), 12);
    let away = draw(&mut rt);
    assert!(
        away.contains("↓ Jump to bottom  12 more rows  Ctrl+End"),
        "{away}"
    );
    let pill = rt.surface.transcript_jump_hint.expect("hint");
    let area = rt.surface.transcript_mouse_area.expect("transcript");
    assert_eq!(
        pill.y,
        area.bottom(),
        "the control is below the last message"
    );
    let (_, _, scrolled_height) = rt.surface.transcript_scroll.unwrap();

    rt.jump_transcript_bottom();
    let back = draw(&mut rt);
    assert_eq!(rt.surface.transcript_scroll.unwrap().2, scrolled_height);
    assert!(!back.contains("more rows"), "{back}");
    assert!(rt.surface.transcript_jump_hint.is_none());
}

#[tokio::test]
async fn the_jump_hint_keeps_the_action_and_a_whole_shortcut_as_space_allows() {
    let (_dir, mut rt) = tall().await;
    rt.surface.scroll_offsets.insert("transcript".into(), 1);
    assert!(draw(&mut rt).contains("1 more row  Ctrl+End"));
    for (width, want) in [
        (36, "↓ Jump to bottom  Ctrl+End"),
        (24, "↓ Bottom  Ctrl+End"),
        (16, "↓ Bottom"),
    ] {
        let mut terminal = ratatui::Terminal::new(TestBackend::new(width, 24)).unwrap();
        terminal.draw(|frame| rt.draw(frame).unwrap()).unwrap();
        let pill = rt.surface.transcript_jump_hint.expect("a jump hint");
        let cells = terminal.backend().buffer();
        let label: String = (pill.left()..pill.right())
            .map(|x| cells[(x, pill.y)].symbol())
            .collect();
        assert_eq!(label.trim(), want);
        if want.contains("Ctrl") {
            assert_ne!(
                cells[(pill.left() + 1, pill.y)].bg,
                cells[(pill.right() - 2, pill.y)].bg
            );
        }
        assert!(pill.right() < width);
    }
}

#[tokio::test]
async fn the_pill_counts_new_output_below_while_scrolled() {
    let (_dir, mut rt) = tall().await;
    rt.surface.scroll_offsets.insert("transcript".into(), 12);
    let before = draw(&mut rt);
    assert!(before.contains("12 more rows"), "{before}");
    // Output arrives. The window holds still, so the rows below grow.
    rt.snapshot
        .transcript
        .messages
        .push(TranscriptMessage::assistant_text("late output"));
    let after = draw(&mut rt);
    let count = after
        .split("more rows")
        .next()
        .and_then(|head| head.split_whitespace().last())
        .and_then(|n| n.parse::<u16>().ok())
        .expect("a count");
    assert!(count > 12, "{after}");
}

#[tokio::test]
async fn clicking_the_pill_jumps_to_the_bottom() {
    let (_dir, mut rt) = tall().await;
    rt.surface.scroll_offsets.insert("transcript".into(), 12);
    draw(&mut rt);
    let pill = rt.surface.transcript_jump_hint.expect("the pill painted");
    // Draw again so the mouse area is the painted one.
    assert!(rt.surface.transcript_mouse_area.is_some());
    assert!(rt.handle_mouse(click(pill.x + 1, pill.y)).await.unwrap());
    assert_eq!(offset(&rt), 0);
    assert!(rt.surface.folds.is_empty(), "the click folded nothing");
    let back = draw(&mut rt);
    assert!(!back.contains("more rows"), "{back}");
}

#[tokio::test]
async fn the_pill_is_an_option_and_its_words_are_data() {
    let (_dir, mut rt) = tall().await;
    rt.surface.scroll_offsets.insert("transcript".into(), 12);
    {
        let mut options = rt.lua.registries.options.lock().unwrap();
        options.transcript.jump_hint.text = "back down {rows} ({key})".into();
    }
    let custom = draw(&mut rt);
    assert!(custom.contains("back down 12 (Ctrl+End)"), "{custom}");
    rt.lua
        .registries
        .options
        .lock()
        .unwrap()
        .transcript
        .jump_hint
        .enabled = false;
    let off = draw(&mut rt);
    assert!(!off.contains("back down"), "{off}");
    assert!(rt.surface.transcript_jump_hint.is_none());
}
