//! `/inspect` end to end: the crosshair, the grid a frame records while it
//! runs, the float's keys, and the rule the whole design turns on — that an
//! ordinary frame builds no grid at all.

use super::tests::make_runtime;
use super::*;
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::backend::TestBackend;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[tokio::test]
async fn an_ordinary_frame_builds_no_grid() {
    // The contract of the recording: it exists only while `/inspect` runs.
    // Counting the grids the thread builds, a frame with the inspection off
    // must build none — the painter's recording calls fall through the
    // thread-local `Option` and allocate nothing.
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
    let before = super::inspection::grids_built();
    for _ in 0..3 {
        terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    }
    assert_eq!(
        super::inspection::grids_built(),
        before,
        "a frame without an inspection must not build a grid"
    );
}

#[tokio::test]
async fn the_crosshair_places_itself_and_records_the_frame() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.inspection_toggle();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    let inspect = runtime.surface.inspection.as_ref().expect("inspecting");
    assert_eq!(
        (inspect.x, inspect.y),
        (40, 12),
        "the crosshair starts centered"
    );
    let grid = inspect.grid.as_ref().expect("the frame recorded a grid");
    // A cell the input panel covers carries at least its border's paint.
    let input = runtime
        .render_cache
        .areas
        .get("input")
        .copied()
        .expect("the input panel is on screen");
    let mut named = 0;
    for y in input.top()..input.bottom() {
        for x in input.left()..input.right() {
            for paint in grid.at(x, y) {
                if paint.style.is_some() {
                    named += 1;
                }
            }
        }
    }
    assert!(named > 0, "the input panel's paints are in the grid");

    // The movement keys move, clamped to the screen.
    for _ in 0..50 {
        runtime.handle_inspect_key(key(KeyCode::Char('j')));
    }
    let inspect = runtime.surface.inspection.as_ref().expect("inspecting");
    assert_eq!(inspect.y, 23, "the crosshair stops at the last row");
    runtime.handle_inspect_key(key(KeyCode::Char('k')));
    let inspect = runtime.surface.inspection.as_ref().expect("inspecting");
    assert_eq!(inspect.y, 22);

    // Leaving ends the inspection, and the next frame builds no grid.
    runtime.handle_inspect_key(key(KeyCode::Esc));
    assert!(runtime.surface.inspection.is_none());
    let before = super::inspection::grids_built();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    assert_eq!(super::inspection::grids_built(), before);
}

#[tokio::test]
async fn enter_opens_the_float_and_esc_closes_it_before_leaving() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.inspection_toggle();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    let cell = {
        let inspect = runtime.surface.inspection.as_ref().unwrap();
        (inspect.x, inspect.y)
    };
    runtime.handle_inspect_key(key(KeyCode::Enter));
    assert!(
        runtime.surface.inspection.as_ref().unwrap().float.is_some(),
        "Enter opens the float"
    );
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    let screen: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(
        screen.contains(&format!("inspect {},{}", cell.0, cell.1)),
        "the float names the cell: {screen}"
    );
    // The float scrolls, then Esc closes it, then Esc leaves.
    runtime.handle_inspect_key(key(KeyCode::Char('j')));
    assert!(runtime.surface.inspection.as_ref().unwrap().float.is_some());
    runtime.handle_inspect_key(key(KeyCode::Esc));
    assert!(
        runtime.surface.inspection.as_ref().unwrap().float.is_none(),
        "the first Esc closes the float"
    );
    assert!(
        runtime.surface.inspection.is_some(),
        "the inspection itself stays"
    );
    runtime.handle_inspect_key(key(KeyCode::Esc));
    assert!(
        runtime.surface.inspection.is_none(),
        "the second Esc leaves"
    );
}

