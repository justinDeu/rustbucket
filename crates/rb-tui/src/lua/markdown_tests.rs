//! Markdown and highlighting through the real UI stdlib: snapshots over the
//! corpus, streaming against final rendering, width invariants.
//!
//! Snapshots live in `src/markdown/snapshots`. Run with `BLESS=1` to
//! rewrite them, then read the diff.

use super::*;
use crate::markdown::tests::CORPUS;
use std::path::PathBuf;

pub(super) fn host() -> UiLuaHost {
    let host = UiLuaHost::new().expect("host");
    host.load_stdlib().expect("stdlib");
    host
}

/// Lua helpers shared by the tests. `dump` renders rows to text, with span
/// styles when asked, so a snapshot shows layout and styling.
pub(super) const PRELUDE: &str = r#"
    local md = rb.ui.markdown
    function dump(rows, styled)
      local out = {}
      for _, row in ipairs(rows) do
        if row.kind == "spacer" then
          out[#out + 1] = ""
        else
          local parts = {}
          for _, span in ipairs(row.spans) do
            if styled then
              parts[#parts + 1] = span.text .. "{" .. tostring(span.style) .. "}"
            else
              parts[#parts + 1] = span.text
            end
          end
          local text = table.concat(parts)
          if not styled then
            text = text:gsub("%s+$", "")
          end
          if styled and row.style then
            text = "[" .. row.style .. "] " .. text
          end
          out[#out + 1] = text
        end
      end
      return table.concat(out, "\n")
    end
    -- Layout with no cache involved.
    function fresh_rows(text, width)
      local rows = {}
      local parsed = md.parse(text, 0)
      for i, block in ipairs(parsed.blocks) do
        if i > 1 then rows[#rows + 1] = { kind = "spacer", height = 1 } end
        md.layout_block(block, width, { base = md.styles.body, depth = 0 }, rows)
      end
      return rows
    end
    function styles_used(rows)
      local seen, list = {}, {}
      local function note(style)
        if style and not seen[style] then
          seen[style] = true
          list[#list + 1] = style
        end
      end
      for _, row in ipairs(rows) do
        note(row.style)
        for _, span in ipairs(row.spans or {}) do note(span.style) end
      end
      return list
    end
    function max_width(rows)
      local widest = 0
      for _, row in ipairs(rows) do
        if row.kind == "line" then
          local w = 0
          for _, span in ipairs(row.spans) do w = w + rb.ui.text.width(span.text) end
          if w > widest then widest = w end
        end
      end
      return widest
    end
"#;

pub(super) fn run<T: mlua::FromLua>(host: &UiLuaHost, code: &str) -> T {
    host.lua
        .load(code)
        .eval::<T>()
        .unwrap_or_else(|e| panic!("lua failed: {e}\n{code}"))
}

fn render(host: &UiLuaHost, text: &str, width: usize, styled: bool) -> String {
    host.lua.globals().set("TEXT", text).unwrap();
    run(
        host,
        &format!("{PRELUDE}\nreturn dump(fresh_rows(TEXT, {width}), {styled})"),
    )
}

fn snapshot_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/markdown/snapshots")
}

fn assert_snapshot(name: &str, actual: &str) {
    let path = snapshot_dir().join(name);
    let actual = format!("{actual}\n");
    if std::env::var_os("BLESS").is_some() {
        std::fs::create_dir_all(snapshot_dir()).unwrap();
        std::fs::write(&path, &actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|_| panic!("missing snapshot {name}; run with BLESS=1"));
    assert!(
        expected == actual,
        "snapshot {name} differs. Run with BLESS=1 to update.\n--- expected\n{expected}\n--- actual\n{actual}"
    );
}

#[test]
fn corpus_layout_snapshots() {
    let host = host();
    for (name, text) in CORPUS {
        for width in [30, 60, 100] {
            let dump = render(&host, text, width, false);
            assert_snapshot(&format!("{name}.{width}.txt"), &dump);
        }
    }
}

#[test]
fn corpus_style_snapshots() {
    let host = host();
    for (name, text) in CORPUS {
        let dump = render(&host, text, 60, true);
        assert_snapshot(&format!("{name}.styles.txt"), &dump);
    }
}

#[test]
fn rows_never_exceed_the_width() {
    let host = host();
    for (name, text) in CORPUS {
        host.lua.globals().set("TEXT", *text).unwrap();
        for width in [20usize, 24, 33, 40, 60, 80, 120] {
            let widest: usize = run(
                &host,
                &format!("{PRELUDE}\nreturn max_width(fresh_rows(TEXT, {width}))"),
            );
            assert!(
                widest <= width,
                "{name} at width {width} has a row {widest} cells wide"
            );
        }
    }
}

/// Streaming a text in chunks gives, at every step, exactly what rendering
/// that prefix from scratch gives. The rows kept for finished blocks are the
/// leading rows of the final rendering and never change afterwards.
fn check_streaming(host: &UiLuaHost, text: &str, width: usize, chunk: usize) {
    host.lua.globals().set("TEXT", text).unwrap();
    let failure: Option<String> = run(
        host,
        &format!(
            r#"{PRELUDE}
            local width, chunk = {width}, {chunk}
            local first = {{ {{ text = "> ", style = "p" }} }}
            local rest = {{ {{ text = "  ", style = "p" }} }}
            local final = dump(md.prefix_rows(fresh_rows(TEXT, width), first, rest), true)
            local st = md.new_stream()
            local at = 0
            while at < #TEXT do
              at = math.min(#TEXT, at + chunk)
              while at < #TEXT do
                local b = TEXT:byte(at + 1)
                if b < 0x80 or b >= 0xC0 then break end
                at = at + 1
              end
              local prefix = TEXT:sub(1, at)
              local got = dump(md.stream_rows(st, prefix, width, first, rest), true)
              local want = dump(md.prefix_rows(fresh_rows(prefix, width), first, rest), true)
              if got ~= want then
                return "prefix of " .. at .. " bytes differs\n--- streamed\n" .. got .. "\n--- fresh\n" .. want
              end
              local kept = dump(st.rows, true)
              if final:sub(1, #kept) ~= kept then
                return "finished rows changed at " .. at .. " bytes\n--- kept\n" .. kept .. "\n--- final\n" .. final
              end
            end
            return nil
        "#
        ),
    );
    if let Some(failure) = failure {
        panic!("width {width}, chunk {chunk}: {failure}");
    }
}

#[test]
fn streaming_agrees_with_fresh_rendering_and_never_rewrites_finished_rows() {
    let host = host();
    for (name, text) in CORPUS {
        let chunks: &[usize] = if matches!(*name, "mixed" | "lists" | "code") {
            &[1, 9, 40]
        } else {
            &[13, 61]
        };
        for &chunk in chunks {
            check_streaming(&host, text, 48, chunk);
        }
        let _ = name;
    }
}

#[test]
fn a_growing_code_block_streams_like_a_fresh_one_and_keeps_its_complete_rows() {
    let host = host();
    let text = "intro\n\n```rust\nfn main() {\n    /* open\n    still */\n    let s = \"日本語日本語日本語\";\n    call(1, 2, 3, 4, 5, 6, 7, 8, 9, 10);\n}\n```\n\nmid\n\n```python\nx = 1\nprint(x)\n";
    for width in [14usize, 24, 48] {
        for chunk in [1usize, 5, 17] {
            check_streaming(&host, text, width, chunk);
        }
    }
    host.lua.globals().set("TEXT", text).unwrap();
    let reused: bool = run(
        &host,
        &format!(
            r#"{PRELUDE}
            local st = md.new_stream()
            local head = "```rust\nfn a() {{}}\nfn b() {{}}\nfn c"
            md.stream_rows(st, head, 40, {{}}, {{}})
            local kept = st.open_code.rows[1]
            md.stream_rows(st, head .. "() {{}}\nfn d", 40, {{}}, {{}})
            return kept ~= nil and rawequal(st.open_code.rows[1], kept) and st.open_code.lines == 3
        "#
        ),
    );
    assert!(
        reused,
        "the rows of complete lines should be kept between chunks"
    );
}

/// Cost of one streamed chunk with a long code block as the tail. Manual:
/// `cargo test --release --lib stream_chunk_cost -- --ignored --nocapture`
#[test]
#[ignore = "manual profiling harness; prints timings"]
fn stream_chunk_cost() {
    let host = host();
    for lines in [300usize, 1400] {
        let code: String = (0..lines)
            .map(|i| format!("    let value_{i} = compute(\"item {i}\", {i} * 2); // note\n"))
            .collect();
        host.lua
            .globals()
            .set(
                "TEXT",
                format!("intro\n\n```rust\nfn main() {{\n{code}}}\n```\n"),
            )
            .unwrap();
        let ms: f64 = run(
            &host,
            &format!(
                r#"{PRELUDE}
                local st = md.new_stream()
                local total, n = 0, 0
                local at = 0
                local warm = #TEXT - 800
                while at < #TEXT do
                  at = math.min(#TEXT, at + 8)
                  local t0 = os.clock()
                  md.stream_rows(st, TEXT:sub(1, at), 100, {{}}, {{}})
                  if at > warm then total = total + (os.clock() - t0); n = n + 1 end
                end
                return total / n * 1000
            "#
            ),
        );
        println!("{lines} line code block: {ms:.2} ms per chunk");
    }
}

#[test]
fn a_long_fence_info_string_is_cut_to_the_width() {
    let host = host();
    for (lang, width) in [
        ("averyveryveryverylonglanguagenamethatiswide", 33usize),
        ("日本語日本語日本語日本語日本語", 20),
    ] {
        host.lua
            .globals()
            .set("TEXT", format!("```{lang}\nx\n```"))
            .unwrap();
        let widest: usize = run(
            &host,
            &format!("{PRELUDE}\nreturn max_width(fresh_rows(TEXT, {width}))"),
        );
        assert!(
            widest <= width,
            "{lang} at {width}: a row {widest} cells wide"
        );
    }
}

#[test]
fn an_open_fence_renders_as_code_while_streaming() {
    let host = host();
    let dump = render(
        &host,
        "intro\n\n```rust\nfn main() {\n    let x = 1;",
        40,
        true,
    );
    assert!(!dump.contains("```"), "{dump}");
    assert!(dump.contains("markdown.code.block"), "{dump}");
    assert!(dump.contains("syntax.keyword"), "{dump}");
}

#[test]
fn unclosed_emphasis_stays_literal() {
    let host = host();
    let dump = render(&host, "an **unfinished and *half emphasis", 60, true);
    assert!(
        dump.contains("an **unfinished and *half emphasis"),
        "{dump}"
    );
    assert!(!dump.contains("markdown.strong"), "{dump}");
}

#[test]
fn a_closed_span_takes_its_style_the_moment_it_closes() {
    let host = host();
    let open = render(&host, "say **hello", 60, true);
    let closed = render(&host, "say **hello**", 60, true);
    assert!(!open.contains("markdown.strong"));
    assert!(closed.contains("hello{body+markdown.strong}"), "{closed}");
}

#[test]
fn tables_fit_the_width_wrap_cells_and_stay_aligned() {
    let host = host();
    let text = "| name | description |\n|---|---:|\n| alpha | a long description that cannot fit on one row of the panel |\n| beta | short |";
    for width in [30usize, 40, 80] {
        let dump = render(&host, text, width, false);
        let widths: Vec<usize> = dump.lines().map(crate::text::width).collect();
        assert!(
            widths.iter().all(|w| *w == widths[0]),
            "ragged table at {width}:\n{dump}"
        );
        assert!(widths[0] <= width, "table wider than {width}:\n{dump}");
    }
    let narrow = render(&host, text, 30, false);
    assert!(
        narrow.lines().count() > 6,
        "cells should wrap onto several rows:\n{narrow}"
    );
}

#[test]
fn a_table_too_narrow_to_draw_falls_back_to_labeled_rows() {
    let host = host();
    let dump = render(
        &host,
        "| first | second | third |\n|--|--|--|\n| a | b | c |",
        12,
        false,
    );
    assert!(!dump.contains('│'), "{dump}");
    assert!(dump.contains("first: a"), "{dump}");
    assert!(dump.contains("third: c"), "{dump}");
}

#[test]
fn wide_characters_keep_table_columns_aligned() {
    let host = host();
    let dump = render(
        &host,
        "| 名前 | 説明 |\n|---|---|\n| 日本語 | 全角文字 |\n| ab | 👍 |",
        60,
        false,
    );
    let widths: Vec<usize> = dump.lines().map(crate::text::width).collect();
    assert!(widths.iter().all(|w| *w == widths[0]), "{dump}");
}

#[test]
fn links_show_where_they_go_in_a_dim_target() {
    let host = host();
    let dump = render(
        &host,
        "[docs](https://example.com/d) and <https://example.com/a>",
        80,
        true,
    );
    assert!(dump.contains("docs{body+markdown.link}"), "{dump}");
    assert!(
        dump.contains(" (https://example.com/d){body+markdown.link.target}"),
        "{dump}"
    );
    assert_eq!(
        dump.matches("https://example.com/a").count(),
        1,
        "autolinks show no target: {dump}"
    );
}

#[test]
fn list_continuation_rows_hang_under_the_text() {
    let host = host();
    let dump = render(
        &host,
        "- a long item that must wrap around the narrow panel width here",
        24,
        false,
    );
    let rows: Vec<&str> = dump.lines().collect();
    assert!(rows.len() > 1);
    assert!(rows[0].starts_with("• a long"), "{dump}");
    for row in &rows[1..] {
        assert!(row.starts_with("  ") && !row.starts_with("   "), "{dump}");
    }
}

#[test]
fn cached_rows_are_shared_and_a_theme_change_misses() {
    let host = host();
    let same: bool = run(
        &host,
        "local a = rb.ui.markdown.rows('# one\\n\\ntwo', 40) \
         local b = rb.ui.markdown.rows('# one\\n\\ntwo', 40) \
         return rawequal(a, b)",
    );
    assert!(same, "a second call must hit the cache");
    let different_width: bool = run(
        &host,
        "return not rawequal(rb.ui.markdown.rows('# one', 40), rb.ui.markdown.rows('# one', 41))",
    );
    assert!(different_width);
    let after_theme: bool = run(
        &host,
        "local a = rb.ui.markdown.rows('# themed', 40) \
         rb.ui.theme.set_theme('one-light') \
         local b = rb.ui.markdown.rows('# themed', 40) \
         return not rawequal(a, b)",
    );
    assert!(after_theme, "rows are cached per theme");
}

#[test]
fn highlighting_covers_diff_blocks_and_unknown_languages_fall_back_to_plain_code() {
    let host = host();
    let dump = render(&host, "```diff\n-old\n+new\n```", 40, true);
    assert!(dump.contains("diff.del"), "{dump}");
    assert!(dump.contains("diff.ins"), "{dump}");
    let plain = render(&host, "```nosuchlang\nlet x = 1;\n```", 40, true);
    assert!(
        plain.contains("let x = 1;{markdown.code.block+markdown.code}"),
        "{plain}"
    );
}

fn panel(
    host: &UiLuaHost,
    messages: serde_json::Value,
    streaming: serde_json::Value,
    width: u32,
) -> RenderNode {
    let id = {
        let panels = host.registries.panels.lock().unwrap();
        panels
            .get("transcript")
            .unwrap()
            .renderer_id
            .clone()
            .unwrap()
    };
    host.call_panel_render(
        &id,
        serde_json::json!({
            "panel_id": "transcript",
            "area": { "width": width, "height": 600 },
            "scroll_offset": 0,
            "mode": "insert",
            "state": { "transcript": { "messages": messages, "streaming": streaming } }
        }),
    )
    .expect("panel render")
}

fn user(text: &str) -> serde_json::Value {
    serde_json::json!({ "id": "u1", "role": "User", "created_at": 1,
        "content": [{ "type": "text", "text": text }] })
}

fn assistant(id: &str, text: &str) -> serde_json::Value {
    serde_json::json!({ "id": id, "role": "Assistant", "created_at": 2,
        "content": [{ "type": "text", "text": text }] })
}

fn streaming(text: &str) -> serde_json::Value {
    serde_json::json!({ "text": text, "thinking": "", "tool_uses": [], "waiting": false })
}

fn idle() -> serde_json::Value {
    serde_json::json!({ "text": "", "thinking": "", "tool_uses": [], "waiting": false })
}

#[test]
fn streamed_text_renders_exactly_as_it_does_once_committed() {
    // The commit frame must not move anything: same rows, same styles.
    let host = host();
    for (name, text) in CORPUS {
        let live = panel(&host, serde_json::json!([user("go")]), streaming(text), 50);
        let committed = panel(
            &host,
            serde_json::json!([user("go"), assistant("a1", text)]),
            idle(),
            50,
        );
        assert_eq!(
            serde_json::to_value(&live).unwrap(),
            serde_json::to_value(&committed).unwrap(),
            "{name}: the streaming frame differs from the committed frame"
        );
    }
}

const STREAM_TEXT: &str =
    "# Title\n\nsome **bold** text and `code`\n\n- one\n- two\n\n```rust\nfn main() {}\n```\n";

fn assert_stream_matches_commit(host: &UiLuaHost, text: &str, what: &str) {
    let live = panel(host, serde_json::json!([user("go")]), streaming(text), 50);
    let committed = panel(
        host,
        serde_json::json!([user("go"), assistant("a1", text)]),
        idle(),
        50,
    );
    assert_eq!(
        serde_json::to_value(&live).unwrap(),
        serde_json::to_value(&committed).unwrap(),
        "{what}: the streaming frame differs from the committed frame"
    );
}

#[test]
fn streamed_text_follows_a_replaced_text_renderer() {
    let host = host();
    run::<mlua::Value>(
        &host,
        "rb.ui.renderer.replace('content.text', { render = function(block, ctx) \
           return { kind = 'text', text = block.text, style = 'body' } end })",
    );
    assert_stream_matches_commit(&host, STREAM_TEXT, "replaced renderer");
    let live = panel(
        &host,
        serde_json::json!([user("go")]),
        streaming(STREAM_TEXT),
        50,
    );
    let text = collect_text(&live);
    assert!(
        text.contains("# Title") && text.contains("**bold**"),
        "the stream laid out Markdown the renderer does not: {text}"
    );
    // Every chunk of the stream, not just the last.
    for end in (0..STREAM_TEXT.len()).filter(|i| STREAM_TEXT.is_char_boundary(*i)) {
        assert_stream_matches_commit(&host, &STREAM_TEXT[..end], "replaced renderer prefix");
    }
}

#[test]
fn streamed_text_over_the_markdown_cap_stays_plain_like_the_commit() {
    let host = host();
    run::<mlua::Value>(&host, "rb.ui.markdown.max_bytes = 64");
    let long = format!("# Title\n\n{}**bold**\n", "word ".repeat(30));
    assert!(long.len() > 64);
    assert_stream_matches_commit(&host, &long, "over the cap");
    let text = collect_text(&panel(
        &host,
        serde_json::json!([user("go")]),
        streaming(&long),
        50,
    ));
    assert!(
        text.contains("# Title") && text.contains("**bold**"),
        "{text}"
    );
    // Growing across the cap: every prefix agrees with its own commit.
    for end in (0..long.len())
        .step_by(7)
        .filter(|i| long.is_char_boundary(*i))
    {
        assert_stream_matches_commit(&host, &long[..end], "crossing the cap");
    }
}

#[test]
fn a_message_replaced_under_the_same_id_is_rendered_again() {
    let host = host();
    let first = panel(
        &host,
        serde_json::json!([assistant("same", "old words")]),
        idle(),
        40,
    );
    let second = panel(
        &host,
        serde_json::json!([assistant("same", "new words")]),
        idle(),
        40,
    );
    assert!(collect_text(&first).contains("old words"));
    let text = collect_text(&second);
    assert!(
        text.contains("new words") && !text.contains("old words"),
        "{text}"
    );
}

#[test]
fn a_renderer_that_errors_does_not_take_the_transcript_down() {
    let host = host();
    run::<mlua::Value>(
        &host,
        "rb.ui.renderer.replace('content.text', { render = function() error('boom') end })",
    );
    let node = panel(
        &host,
        serde_json::json!([assistant("a", "still **readable**")]),
        idle(),
        40,
    );
    assert!(collect_text(&node).contains("still **readable**"));
}

#[test]
fn a_replaced_text_renderer_changes_how_assistant_text_looks() {
    let host = host();
    run::<mlua::Value>(
        &host,
        "rb.ui.renderer.replace('content.text', { render = function(block, ctx) \
           return { kind = 'text', text = 'custom: ' .. block.text, style = 'body.dim' } end })",
    );
    let node = panel(
        &host,
        serde_json::json!([assistant("a", "hello")]),
        idle(),
        40,
    );
    assert!(
        collect_text(&node).contains("● custom: hello"),
        "{}",
        collect_text(&node)
    );
}

fn collect_text(node: &RenderNode) -> String {
    match node {
        RenderNode::Line(line) => {
            let mut s: String = line.spans.iter().map(|s| s.text.as_str()).collect();
            s.push('\n');
            s
        }
        RenderNode::Text(text) => format!("{}\n", text.text),
        RenderNode::VStack(stack) | RenderNode::HStack(stack) => {
            stack.children.iter().map(collect_text).collect()
        }
        RenderNode::Card(card) => card.children.iter().map(collect_text).collect(),
        _ => String::new(),
    }
}

fn styles_of(node: &RenderNode, out: &mut Vec<(String, Option<String>)>) {
    match node {
        RenderNode::Line(line) => {
            for span in &line.spans {
                out.push((span.text.clone(), span.style.clone()));
            }
        }
        RenderNode::VStack(stack) | RenderNode::HStack(stack) => {
            stack.children.iter().for_each(|c| styles_of(c, out))
        }
        RenderNode::Card(card) => card.children.iter().for_each(|c| styles_of(c, out)),
        _ => {}
    }
}

fn row_style_of(node: &RenderNode, needle: &str) -> Option<String> {
    match node {
        RenderNode::Line(line) => {
            let text: String = line.spans.iter().map(|s| s.text.as_str()).collect();
            text.contains(needle).then(|| line.style.clone()).flatten()
        }
        RenderNode::VStack(stack) | RenderNode::HStack(stack) => {
            stack.children.iter().find_map(|c| row_style_of(c, needle))
        }
        RenderNode::Card(card) => card.children.iter().find_map(|c| row_style_of(c, needle)),
        _ => None,
    }
}

fn tool_use_node(host: &UiLuaHost, block: serde_json::Value) -> RenderNode {
    host.call_renderer(
        "renderer.content.tool_use.render",
        block,
        serde_json::json!({ "tool_status": "ok" }),
    )
    .expect("tool_use render")
}

#[test]
fn edit_diffs_are_highlighted_by_file_extension_and_tinted_by_change() {
    let host = host();
    let payload = "@@edit_file@@\nsrc/a.rs +1 -1\n 1\tfn main() {\n-2\t    let x = 1;\n+2\t    let x = \"s\";\n 3\t}";
    let node = tool_use_node(
        &host,
        serde_json::json!({ "name": "edit_file", "id": "t1",
            "input": { "path": "src/a.rs" }, "preview": payload }),
    );
    let mut spans = Vec::new();
    styles_of(&node, &mut spans);
    let style_of = |text: &str| {
        spans
            .iter()
            .find(|(t, _)| t.trim() == text)
            .and_then(|(_, s)| s.clone())
    };
    assert_eq!(
        style_of("let").as_deref(),
        Some("syntax.keyword"),
        "{spans:?}"
    );
    assert!(
        style_of("\"s\"").is_some_and(|s| s.contains("syntax.string")),
        "{spans:?}"
    );
    assert_eq!(
        row_style_of(&node, "\"s\"").as_deref(),
        Some("diff.ins.line")
    );
    assert_eq!(
        row_style_of(&node, "let x = 1").as_deref(),
        Some("diff.del.line")
    );
    // Context rows are dimmed, not tinted.
    assert!(
        style_of("fn").is_some_and(|s| s.ends_with("+syntax.dim")),
        "{spans:?}"
    );
    assert_eq!(row_style_of(&node, "fn main"), None);
}

#[test]
fn edit_diffs_of_unknown_files_keep_the_plain_diff_colors() {
    let host = host();
    let payload = "@@edit_file@@\nnotes.zzz +1 -1\n-1\told\n+1\tnew";
    let node = tool_use_node(
        &host,
        serde_json::json!({ "name": "edit_file", "id": "t1",
            "input": { "path": "notes.zzz" }, "preview": payload }),
    );
    let mut spans = Vec::new();
    styles_of(&node, &mut spans);
    assert!(
        spans
            .iter()
            .any(|(t, s)| t == "new" && s.as_deref() == Some("diff.ins"))
    );
    assert_eq!(row_style_of(&node, "new"), None);
}

#[test]
fn write_previews_are_highlighted_by_file_extension() {
    let host = host();
    let node = tool_use_node(
        &host,
        serde_json::json!({ "name": "write_file", "id": "t2",
            "input": { "path": "x.py", "content": "def f():\n    return 1\n" } }),
    );
    let mut spans = Vec::new();
    styles_of(&node, &mut spans);
    assert!(
        spans
            .iter()
            .any(|(t, s)| t == "def" && s.as_deref() == Some("syntax.keyword")),
        "{spans:?}"
    );
    assert_eq!(
        row_style_of(&node, "return").as_deref(),
        Some("diff.ins.line")
    );
}

#[test]
fn text_helpers_measure_and_wrap_through_lua() {
    let host = host();
    let ok: bool = run(
        &host,
        r#"
        local text = rb.ui.text
        assert(text.width("日本語") == 6)
        assert(text.width("abc") == 3)
        local rows, widths = text.wrap({ { text = "ab cd", style = "s" }, "ef" }, 5)
        assert(#rows == 2 and #widths == 2)
        assert(rows[1][1].text == "ab" and rows[1][1].style == "s")
        assert(rows[2][1].text == "cd" and rows[2][2].text == "ef" and rows[2][2].style == nil)
        assert(widths[2] == 4)
        local plain = text.wrap_plain("aaa bbb", 3)
        assert(plain[1] == "aaa" and plain[2] == "bbb")
        local chars = text.wrap_plain("a  b", 2, { mode = "char" })
        assert(chars[1] == "a " and chars[2] == " b")
        assert(text.hash("x") == text.hash("x") and text.hash("x") ~= text.hash("y"))
        return true
        "#,
    );
    assert!(ok);
}

#[test]
fn highlight_helpers_tokenize_through_lua() {
    let host = host();
    let ok: bool = run(
        &host,
        r#"
        local hl = rb.ui.highlight
        local lines = hl.lines("rust", "fn main() {}\nlet n = 1;")
        assert(#lines == 2)
        assert(lines[1][1].text == "fn" and lines[1][1].group == "keyword")
        assert(hl.lines("nosuchlang", "x") == nil)
        assert(hl.language("rs") == "Rust")
        assert(hl.language("text") == nil)
        assert(hl.language_for_path("src/lib.rs") == "Rust")
        assert(hl.stream("rust", { "let a = 1;", "let b = 2;" })[2][1].group == "keyword")
        return true
        "#,
    );
    assert!(ok);
}

#[test]
fn a_shell_command_gets_distinct_styles_for_its_parts() {
    let host = host();
    let ok: bool = run(
        &host,
        r#"
        local cmd = 'cargo test -p rb-tui --lib 2>&1 | grep -E "fail|ok" > out.txt'
        local tokens = rb.ui.markdown.shell_tokens(rb.ui.highlight.lines("bash", cmd)[1])
        local text, styles, n = {}, {}, 0
        for _, token in ipairs(tokens) do
          text[#text + 1] = token.text
          local style = token.group and rb.ui.markdown.syntax_style(token.group) or "body"
          if not styles[style] then styles[style] = true; n = n + 1 end
        end
        assert(table.concat(text) == cmd, "tokens cover the command")
        assert(n >= 5, "distinct styles: " .. n)
        local function group_of(word)
          for _, token in ipairs(tokens) do
            if token.text:find(word, 1, true) then return token.group end
          end
        end
        local dump = {}
        for _, token in ipairs(tokens) do dump[#dump + 1] = token.text .. "=" .. tostring(token.group) end
        assert(group_of("cargo") == "function", "cargo " .. tostring(group_of("cargo")) .. " " .. table.concat(dump, "|"))
        assert(group_of("lib") == "option", "lib " .. tostring(group_of("lib")) .. " " .. table.concat(dump, "|"))
        assert(group_of("rb-tui") == "argument", "rb-tui " .. tostring(group_of("rb-tui")) .. " " .. table.concat(dump, "|"))
        assert(group_of("fail|ok") == "string", "fail|ok " .. tostring(group_of("fail|ok")) .. " " .. table.concat(dump, "|"))
        assert(group_of("|") == "operator", "| " .. tostring(group_of("|")) .. " " .. table.concat(dump, "|"))
        assert(group_of("out.txt") == "path", "out.txt " .. tostring(group_of("out.txt")) .. " " .. table.concat(dump, "|"))
        local nums = rb.ui.markdown.shell_tokens(rb.ui.highlight.lines("bash", "sleep 42 $HOME/x")[1])
        local seen = {}
        for _, token in ipairs(nums) do seen[token.text] = token.group end
        assert(seen["42"] == "number" and seen["$HOME"] == "envvar")
        return true
        "#,
    );
    assert!(ok);
}

fn snapshot_with(streaming: &str, extra: &str) -> crate::state::CachedSnapshot {
    let mut snapshot = crate::state::CachedSnapshot::default();
    snapshot.transcript.messages = vec![
        rb_ipc::TranscriptMessage::assistant_text("first"),
        rb_ipc::TranscriptMessage::assistant_text(extra),
    ];
    snapshot.transcript.streaming.text = streaming.to_string();
    snapshot
}

fn table_of(value: mlua::Value) -> mlua::Table {
    match value {
        mlua::Value::Table(t) => t,
        other => panic!("expected a table, got {other:?}"),
    }
}

#[test]
fn the_snapshot_table_is_reused_for_one_generation_and_rebuilt_for_the_next() {
    let host = host();
    let mut snapshot = snapshot_with("a", "second");
    snapshot.serialized();
    let first = table_of(host.snapshot_to_value(&snapshot, "⠋").unwrap());
    let again = table_of(host.snapshot_to_value(&snapshot, "⠋").unwrap());
    assert_eq!(first.to_pointer(), again.to_pointer());

    snapshot.daemon.status = "changed".into();
    snapshot.serialized();
    let next = table_of(host.snapshot_to_value(&snapshot, "⠋").unwrap());
    assert_ne!(first.to_pointer(), next.to_pointer());
}

#[test]
fn a_streamed_chunk_converts_only_what_changed() {
    let host = host();
    let mut snapshot = snapshot_with("a", "second");
    snapshot.serialized();
    let before = table_of(host.snapshot_to_value(&snapshot, "⠋").unwrap());
    let before_transcript: mlua::Table = before.get("transcript").unwrap();
    let before_messages: mlua::Table = before_transcript.get("messages").unwrap();

    snapshot.transcript.streaming.text = "a bit more".into();
    snapshot.serialized();
    let after = table_of(host.snapshot_to_value(&snapshot, "⠋").unwrap());
    let after_transcript: mlua::Table = after.get("transcript").unwrap();
    let after_messages: mlua::Table = after_transcript.get("messages").unwrap();
    let streaming: mlua::Table = after_transcript.get("streaming").unwrap();

    assert_eq!(
        before_messages.to_pointer(),
        after_messages.to_pointer(),
        "the unchanged transcript keeps its Lua table"
    );
    assert_eq!(streaming.get::<String>("text").unwrap(), "a bit more");
    assert_ne!(
        before_transcript.to_pointer(),
        after_transcript.to_pointer()
    );

    // A change to the messages themselves converts them again.
    snapshot
        .transcript
        .messages
        .push(rb_ipc::TranscriptMessage::assistant_text("third"));
    snapshot.serialized();
    let last = table_of(host.snapshot_to_value(&snapshot, "⠋").unwrap());
    let last_transcript: mlua::Table = last.get("transcript").unwrap();
    let last_messages: mlua::Table = last_transcript.get("messages").unwrap();
    assert_eq!(last_messages.raw_len(), 3);
}

#[test]
fn partial_reuse_always_agrees_with_a_full_conversion() {
    let host = host();
    let mut snapshot = snapshot_with("", "second");
    for step in 0..6 {
        match step % 3 {
            0 => snapshot.transcript.streaming.text.push_str("chunk "),
            1 => snapshot.daemon.status = format!("status {step}"),
            _ => snapshot
                .transcript
                .messages
                .push(rb_ipc::TranscriptMessage::assistant_text(format!(
                    "m{step}"
                ))),
        }
        snapshot.serialized();
        let partial = host.snapshot_to_value(&snapshot, "⠋").unwrap();
        let full = host.json_to_value(snapshot.json().unwrap()).unwrap();
        let to_json = |v: mlua::Value| -> serde_json::Value { lua_value_to_json_serde(v).unwrap() };
        let mut partial = to_json(partial);
        // `snapshot_to_value` adds the frame fields the runtime owns
        // (`state.ui.spinner`, patched per tick) and the state's identity
        // stamp (`id`, `_rev`, `v`, what the surface caches hash), which a
        // plain conversion of the JSON does not have.
        let partial_obj = partial.as_object_mut().unwrap();
        partial_obj.remove("ui");
        partial_obj.remove("id");
        partial_obj.remove("_rev");
        partial_obj.remove("v");
        assert_eq!(partial, to_json(full), "step {step}");
    }
}

#[test]
fn very_deep_nesting_still_fits_the_width() {
    let host = host();
    let quote = format!("{}deep words that need to wrap here", "> ".repeat(30));
    let list: String = (0..30)
        .map(|i| format!("{}- item {i}\n", "  ".repeat(i)))
        .collect();
    for text in [quote, list] {
        for width in [20usize, 40, 60] {
            host.lua.globals().set("TEXT", text.as_str()).unwrap();
            let widest: usize = run(
                &host,
                &format!("{PRELUDE}\nreturn max_width(fresh_rows(TEXT, {width}))"),
            );
            assert!(widest <= width + 2, "width {width}: widest row {widest}");
        }
    }
}

#[test]
fn a_text_past_the_size_cap_is_shown_plain() {
    let host = host();
    run::<mlua::Value>(&host, "rb.ui.markdown.max_bytes = 64");
    let long = format!("# heading\n\n{}", "word ".repeat(40));
    let node = panel(
        &host,
        serde_json::json!([assistant("big", &long)]),
        idle(),
        60,
    );
    let text = collect_text(&node);
    assert!(
        text.contains("# heading"),
        "plain text keeps the markup: {text}"
    );
}

#[test]
fn a_new_stream_that_opens_with_the_same_words_does_not_reuse_stale_rows() {
    // Same first 40 bytes, same length, different later blocks. State from the
    // first text must not leak into the second.
    let host = host();
    let ok: bool = run(
        &host,
        &format!(
            r#"{PRELUDE}
            local first = {{ {{ text = "> " }} }}
            local rest = {{ {{ text = "  " }} }}
            local head = "I will check the file and report back.\n\n"
            local a = head .. "alpha one\n\nalpha two\n\nalpha three\n\nalpha four"
            local b = head .. "bravo one\n\nbravo two\n\nbravo three\n\nbravo four"
            assert(#a == #b)
            local st = md.new_stream()
            md.stream_rows(st, a, 40, first, rest)
            local got = dump(md.stream_rows(st, b, 40, first, rest), true)
            local want = dump(md.prefix_rows(fresh_rows(b, 40), first, rest), true)
            assert(got == want, got .. "\n---\n" .. want)
            -- And a longer text with the same head.
            local c = b .. "\n\nbravo five"
            local st2 = md.new_stream()
            md.stream_rows(st2, a, 40, first, rest)
            local got2 = dump(md.stream_rows(st2, c, 40, first, rest), true)
            assert(got2 == dump(md.prefix_rows(fresh_rows(c, 40), first, rest), true))
            return true
            "#
        ),
    );
    assert!(ok);
}

#[test]
fn tiny_widths_never_error_and_lose_no_text() {
    let host = host();
    for (name, text) in CORPUS {
        host.lua.globals().set("TEXT", *text).unwrap();
        for width in 1..=12usize {
            let rows: usize = run(
                &host,
                &format!("{PRELUDE}\nreturn #fresh_rows(TEXT, {width})"),
            );
            assert!(rows > 0, "{name} at width {width} rendered nothing");
        }
    }
    // Plain prose loses no character at any width.
    let prose = "alpha beta gamma delta epsilon";
    for width in 1..=12usize {
        let dump = render(&host, prose, width, false);
        let squeezed: String = dump.split_whitespace().collect();
        assert_eq!(
            squeezed,
            prose.split_whitespace().collect::<String>(),
            "width {width}"
        );
    }
}
