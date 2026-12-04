//! The theme's ground: the palette's `bg` under every cell no style colors, the
//! transparent opt-out, and windows that paint their own background.

use super::convert::Ground;
use super::ground::paint_ground;
use super::overlay::{Backdrop, paint_backdrop};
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

fn frame(runtime: &mut TuiRuntime, width: u16, height: u16) -> Buffer {
    let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .unwrap();
    terminal.backend().buffer().clone()
}

fn ground(runtime: &TuiRuntime) -> Ground {
    runtime.lua.registries.themes.lock().unwrap().ground()
}

const THEMES: &[&str] = &["rustbucket", "tokyo-night", "solarized-light"];

#[tokio::test]
async fn every_cell_stands_on_the_theme_and_none_on_the_terminal() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    for id in THEMES {
        run(&runtime, &format!("rb.ui.theme.set_theme('{id}')"));
        let ground = ground(&runtime);
        let (bg, fg) = (
            ground.bg.expect("palette bg"),
            ground.fg.expect("palette fg"),
        );
        let buffer = frame(&mut runtime, 80, 24);
        let mut on_base = 0;
        for cell in &buffer.content {
            assert_ne!(cell.bg, Color::Reset, "{id}: a cell on the terminal's bg");
            assert_ne!(cell.fg, Color::Reset, "{id}: a cell on the terminal's fg");
            on_base += usize::from(cell.bg == bg);
        }
        // Most of an idle screen is the bare ground.
        assert!(on_base * 2 > buffer.content.len(), "{id}: {on_base} cells");
        // The statusline row stands on it too: no strip of another color.
        let last = buffer.area.height - 1;
        let blank = (0..buffer.area.width)
            .map(|x| &buffer[(x, last)])
            .find(|cell| cell.symbol() == " ")
            .expect("a blank statusline cell");
        assert_eq!(blank.bg, bg, "{id}");
        assert_ne!(fg, bg);
    }
}

#[tokio::test]
async fn an_approval_card_a_picker_and_a_toast_stand_on_the_ground_too() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    run(&runtime, "rb.ui.theme.set_theme('solarized-light')");
    let no_reset = |buffer: &Buffer, what: &str, shows: &str| {
        let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(text.contains(shows), "{what}: {shows} not on screen");
        for (i, cell) in buffer.content.iter().enumerate() {
            assert_ne!(
                cell.bg,
                Color::Reset,
                "{what}: cell {i} on the terminal's bg"
            );
            assert_ne!(
                cell.fg,
                Color::Reset,
                "{what}: cell {i} on the terminal's fg"
            );
        }
    };
    run(&runtime, "rb.ui.notify({ text = 'a toast' })");
    runtime.pump_ui_effects().await.expect("pump");
    no_reset(&frame(&mut runtime, 80, 24), "toast", "a toast");
    run(
        &runtime,
        "rb.ui.picker.open({ title = 'P', items = { { label = 'one' }, { label = 'two' } }, \
         on_select = function() end })",
    );
    runtime.pump_ui_effects().await.expect("pump");
    no_reset(&frame(&mut runtime, 80, 24), "picker", "two");
    // The approval on a runtime of its own: an open picker holds it back.
    let (_dir, mut runtime, _rx) = make_runtime().await;
    run(&runtime, "rb.ui.theme.set_theme('solarized-light')");
    runtime
        .handle_server_event(rb_ipc::ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![super::chrome_tests::approval_item()],
            held_allow: vec![],
        })
        .await
        .unwrap();
    no_reset(&frame(&mut runtime, 80, 24), "approval", "run shell");
}

#[tokio::test]
async fn transparent_leaves_the_background_to_the_terminal() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    run(&runtime, "rb.ui.theme.set_theme('rustbucket')");
    runtime
        .lua
        .registries
        .themes
        .lock()
        .unwrap()
        .set_transparent(true);
    let ground = ground(&runtime);
    let bg = ground.bg.unwrap();
    let buffer = frame(&mut runtime, 80, 24);
    assert!(buffer.content.iter().all(|cell| cell.bg != bg));
    let reset = buffer
        .content
        .iter()
        .filter(|cell| cell.bg == Color::Reset)
        .count();
    assert!(reset * 2 > buffer.content.len(), "{reset} cells");
    // The foreground still comes from the theme.
    assert!(buffer.content.iter().all(|cell| cell.fg != Color::Reset));
}