#[test]
fn a_tagged_node_attributes_its_paints_to_its_hook() {
    // The painter's grid: a subtree a hook wrapper tagged (`src`) paints as
    // that hook's, style by style; a sibling outside the tag paints as the
    // runtime's.
    use crate::render_tree::{RenderNode, TaggedNode, TextNode};
    let node = RenderNode::VStack(crate::render_tree::StackNode {
        id: None,
        children: vec![
            RenderNode::Tagged(TaggedNode {
                src: "demo.card[shell] (plugin:demo)".to_string(),
                child: Box::new(RenderNode::Text(TextNode {
                    id: None,
                    text: "hooked".to_string(),
                    style: Some("ui.inspect.accent".to_string()),
                    fg: None,
                    bg: None,
                    min_width: None,
                    caret: false,
                })),
            }),
            RenderNode::Text(TextNode {
                id: None,
                text: "plain".to_string(),
                style: Some("ui.inspect.text".to_string()),
                fg: None,
                bg: None,
                min_width: None,
                caret: false,
            }),
        ],
        gap: 0,
        constraints: Vec::new(),
    });
    let mut terminal = ratatui::Terminal::new(TestBackend::new(40, 4)).unwrap();
    super::inspection::begin_grid(40, 4);
    terminal
        .draw(|frame| crate::runtime::render::render_node_into(node, frame, frame.area()))
        .unwrap();
    let grid = super::inspection::end_grid().expect("the grid");
    let hooked = grid.at(0, 0);
    assert!(
        hooked.iter().any(|paint| {
            paint.src.as_deref() == Some("demo.card[shell] (plugin:demo)")
                && paint.style.as_deref() == Some("ui.inspect.accent")
        }),
        "the tagged row is the hook's: {hooked:?}"
    );
    let plain = grid.at(0, 1);
    assert!(
        plain.iter().all(|paint| paint.src.is_none()),
        "the sibling row stays the runtime's: {plain:?}"
    );
    assert!(
        plain
            .iter()
            .any(|paint| paint.style.as_deref() == Some("ui.inspect.text")),
        "the sibling's style is named: {plain:?}"
    );
}

#[tokio::test]
async fn a_question_wins_the_keyboard_over_the_inspection() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.inspection_toggle();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    runtime
        .handle_server_event(ServerEvent::Question {
            question: rb_schema::question::Question {
                id: "q-1".to_string(),
                session_id: Some("s-1".to_string()),
                kind: rb_schema::question::QuestionKind::Trust,
                title: "Trust the workspace /work/shop?".to_string(),
                body: "This workspace has project code.".to_string(),
                options: vec![
                    rb_schema::question::QuestionOption::new("trust", "Trust and load it"),
                    rb_schema::question::QuestionOption::new("skip", "Not now"),
                ],
                default: "skip".to_string(),
                source: None,
                fields: Vec::new(),
                url: None,
                items: Vec::new(),
            },
        })
        .await
        .unwrap();
    // The question card is native safety UI: its keys come first, and the
    // inspection keeps its crosshair where it was.
    runtime.handle_key(key(KeyCode::Char('j'))).await.unwrap();
    let inspect = runtime
        .surface
        .inspection
        .as_ref()
        .expect("still inspecting");
    assert_eq!(inspect.y, 12, "the crosshair did not move");
    assert!(
        runtime.surface.inspection.is_some(),
        "the question does not end the inspection"
    );
}

fn screen_text(terminal: &ratatui::Terminal<TestBackend>) -> String {
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect()
}

fn trust_question() -> rb_schema::question::Question {
    rb_schema::question::Question {
        id: "q-2".to_string(),
        session_id: Some("s-1".to_string()),
        kind: rb_schema::question::QuestionKind::Trust,
        title: "Trust the workspace /work/shop?".to_string(),
        body: "This workspace has project code.".to_string(),
        options: vec![
            rb_schema::question::QuestionOption::new("trust", "Trust and load it"),
            rb_schema::question::QuestionOption::new("skip", "Not now"),
        ],
        default: "skip".to_string(),
        source: None,
        fields: Vec::new(),
        url: None,
        items: Vec::new(),
    }
}

#[tokio::test]
async fn a_question_card_stays_visible_over_the_inspection() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.inspection_toggle();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    runtime.handle_inspect_key(key(KeyCode::Enter));
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    assert!(screen_text(&terminal).contains("inspect 40,12"));
    runtime
        .handle_server_event(ServerEvent::Question {
            question: trust_question(),
        })
        .await
        .unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    let screen = screen_text(&terminal);
    assert!(
        screen.contains("Trust the workspace"),
        "the card that owns the keys is not painted over: {screen}"
    );
    assert!(
        !screen.contains("inspect 40,12"),
        "the float waits under the card: {screen}"
    );
}

