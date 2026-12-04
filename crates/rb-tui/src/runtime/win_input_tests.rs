//! The shared editor, the field store and the `input` node from a window and
//! a panel (design 5.3.1).

use super::*;
use crate::runtime::CommandResult;
use crate::runtime::tests::make_runtime;
use crate::runtime::{KeyCode, KeyEvent, KeyModifiers, TuiRuntime};
use ratatui::backend::TestBackend;
use unicode_segmentation::UnicodeSegmentation;

// --- the editor ----------------------------------------------------------------

#[test]
fn edits_go_by_grapheme_and_words_by_whitespace() {
    // "e" + combining acute is one grapheme.
    let mut text = "cafe\u{301} ok".to_string();
    let mut cur = 6; // after the accent
    assert!(edit::delete_before(&mut text, &mut cur));
    assert_eq!((text.as_str(), cur), ("caf ok", 3));
    let mut text = "a👍🏽b".to_string();
    assert_eq!(edit::next_grapheme(&text, 1), 1 + "👍🏽".len());
    assert_eq!(edit::prev_grapheme(&text, 1 + "👍🏽".len()), 1);
    let mut cur = 1;
    assert!(edit::delete_at(&mut text, &mut cur));
    assert_eq!(text, "ab");

    let text = "one  two three";
    assert_eq!(edit::word_left(text, text.len()), 9);
    assert_eq!(edit::word_left(text, 9), 5);
    assert_eq!(edit::word_left(text, 5), 0);
    assert_eq!(edit::word_right(text, 0), 3);
    assert_eq!(edit::word_right(text, 3), 8);
    assert_eq!(edit::word_left("hello world", 11), 6);
    assert_eq!(edit::word_left("hello", 0), 0);

    let mut text = "one two".to_string();
    let mut cur = 4;
    assert!(edit::delete_word_after(&mut text, &mut cur));
    assert_eq!(text, "one ");
    let mut text = "ab\ncd\nef".to_string();
    let mut cur = 4;
    assert!(edit::kill_to_line_start(&mut text, &mut cur));
    assert_eq!((text.as_str(), cur), ("ab\nd\nef", 3));
    assert!(edit::kill_to_line_end(&mut text, &mut cur));
    assert_eq!(text, "ab\n\nef");
    assert!(!edit::kill_to_line_end(&mut text, &mut cur));
}

fn chord(key: &str, ctrl: bool, alt: bool, shift: bool) -> KeyChord {
    KeyChord {
        key: key.into(),
        ctrl,
        alt,
        shift,
    }
}

#[test]
fn the_editor_key_table() {
    use EditKey::*;
    let k = |key, c, a, s| edit_key(&chord(key, c, a, s));
    assert_eq!(k("a", false, false, false), Some(Insert('a')));
    assert_eq!(k("a", false, false, true), Some(Insert('A')));
    assert_eq!(k("space", false, false, false), Some(Insert(' ')));
    assert_eq!(k("a", true, false, false), Some(Home));
    assert_eq!(k("e", true, false, false), Some(End));
    assert_eq!(k("w", true, false, false), Some(DeleteWordBefore));
    assert_eq!(k("backspace", false, true, false), Some(DeleteWordBefore));
    assert_eq!(k("b", false, true, false), Some(WordLeft));
    assert_eq!(k("left", true, false, false), Some(WordLeft));
    assert_eq!(k("d", false, true, false), Some(DeleteWordAfter));
    assert_eq!(k("u", true, false, false), Some(KillStart));
    assert_eq!(k("k", true, false, false), Some(KillEnd));
    assert_eq!(k("enter", false, false, false), Some(Submit));
    assert_eq!(k("enter", false, false, true), Some(Newline));
    assert_eq!(k("j", true, false, false), Some(Newline));
    assert_eq!(k("up", false, false, false), Some(Up));
    for (key, c) in [
        ("tab", false),
        ("n", true),
        ("p", true),
        ("esc", false),
        ("pagedown", false),
    ] {
        assert_eq!(k(key, c, false, false), None, "{key} routes on");
    }
}

