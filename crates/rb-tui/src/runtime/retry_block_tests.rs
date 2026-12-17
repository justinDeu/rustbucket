//! The retry block as the terminal draws it: a rounded box in the theme's
//! warning colors, with a blank row below it. The row above is the
//! transcript's own spacer, which `live_blocks_ui_spec.lua` checks under a message.

use super::tests::make_runtime;
use super::*;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::Color;

fn run(runtime: &TuiRuntime, source: &str) {
    runtime
        .lua
        .raw()
        .load(source)
        .exec()
        .unwrap_or_else(|e| panic!("{source}: {e}"));
}

/// The active theme's palette entry `key`, as the cells will carry it.
fn palette(runtime: &TuiRuntime, key: &str) -> Color {
    runtime
        .lua
        .registries
        .themes
        .lock()
        .unwrap()
        .base_color(key)
        .unwrap_or_else(|| panic!("the palette has no {key}"))
}

fn frame(runtime: &mut TuiRuntime, width: u16, height: u16) -> Buffer {
    let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .unwrap();
    terminal.backend().buffer().clone()
}

fn row_text(buffer: &Buffer, y: u16) -> String {
    (0..buffer.area.width)
        .map(|x| buffer[(x, y)].symbol())
        .collect()
}

#[tokio::test]
async fn the_block_is_a_box_in_the_warning_palette_with_a_blank_row_below() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    for id in ["rustbucket", "tokyo-night", "solarized-light"] {
        run(&runtime, &format!("rb.ui.theme.set_theme('{id}')"));
        runtime
            .handle_server_event(rb_ipc::ServerEvent::ProviderRetry {
                attempt: 2,
                max_retries: 5,
                cause: rb_ipc::RetryCause::RateLimited,
                status: Some(429),
                reason: "slow down".into(),
                delay_ms: 7000,
                retry_at: 1_000_000,
            })
            .await
            .unwrap();
        let border = palette(&runtime, "warn");
        let fill = palette(&runtime, "warn_bg");
        let buffer = frame(&mut runtime, 80, 12);

        let top = (0..buffer.area.height)
            .find(|&y| row_text(&buffer, y).contains('\u{256d}'))
            .unwrap_or_else(|| panic!("{id}: no box on screen"));
        let left = (0..buffer.area.width)
            .find(|&x| buffer[(x, top)].symbol() == "\u{256d}")
            .unwrap();
        let right = (left..buffer.area.width)
            .find(|&x| buffer[(x, top)].symbol() == "\u{256e}")
            .unwrap();
        // The corner and the edge are the warning color; the inside is the tint.
        assert_eq!(buffer[(left, top)].fg, border, "{id}: top corner");
        assert_eq!(buffer[(left, top + 1)].symbol(), "\u{2502}");
        assert_eq!(buffer[(left, top + 1)].fg, border, "{id}: side");
        assert_eq!(buffer[(right, top + 1)].fg, border, "{id}: side");
        for y in top + 1..=top + 2 {
            for x in left + 1..right {
                assert_eq!(buffer[(x, y)].bg, fill, "{id}: tint at {x},{y}");
            }
        }
        assert_ne!(fill, border, "{id}");
        assert!(
            row_text(&buffer, top + 1).contains("Rate limited (429)"),
            "{id}"
        );
        assert_eq!(
            buffer[(left, top + 3)].symbol(),
            "\u{2570}",
            "{id}: bottom corner"
        );
        assert_eq!(buffer[(left, top + 3)].fg, border, "{id}: bottom corner");
        assert_eq!(
            row_text(&buffer, top + 4).trim(),
            "",
            "{id}: a blank row below"
        );
    }
}

#[tokio::test]
async fn recap_changes_only_the_statusline_and_preserves_the_composer() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    for n in 0..20 {
        runtime
            .snapshot
            .transcript
            .messages
            .push(rb_ipc::TranscriptMessage::system_text(format!(
                "anchor {n}"
            )));
    }
    let render = |runtime: &mut TuiRuntime| {
        let buffer = frame(runtime, 80, 18);
        (0..18).map(|y| row_text(&buffer, y)).collect::<Vec<_>>()
    };
    let before = render(&mut runtime);
    let y = before
        .iter()
        .position(|line| line.contains("anchor 19"))
        .unwrap();
    runtime.surface.recap = crate::recap::Recap::Shown(
        "Saved the work and checked that the transcript stays in place when the recap appears."
            .into(),
    );
    let during = render(&mut runtime);
    assert!(
        during.iter().any(|line| line.contains("Saved the work")),
        "{during:#?}"
    );
    let recap = during
        .iter()
        .position(|line| line.contains("Saved the work"))
        .unwrap();
    assert_eq!(recap, before.len() - 1, "{during:#?}");
    assert_eq!(before[..recap], during[..recap]);
    assert_eq!(before[y], during[y]);
    runtime.surface.input.text = "a".into();
    let after = render(&mut runtime);
    assert_eq!(before[y], after[y]);
    assert!(!after.iter().any(|line| line.contains("Saved the work")));
}