#[test]
fn the_ground_pass_fills_resets_and_transparent_gives_base_back() {
    let base = Color::Rgb(1, 2, 3);
    let fg = Color::Rgb(9, 9, 9);
    let other = Color::Rgb(40, 40, 40);
    let area = Rect::new(0, 0, 3, 1);
    let seed = || {
        let mut buffer = Buffer::empty(area);
        buffer[(1, 0)].set_bg(base);
        buffer[(2, 0)].set_bg(other).set_fg(other);
        buffer
    };
    let opaque = Ground {
        bg: Some(base),
        fg: Some(fg),
        transparent: false,
    };
    let mut buffer = seed();
    paint_ground(&mut buffer, area, opaque);
    let bgs: Vec<Color> = buffer.content.iter().map(|c| c.bg).collect();
    assert_eq!(bgs, [base, base, other]);
    let fgs: Vec<Color> = buffer.content.iter().map(|c| c.fg).collect();
    assert_eq!(fgs, [fg, fg, other]);

    let mut buffer = seed();
    paint_ground(
        &mut buffer,
        area,
        Ground {
            transparent: true,
            ..opaque
        },
    );
    let bgs: Vec<Color> = buffer.content.iter().map(|c| c.bg).collect();
    // A style that named the palette's bg goes to the terminal; another bg stays.
    assert_eq!(bgs, [Color::Reset, Color::Reset, other]);

    // A ground with no colors changes nothing.
    let mut buffer = seed();
    paint_ground(&mut buffer, area, Ground::default());
    assert_eq!(buffer, seed());

    // Only the area is painted.
    let mut buffer = seed();
    paint_ground(&mut buffer, Rect::new(0, 0, 1, 1), opaque);
    assert_eq!(buffer[(0, 0)].bg, base);
    assert_eq!(buffer[(1, 0)].fg, Color::Reset);
}

#[tokio::test]
async fn a_window_paints_its_own_normal_and_else_the_ground() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    run(&runtime, "rb.ui.theme.set_theme('rustbucket')");
    let base = ground(&runtime).bg.unwrap();
    let normal = runtime
        .lua
        .registries
        .themes
        .lock()
        .unwrap()
        .to_ratatui_style("ui.normal")
        .bg
        .expect("ui.normal sets a background");
    run(
        &runtime,
        "rb.ui.win.open({ title = 'GROUND', width = 30, height = 6, backdrop = false, \
         render = function() return 'inside' end })",
    );
    runtime.pump_ui_effects().await.expect("pump");
    let buffer = frame(&mut runtime, 80, 24);
    // A blank cell well inside the window, and one well outside it.
    let shown: String = (0..80).map(|x| buffer[(x, 9)].symbol()).collect();
    assert!(shown.contains("GROUND"), "{shown}");
    let inside = &buffer[(50, 13)];
    assert_eq!(inside.symbol(), " ");
    assert_eq!(inside.bg, normal);
    assert_eq!(buffer[(70, 3)].bg, base);

    // A user override of `ui.normal` that sets no bg: the window stands on
    // the palette's bg.
    run(&runtime, "rb.ui.hl.set('ui.normal', { fg = '#ffffff' })");
    let buffer = frame(&mut runtime, 80, 24);
    assert_eq!(buffer[(50, 13)].bg, base);
    assert_eq!(buffer[(50, 13)].symbol(), " ");
}

#[test]
fn a_dim_backdrop_blends_the_ground_it_stands_on() {
    let mut themes = crate::theme::ThemeRegistry::default();
    let mut theme = crate::theme::UiTheme {
        id: "t".into(),
        ..Default::default()
    };
    let hex = |s: &str| crate::theme::UiColor::Hex(s.into());
    theme.palette.insert("bg".into(), hex("#646464"));
    theme.palette.insert("fg".into(), hex("#c8c8c8"));
    theme.styles.insert(
        "ui.backdrop".into(),
        crate::theme::UiStyle {
            bg: Some(hex("#000000")),
            ..Default::default()
        },
    );
    themes.register(theme).unwrap();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(2, 1)).unwrap();
    terminal
        .draw(|frame| {
            let area = frame.area();
            paint_backdrop(
                frame,
                area,
                &Backdrop::Dim(50),
                "ui.backdrop",
                None,
                &themes,
            );
        })
        .unwrap();
    let cell = &terminal.backend().buffer()[(0, 0)];
    assert_eq!(cell.bg, Color::Rgb(50, 50, 50));
    assert_eq!(cell.fg, Color::Rgb(100, 100, 100));

    // Transparent: a cell on the palette's bg is the terminal's, and stays so.
    themes.set_transparent(true);
    terminal
        .draw(|frame| {
            let area = frame.area();
            frame.buffer_mut()[(1, 0)].set_bg(Color::Rgb(100, 100, 100));
            paint_backdrop(
                frame,
                area,
                &Backdrop::Dim(50),
                "ui.backdrop",
                None,
                &themes,
            );
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    assert_eq!(buffer[(0, 0)].bg, Color::Reset);
    assert_eq!(buffer[(1, 0)].bg, Color::Reset);
}