// --- fields --------------------------------------------------------------------

fn node(id: &str) -> InputNode {
    InputNode {
        id: Some(id.into()),
        default: None,
        prompt: None,
        placeholder: None,
        multiline: false,
        min_height: 1,
        max_height: 8,
        focus: false,
        history: None,
        secret: false,
        max_bytes: 65536,
        style: None,
        prompt_style: None,
        placeholder_style: None,
    }
}

/// A store with `n` declared and painted as the active field of window 1.
fn store_with(n: InputNode, width: u16) -> (Arc<Mutex<InputStore>>, FieldOwner) {
    let store = Arc::new(Mutex::new(InputStore::default()));
    let owner = FieldOwner::Win(1);
    paint_node(&store, &owner, n, width, 4);
    (store, owner)
}

/// Paint `n` in `owner`'s scope. The rows drawn and the cursor cell.
fn paint_node(
    store: &Arc<Mutex<InputStore>>,
    owner: &FieldOwner,
    n: InputNode,
    width: u16,
    height: u16,
) -> (Vec<String>, Option<Position>) {
    let (rows, cell) = paint_cells(store, owner, n, width, height);
    let rows = rows
        .into_iter()
        .map(|row| row.concat().trim_end().to_string())
        .collect();
    (rows, cell)
}

/// Paint `n` as `paint_node` does, one symbol per cell: a wide grapheme
/// covers the cell after it, which reads back as a blank.
fn paint_cells(
    store: &Arc<Mutex<InputStore>>,
    owner: &FieldOwner,
    n: InputNode,
    width: u16,
    height: u16,
) -> (Vec<Vec<String>>, Option<Position>) {
    let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
    let mut cell = None;
    terminal
        .draw(|frame| {
            let area = frame.area();
            let themes = ThemeRegistry::default();
            let ((), c) = paint_scope(store, owner.clone(), || paint(n, frame, area, &themes));
            cell = c;
        })
        .unwrap();
    let buffer = terminal.backend().buffer().clone();
    let rows = (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect()
        })
        .collect();
    (rows, cell)
}

/// Whether the cell at `x` of `row` shows anything: a symbol of its own, or
/// the right half of a wide grapheme in a cell before it.
fn covered(row: &[String], x: usize) -> bool {
    row[x] != " " || row[..x].iter().enumerate().any(|(y, s)| y + cells(s) > x)
}

/// A row as `paint_node` reads it back: every cell a wide grapheme covers
/// but its first shows as a blank.
fn spread(text: &str) -> String {
    let mut out = String::new();
    for g in text.graphemes(true) {
        out.push_str(g);
        out.push_str(&" ".repeat(cells(g).saturating_sub(1)));
    }
    out.trim_end().to_string()
}

fn keys(store: &Arc<Mutex<InputStore>>, owner: &FieldOwner, list: &[EditKey]) -> Vec<Outcome> {
    list.iter()
        .map(|k| {
            store
                .lock()
                .unwrap()
                .key(owner, *k)
                .map(|(o, _)| o)
                .unwrap()
        })
        .collect()
}

fn value(store: &Arc<Mutex<InputStore>>, owner: &FieldOwner, id: &str) -> (String, usize) {
    let s = store.lock().unwrap();
    let f = s.field(owner, id).unwrap();
    (f.value.clone(), f.cursor)
}

#[test]
fn default_seeds_once_and_typing_survives_a_new_default() {
    let mut n = node("q");
    n.default = Some("ab".into());
    let (store, owner) = store_with(n.clone(), 20);
    keys(&store, &owner, &[EditKey::Insert('c')]);
    n.default = Some("zz".into());
    let (rows, cell) = paint_node(&store, &owner, n, 20, 1);
    assert_eq!(rows[0], "abc");
    assert_eq!(cell, Some(Position::new(3, 0)));
}