#[tokio::test]
async fn an_approval_card_stays_visible_over_the_inspection() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.inspection_toggle();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    runtime.handle_inspect_key(key(KeyCode::Enter));
    super::approval_card_tests::ask(
        &mut runtime,
        vec![super::approval_card_tests::shell_item("sh-1")],
    )
    .await;
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    let screen = screen_text(&terminal);
    assert!(
        screen.contains("cargo nextest"),
        "the approval card is not painted over: {screen}"
    );
    assert!(
        !screen.contains("inspect 40,12"),
        "the float waits under the card: {screen}"
    );
}

#[tokio::test]
async fn ctrl_c_leaves_the_inspection() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.inspection_toggle();
    runtime.handle_inspect_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(runtime.surface.inspection.is_none());
    // A plain `c` is not a way out.
    runtime.inspection_toggle();
    runtime.handle_inspect_key(key(KeyCode::Char('c')));
    assert!(runtime.surface.inspection.is_some());
}

fn text_node(text: &str, style: Option<&str>) -> crate::render_tree::TextNode {
    crate::render_tree::TextNode {
        id: None,
        text: text.to_string(),
        style: style.map(str::to_string),
        fg: None,
        bg: None,
        min_width: None,
        caret: false,
    }
}

fn line_of(spans: Vec<crate::render_tree::TextNode>) -> crate::render_tree::RenderNode {
    crate::render_tree::RenderNode::Line(crate::render_tree::LineNode {
        id: None,
        spans,
        style: None,
        align: Default::default(),
        fill: None,
    })
}

fn draw_node(node: crate::render_tree::RenderNode, w: u16, h: u16) {
    let mut terminal = ratatui::Terminal::new(TestBackend::new(w, h)).unwrap();
    terminal
        .draw(|frame| crate::runtime::render::render_node_into(node, frame, frame.area()))
        .unwrap();
}

fn recorded(node: crate::render_tree::RenderNode, w: u16, h: u16) -> super::inspection::StyleGrid {
    super::inspection::begin_grid(w, h);
    draw_node(node, w, h);
    super::inspection::end_grid().expect("the grid")
}

#[test]
fn an_ordinary_frame_never_enters_a_recording_path() {
    use crate::render_tree::*;
    let nodes = || {
        vec![
            line_of(vec![text_node("a", Some("ui.inspect.text"))]),
            RenderNode::Table(TableNode {
                id: None,
                headers: vec![text_node("h", None)],
                rows: vec![vec![text_node("c", None)]],
                style: None,
                widths: Vec::new(),
            }),
            RenderNode::Tree(TreeNode {
                id: None,
                label: text_node("root", None),
                children: Vec::new(),
                expanded: true,
            }),
        ]
    };
    let before = super::inspection::record_path_entered();
    for node in nodes() {
        draw_node(node, 20, 5);
    }
    assert_eq!(
        super::inspection::record_path_entered(),
        before,
        "nothing records, so no recording loop runs"
    );
    let _ = recorded(
        RenderNode::VStack(StackNode {
            id: None,
            children: nodes(),
            gap: 0,
            constraints: Vec::new(),
        }),
        20,
        8,
    );
    assert!(
        super::inspection::record_path_entered() >= before + 3,
        "a recorded frame runs the line, table and tree loops"
    );
}

#[test]
fn a_span_with_only_fg_or_bg_still_records_them() {
    use crate::render_tree::*;
    let mut span = text_node("ab", None);
    span.fg = Some("#ff0000".into());
    span.bg = Some("#00ff00".into());
    let grid = recorded(line_of(vec![span.clone()]), 10, 1);
    let paints = grid.at(0, 0);
    assert!(
        paints
            .iter()
            .any(|p| p.fg.as_deref() == Some("#ff0000") && p.bg.as_deref() == Some("#00ff00")),
        "a line span's overrides are recorded: {paints:?}"
    );
    let grid = recorded(RenderNode::Text(span), 10, 1);
    let paints = grid.at(0, 0);
    assert!(
        paints.iter().any(|p| p.fg.as_deref() == Some("#ff0000")),
        "a text node's overrides are recorded: {paints:?}"
    );
}