#[test]
fn single_line_scrolls_to_keep_the_cursor_and_draws_the_prompt() {
    let mut n = node("q");
    n.prompt = Some("> ".into());
    n.default = Some("abcdefghij".into());
    let (store, owner) = store_with(n.clone(), 8);
    let (rows, cell) = paint_node(&store, &owner, n.clone(), 8, 1);
    // 6 cells of text: the cursor after "j" sits in the last one.
    assert_eq!(rows[0], "> fghij");
    assert_eq!(cell, Some(Position::new(7, 0)));
    keys(&store, &owner, &[EditKey::Home]);
    let (rows, cell) = paint_node(&store, &owner, n, 8, 1);
    assert_eq!(rows[0], "> abcdef");
    assert_eq!(cell, Some(Position::new(2, 0)));
}

#[test]
fn slice_cells_pads_a_wide_grapheme_the_offset_cuts() {
    // The offset lands inside 漢 (cells 0-1): the cell it still covers shows
    // as a space, so 字 keeps the column it has in the text.
    assert_eq!(slice_cells("漢字", 0, 2), "漢");
    assert_eq!(slice_cells("漢字", 1, 3), " 字");
    assert_eq!(slice_cells("漢字", 1, 1), " ");
    assert_eq!(slice_cells("a👍🏽b", 2, 3), " b");
    assert_eq!(slice_cells("a👍🏽b", 0, 8), "a👍🏽b");
    // A grapheme the right edge cuts is dropped, not half drawn.
    assert_eq!(slice_cells("漢字", 1, 2), " ");
    assert_eq!(slice_cells("a漢", 0, 2), "a");
}

#[test]
fn a_scroll_offset_inside_a_wide_grapheme_keeps_the_cursor_on_the_text() {
    // Two-cell graphemes typed past the edge: on even widths the scroll
    // offset lands inside the first visible grapheme. Padding it keeps the
    // text in its column, so the cursor sits directly after it.
    for width in [8u16, 9, 10, 40] {
        let half = usize::from(width) / 2 + 4;
        let texts = [
            ("cjk", "漢".repeat(half)),
            ("emoji", "👍🏽".repeat(half)),
            ("mixed", "a漢👍🏽x".repeat(12)),
        ];
        for (name, text) in texts {
            let mut n = node("q");
            n.default = Some(text);
            let store = Arc::new(Mutex::new(InputStore::default()));
            let owner = FieldOwner::Win(1);
            let (rows, cell) = paint_cells(&store, &owner, n, width, 1);
            let cell = cell.expect("{name}: a cursor was drawn");
            assert_eq!(
                cell,
                Position::new(width - 1, 0),
                "{name}, width {width}: the cursor takes the last cell"
            );
            assert!(
                covered(&rows[0], usize::from(cell.x) - 1),
                "{name}, width {width}: no blank between the text and the cursor"
            );
        }
    }
    // The cut grapheme itself: 8 漢 in 8 cells scroll to cell 9, inside the
    // first one, whose covered cell shows as a blank.
    let mut n = node("q");
    n.default = Some("漢".repeat(8));
    let store = Arc::new(Mutex::new(InputStore::default()));
    let owner = FieldOwner::Win(1);
    let (rows, cell) = paint_cells(&store, &owner, n, 8, 1);
    assert_eq!(rows[0][0], " ", "the cut half of the first 漢 is a blank");
    assert_eq!(rows[0][1], "漢");
    assert_eq!(cell, Some(Position::new(7, 0)));
    assert!(covered(&rows[0], 6));
}

#[test]
fn placeholder_shows_while_empty_and_secret_masks() {
    let mut n = node("q");
    n.placeholder = Some("type here".into());
    let (store, owner) = store_with(n.clone(), 20);
    assert_eq!(
        paint_node(&store, &owner, n.clone(), 20, 1).0[0],
        "type here"
    );
    n.secret = true;
    keys(
        &store,
        &owner,
        &[EditKey::Insert('k'), EditKey::Insert('é')],
    );
    let (rows, cell) = paint_node(&store, &owner, n, 20, 1);
    assert_eq!(rows[0], "**");
    assert_eq!(cell, Some(Position::new(2, 0)));
    assert_eq!(value(&store, &owner, "q").0, "ké");
}

#[test]
fn multiline_wraps_moves_by_row_and_grows_to_max_height() {
    let mut n = node("m");
    n.multiline = true;
    n.max_height = 3;
    n.default = Some("one\ntwo\nthree\nfour".into());
    let (store, owner) = store_with(n.clone(), 10);
    let height = measure_scope(&store, owner.clone(), || preferred_height(&n, 10));
    assert_eq!(height, 3, "four rows clamp to max_height");
    // Up keeps the column: from the end of "four" to after "thre".
    let out = keys(
        &store,
        &owner,
        &[
            EditKey::Up,
            EditKey::End,
            EditKey::Newline,
            EditKey::Insert('x'),
        ],
    );
    assert_eq!(
        out,
        [
            Outcome::Handled,
            Outcome::Handled,
            Outcome::Changed,
            Outcome::Changed
        ]
    );
    assert_eq!(value(&store, &owner, "m").0, "one\ntwo\nthree\nx\nfour");
    let (rows, cell) = paint_node(&store, &owner, n, 10, 3);
    assert_eq!(rows, ["three", "x", "four"]);
    assert_eq!(cell, Some(Position::new(1, 1)));
}

#[test]
fn up_and_down_recall_history_and_give_the_draft_back() {
    let mut n = node("h");
    n.history = Some("test.ring".into());
    let (store, owner) = store_with(n.clone(), 20);
    for word in ["first", "second"] {
        store
            .lock()
            .unwrap()
            .set(owner.clone(), "h", word.into(), None);
        let (o, ev) = store.lock().unwrap().key(&owner, EditKey::Submit).unwrap();
        assert_eq!(
            (o, ev.kind, ev.value.as_str()),
            (Outcome::Submit, "submit", word)
        );
    }
    // A repeat is not kept twice.
    store.lock().unwrap().key(&owner, EditKey::Submit);
    assert_eq!(
        store.lock().unwrap().history("test.ring"),
        ["first", "second"]
    );
    store
        .lock()
        .unwrap()
        .set(owner.clone(), "h", "draft".into(), None);
    let out = keys(&store, &owner, &[EditKey::Up, EditKey::Up, EditKey::Up]);
    assert_eq!(out, [Outcome::Changed, Outcome::Changed, Outcome::Handled]);
    assert_eq!(value(&store, &owner, "h").0, "first");
    keys(&store, &owner, &[EditKey::Down, EditKey::Down]);
    assert_eq!(value(&store, &owner, "h").0, "draft");
    // With no history the key is not the field's.
    let (store, owner) = store_with(node("plain"), 20);
    assert_eq!(keys(&store, &owner, &[EditKey::Up]), [Outcome::NotMine]);
}

#[test]
fn paste_is_one_edit_one_line_unless_multiline_and_refused_past_max_bytes() {
    let mut n = node("p");
    n.max_bytes = 8;
    let (store, owner) = store_with(n.clone(), 20);
    let ev = store.lock().unwrap().paste(&owner, "a\r\nb\tc").unwrap();
    assert_eq!((ev.kind, ev.value.as_str()), ("change", "a b c"));
    assert!(store.lock().unwrap().paste(&owner, "toolong").is_none());
    assert_eq!(value(&store, &owner, "p").0, "a b c");
    let mut n = node("p");
    n.multiline = true;
    let (store, owner) = store_with(n, 20);
    let ev = store.lock().unwrap().paste(&owner, "a\r\nb\x1bc").unwrap();
    assert_eq!(ev.value, "a\nbc");
}