#[test]
fn a_span_with_a_tab_records_at_the_cleaned_offset() {
    let grid = recorded(
        line_of(vec![
            text_node("a\tb", Some("ui.inspect.dim")),
            text_node("Z", Some("ui.inspect.accent")),
        ]),
        10,
        1,
    );
    let style_at = |x| {
        grid.at(x, 0)
            .iter()
            .filter_map(|p| p.style.clone())
            .collect::<Vec<_>>()
    };
    assert!(
        style_at(5).contains(&"ui.inspect.dim".to_string()),
        "the cleaned text (a, four blanks, b) is six cells wide: {:?}",
        style_at(5)
    );
    assert!(
        style_at(6).contains(&"ui.inspect.accent".to_string()),
        "the next span starts after it: {:?}",
        style_at(6)
    );
}

#[test]
fn a_float_inside_a_tagged_subtree_keeps_its_attribution() {
    use crate::render_tree::*;
    let float = RenderNode::Float(FloatNode {
        id: None,
        anchor: Default::default(),
        x: 0,
        y: 0,
        width: FloatDim::Cells(6),
        height: FloatDim::Cells(1),
        z: 0,
        clear: true,
        child: Box::new(RenderNode::Text(text_node(
            "FLOAT",
            Some("ui.inspect.accent"),
        ))),
        style: None,
    });
    let grid = recorded(
        RenderNode::Tagged(TaggedNode {
            src: "demo.row (user)".into(),
            child: Box::new(float),
        }),
        20,
        5,
    );
    let mut found = false;
    for y in 0..5 {
        for x in 0..20 {
            found |= grid.at(x, y).iter().any(|p| {
                p.src.as_deref() == Some("demo.row (user)")
                    && p.style.as_deref() == Some("ui.inspect.accent")
            });
        }
    }
    assert!(found, "the float's paint carries the tag of its subtree");
}

#[tokio::test]
async fn a_replacements_own_paint_is_reported_as_a_replacement() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime
        .lua
        .eval_json(
            r#"
        rb.ui.surface.define("demo", {
          version = 3, groups = { "part" }, option = {},
          hooks = { row = "row" }, replace = true,
        })
        rb.ui.replace("demo", { show = function() return { text = "r" } end })
        return true
    "#,
        )
        .unwrap();
    runtime.inspection_toggle();
    super::inspection::begin_grid(80, 24);
    super::inspection::push_src("demo (user)");
    super::inspection::styled(
        Some("ui.inspect.text"),
        ratatui::layout::Rect::new(0, 0, 4, 1),
    );
    super::inspection::pop_src();
    let grid = super::inspection::end_grid();
    let inspect = runtime.surface.inspection.as_mut().unwrap();
    inspect.grid = grid;
    inspect.x = 0;
    inspect.y = 0;
    let report: String = runtime
        .inspect_cell_report(ratatui::layout::Position::new(0, 0))
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        report.contains("replacement of demo by user"),
        "report: {report}"
    );
    assert!(!report.contains("unknown hook"), "report: {report}");
}

#[tokio::test]
async fn an_autocomplete_replacements_popup_is_tagged_for_the_inspection() {
    let (_dir, runtime, _rx) = make_runtime().await;
    runtime
        .lua
        .eval_json(
            r#"
        rb.ui.replace("autocomplete", { show = function() return { text = "picked" } end })
        return true
    "#,
        )
        .unwrap();
    let call = crate::lua::AcPopupCall {
        rev: 1,
        items: &[],
        selected: 0,
        query: "z",
        anchor: (0, 0),
        width: 20,
        opening: true,
    };
    let drawn = runtime.lua.ac_popup(&call).expect("the replacement drew");
    let crate::lua::AcPopupDraw::Node(node) = drawn else {
        panic!("a node");
    };
    let src = node.src().map(str::to_string);
    assert!(
        src.as_deref()
            .is_some_and(|src| src.starts_with("autocomplete (")),
        "the popup carries the replacement's identity: {src:?}"
    );
}