#[test]
fn set_before_the_first_draw_folds_when_the_node_declares_one_line() {
    let store = Arc::new(Mutex::new(InputStore::default()));
    let owner = FieldOwner::Win(1);
    store
        .lock()
        .unwrap()
        .set(owner.clone(), "q", "x\r\ny\tz".into(), None);
    assert_eq!(
        value(&store, &owner, "q").0,
        "x\ny\tz",
        "the raw value waits for the node"
    );
    let (rows, cell) = paint_node(&store, &owner, node("q"), 20, 1);
    assert_eq!(rows[0], "x y z");
    assert_eq!(cell, Some(Position::new(5, 0)));
    let (out, ev) = store.lock().unwrap().key(&owner, EditKey::Submit).unwrap();
    assert_eq!(
        (out, ev.kind, ev.value.as_str()),
        (Outcome::Submit, "submit", "x y z"),
        "submit delivers what was painted"
    );
    // A node that declares multiline keeps the line break.
    store
        .lock()
        .unwrap()
        .set(owner.clone(), "m", "x\ny".into(), None);
    let mut n = node("m");
    n.multiline = true;
    paint_node(&store, &owner, n, 20, 1);
    assert_eq!(value(&store, &owner, "m").0, "x\ny");
}

#[test]
fn set_before_the_first_draw_caps_at_the_nodes_max_bytes() {
    let store = Arc::new(Mutex::new(InputStore::default()));
    let owner = FieldOwner::Win(1);
    let mut n = node("m");
    n.max_bytes = 64;
    // 30 漢 are 90 bytes; the cap of 64 cuts inside the 22nd, so 21 stay.
    store
        .lock()
        .unwrap()
        .set(owner.clone(), "m", "漢".repeat(30), None);
    assert_eq!(value(&store, &owner, "m").0.len(), 90, "raw until declared");
    let (rows, cell) = paint_node(&store, &owner, n, 100, 1);
    let capped = "漢".repeat(21);
    assert_eq!(capped.len(), 63, "cut on a char boundary");
    assert_eq!(value(&store, &owner, "m").0, capped);
    assert_eq!(rows[0], spread(&capped));
    assert_eq!(cell, Some(Position::new(cells(&capped) as u16, 0)));
    let (_, ev) = store.lock().unwrap().key(&owner, EditKey::Submit).unwrap();
    assert_eq!(ev.value, capped, "submit delivers what was painted");
    // A set on a drawn field is capped the same way.
    store
        .lock()
        .unwrap()
        .set(owner.clone(), "m", format!("{}z", "漢".repeat(30)), None);
    assert_eq!(value(&store, &owner, "m").0, capped);
}

#[test]
fn focus_picks_the_active_field_else_the_first_painted() {
    let store = Arc::new(Mutex::new(InputStore::default()));
    let owner = FieldOwner::Panel("p".into());
    let mut b = node("b");
    let paint_two = |b: InputNode| {
        let mut terminal = ratatui::Terminal::new(TestBackend::new(10, 2)).unwrap();
        terminal
            .draw(|frame| {
                let themes = ThemeRegistry::default();
                paint_scope(&store, owner.clone(), || {
                    paint(node("a"), frame, Rect::new(0, 0, 10, 1), &themes);
                    paint(b, frame, Rect::new(0, 1, 10, 1), &themes);
                });
            })
            .unwrap();
    };
    paint_two(b.clone());
    assert_eq!(store.lock().unwrap().active(&owner), Some("a"));
    b.focus = true;
    paint_two(b);
    assert_eq!(store.lock().unwrap().active(&owner), Some("b"));
    assert_eq!(store.lock().unwrap().cancel(&owner).unwrap().id, "b");
}

#[test]
fn outside_a_scope_the_node_paints_its_default_without_state() {
    let mut n = node("x");
    n.default = Some("seed".into());
    let mut terminal = ratatui::Terminal::new(TestBackend::new(10, 1)).unwrap();
    terminal
        .draw(|frame| {
            let area = frame.area();
            paint(n, frame, area, &ThemeRegistry::default());
        })
        .unwrap();
    assert_eq!(terminal.backend().buffer()[(0, 0)].symbol(), "s");
}

// --- from a window and a panel ---------------------------------------------------

fn run(runtime: &TuiRuntime, source: &str) {
    runtime
        .lua
        .raw()
        .load(source)
        .exec()
        .unwrap_or_else(|e| panic!("{source}: {e}"));
}

fn eval(runtime: &TuiRuntime, source: &str) -> serde_json::Value {
    runtime.lua.eval_json(source).expect(source)
}

/// Draw a frame: the screen text and the terminal cursor.
fn draw(runtime: &mut TuiRuntime) -> (String, Position) {
    let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .unwrap();
    let buffer = terminal.backend().buffer().clone();
    let text = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    let cursor = ratatui::backend::Backend::get_cursor_position(terminal.backend_mut()).unwrap();
    (text, cursor)
}

async fn press(runtime: &mut TuiRuntime, event: KeyEvent) {
    runtime.handle_key(event).await.expect("key");
    runtime.pump_ui_effects().await.expect("pump");
}

fn ch(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

const PROMPT_WIN: &str = r#"
    events, renders = {}, 0
    id = rb.ui.win.open({
      title = "ask", width = 40, height = 3,
      keys = { q = "close", ["<Tab>"] = function() tabbed = true end },
      render = function()
        renders = renders + 1
        return { kind = "input", id = "q", prompt = "> ", placeholder = "name", history = "spec.ask" }
      end,
      on_input = function(ctx, ev)
        events[#events + 1] = ev.kind .. ":" .. ev.value .. ":" .. ev.cursor
        if ev.kind == "submit" then rb.ui.field.set(ctx.id, ev.id, "") end
      end,
    })
"#;

#[tokio::test]
async fn typing_in_a_window_edits_the_host_field_without_a_render() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    run(&runtime, PROMPT_WIN);
    runtime.pump_ui_effects().await.unwrap();
    let (text, _) = draw(&mut runtime);
    assert!(text.contains("> name"), "{text}");
    for c in "qa".chars() {
        press(&mut runtime, ch(c)).await;
    }
    press(&mut runtime, key(KeyCode::Left)).await;
    press(&mut runtime, ch('é')).await;
    let (text, cursor) = draw(&mut runtime);
    assert!(text.contains("> qéa"), "q types instead of closing: {text}");
    let info = eval(&runtime, "return rb.ui.win.info(id)");
    let inner_x = info["inner"]["x"].as_u64().unwrap() as u16;
    assert_eq!(cursor.x, inner_x + 4, "the cursor sits after the é");
    assert_eq!(
        eval(&runtime, "return renders"),
        1,
        "keys repaint the cached node"
    );
    assert_eq!(
        eval(&runtime, "return rb.ui.field.get(id, 'q')"),
        serde_json::json!({ "value": "qéa", "cursor": 3 })
    );
    press(&mut runtime, key(KeyCode::Tab)).await;
    assert_eq!(
        eval(&runtime, "return tabbed"),
        true,
        "a window key for a non-printable chord wins"
    );
    runtime.handle_paste("!\n").await.unwrap();
    runtime.pump_ui_effects().await.unwrap();
    press(&mut runtime, key(KeyCode::Enter)).await;
    assert_eq!(
        eval(&runtime, "return events"),
        serde_json::json!([
            "change:q:1",
            "change:qa:2",
            "change:qéa:3",
            "change:qé! a:5",
            "submit:qé! a:5"
        ])
    );
    let (text, _) = draw(&mut runtime);
    assert!(text.contains("> name"), "set cleared it: {text}");
    press(&mut runtime, key(KeyCode::Up)).await;
    assert_eq!(
        eval(&runtime, "return rb.ui.field.get(id, 'q').value"),
        "qé! a"
    );
    assert_eq!(
        runtime.surface.input.text, "",
        "nothing reached the main input"
    );
}

#[tokio::test]
async fn esc_cancels_then_closes_unless_unbound_and_close_drops_the_field() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    run(&runtime, PROMPT_WIN);
    runtime.pump_ui_effects().await.unwrap();
    draw(&mut runtime);
    press(&mut runtime, ch('x')).await;
    press(&mut runtime, key(KeyCode::Esc)).await;
    assert_eq!(
        eval(&runtime, "return events"),
        serde_json::json!(["change:x:1", "cancel:x:1"])
    );
    assert_eq!(runtime.window_count(), 0);
    assert!(
        runtime
            .lua
            .registries
            .inputs
            .lock()
            .unwrap()
            .field(&FieldOwner::Win(1), "q")
            .is_none()
    );

    run(
        &runtime,
        r#"
        cancels = 0
        id2 = rb.ui.win.open({ keys = { ["<Esc>"] = false },
          render = function() return { kind = "input", id = "f" } end,
          on_input = function(_, ev) if ev.kind == "cancel" then cancels = cancels + 1 end end })
        "#,
    );
    runtime.pump_ui_effects().await.unwrap();
    draw(&mut runtime);
    press(&mut runtime, key(KeyCode::Esc)).await;
    assert_eq!(eval(&runtime, "return cancels"), 1);
    assert_eq!(runtime.window_count(), 1, "Esc = false keeps it open");
}

#[tokio::test]
async fn an_approval_parks_the_field_and_the_value_survives() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    run(&runtime, PROMPT_WIN);
    runtime.pump_ui_effects().await.unwrap();
    draw(&mut runtime);
    press(&mut runtime, ch('a')).await;
    runtime.surface.mode = "approval".into();
    runtime
        .snapshot
        .approval
        .batch
        .push(crate::state::ApprovalRequestView {
            approval_id: "a-1".into(),
            tool_name: "shell".into(),
            ..Default::default()
        });
    runtime.handle_paste("zz").await.unwrap();
    assert_eq!(eval(&runtime, "return rb.ui.field.get(id, 'q').value"), "a");
    runtime.snapshot.approval.batch.clear();
    runtime.surface.mode = "insert".into();
    press(&mut runtime, ch('b')).await;
    assert_eq!(
        eval(&runtime, "return rb.ui.field.get(id, 'q').value"),
        "ab"
    );
}

#[tokio::test]
async fn a_focused_panel_takes_typing_into_its_input() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let _panel = rig_focused_field_panel(&mut runtime).await;
    press(&mut runtime, ch('a')).await;
    press(&mut runtime, ch('b')).await;
    let (text, cursor) = draw(&mut runtime);
    assert!(text.lines().any(|l| l.starts_with("/ab")), "{text}");
    assert_eq!(cursor, Position::new(3, 0));
    assert_eq!(
        eval(&runtime, "return got"),
        serde_json::json!(["filter:change:a", "filter:change:ab"])
    );
    assert_eq!(runtime.surface.input.text, "");
    assert_eq!(
        eval(&runtime, "return rb.ui.field.get('filter', 'f').value"),
        "ab"
    );
}

/// Register a panel that holds the keyboard with an `input` field on it, put
/// it on screen with the focus, and paint the field active. Returns the Lua
/// chunk's file (kept alive by the caller's tempdir).
async fn rig_focused_field_panel(runtime: &mut TuiRuntime) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("panel.lua");
    std::fs::write(
        &path,
        r#"
        rb.ui.panel.register("filter", {
          captures_keys = true,
          render = function() return { kind = "input", id = "f", prompt = "/" } end,
          on_input = function(ctx, ev) got[#got + 1] = ctx.panel .. ":" .. ev.kind .. ":" .. ev.value end,
        })
        got = {}
        rb.ui.layout.replace("with_filter", { root = { direction = "vertical", children = {
          { panel = "filter", height = 1 }, { panel = "transcript", grow = 1 }, { panel = "input", height = 3 } } } })
        rb.ui.layout.activate("with_filter")
        "#,
    )
    .unwrap();
    runtime.lua.run_test_file(&path).unwrap();
    runtime.pump_ui_effects().await.unwrap();
    draw(runtime);
    run(runtime, r#"rb.ui.focus.panel("filter")"#);
    runtime.pump_ui_effects().await.unwrap();
    draw(runtime);
    dir
}

#[tokio::test]
async fn a_focused_field_parks_for_the_modes_that_own_every_key() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let _panel = rig_focused_field_panel(&mut runtime).await;
    // Sanity: the panel's field holds the keys.
    press(&mut runtime, ch('a')).await;
    assert_eq!(
        eval(&runtime, "return rb.ui.field.get('filter', 'f').value"),
        "a"
    );

    // Code-block selection owns every key: j moves the highlight and Enter
    // copies, instead of typing into the field and submitting it.
    runtime.surface.mode_before_approval = Some("insert".into());
    runtime.surface.mode = "codeblock".into();
    runtime.surface.code_block_selection = Some(crate::state::CodeBlockSelection {
        blocks: vec![("rust".into(), "one".into()), ("lua".into(), "two".into())],
        highlight_index: 0,
    });
    press(&mut runtime, ch('j')).await;
    assert_eq!(
        runtime
            .surface
            .code_block_selection
            .as_ref()
            .unwrap()
            .highlight_index,
        1,
        "j moves the code-block highlight"
    );
    press(&mut runtime, key(KeyCode::Enter)).await;
    assert_eq!(
        runtime.surface.mode, "insert",
        "Enter copies and leaves the mode"
    );
    assert!(runtime.surface.code_block_selection.is_none());
    assert_eq!(
        eval(&runtime, "return rb.ui.field.get('filter', 'f').value"),
        "a",
        "the field took none of it"
    );
    assert_eq!(
        eval(&runtime, "return got"),
        serde_json::json!(["filter:change:a"]),
        "no submit fired"
    );

    // Search mode types into its own query, not into the field.
    runtime.surface.mode = "search".into();
    press(&mut runtime, ch('q')).await;
    assert_eq!(runtime.surface.search_input, "q");
    assert_eq!(
        eval(&runtime, "return rb.ui.field.get('filter', 'f').value"),
        "a"
    );
    runtime.surface.mode = "insert".into();
}

#[tokio::test]
async fn a_paste_while_observing_lands_in_a_focused_field_not_the_steer_draft() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.snapshot.runs.by_id.insert(
        "child".into(),
        serde_json::json!({"status":"running","alias":"c"}),
    );
    runtime
        .apply_command_result(CommandResult::UiAction("agent.open.child".into()))
        .await
        .unwrap();
    // A window with a field (the /keys shape) over the child's view.
    run(
        &runtime,
        r#"wid = rb.ui.win.open({ name = "keys", render = function()
            return { kind = "input", id = "f", prompt = "/" } end })"#,
    );
    runtime.pump_ui_effects().await.unwrap();
    draw(&mut runtime);
    // Typing filters the field, and a paste lands there too instead of in
    // the steer draft under it.
    press(&mut runtime, ch('k')).await;
    runtime.handle_paste("past").await.unwrap();
    runtime.pump_ui_effects().await.unwrap();
    assert_eq!(
        eval(&runtime, "return rb.ui.field.get(wid, 'f').value"),
        "kpast"
    );
    assert_eq!(
        runtime.surface.input.text, "",
        "the steer draft took nothing"
    );
    // With the window closed, the paste goes to the child's draft as before.
    press(&mut runtime, key(KeyCode::Esc)).await;
    assert_eq!(runtime.window_count(), 0);
    runtime.handle_paste("note").await.unwrap();
    assert_eq!(runtime.surface.input.text, "note");
}

#[tokio::test]
async fn field_calls_check_their_owner_and_value() {
    let (_dir, runtime, _rx) = make_runtime().await;
    let err = runtime
        .lua
        .raw()
        .load(r#"rb.ui.field.set(99, "q", "x")"#)
        .exec()
        .unwrap_err()
        .to_string();
    assert!(err.contains("rb.ui.field.set: no window 99"), "{err}");
    let err = runtime
        .lua
        .raw()
        .load(r#"rb.ui.field.get("nope", "q")"#)
        .exec()
        .unwrap_err()
        .to_string();
    assert!(err.contains("no panel \"nope\""), "{err}");
    run(
        &runtime,
        r#"w = rb.ui.win.open({ render = function() return { kind = "input", id = "q", default = "d" } end })
           rb.ui.field.set(w, "q", "set first", 3)"#,
    );
    assert_eq!(
        eval(&runtime, "return rb.ui.field.get(w, 'q')"),
        serde_json::json!({ "value": "set first", "cursor": 3 }),
        "set before the first frame wins over default"
    );
}
