use super::*;

/// The Markdown corpus shared with the Lua snapshot tests.
pub(crate) const CORPUS: &[(&str, &str)] = &[
    ("headings", include_str!("corpus/headings.md")),
    ("inline", include_str!("corpus/inline.md")),
    ("lists", include_str!("corpus/lists.md")),
    ("code", include_str!("corpus/code.md")),
    ("quotes", include_str!("corpus/quotes.md")),
    ("tables", include_str!("corpus/tables.md")),
    ("unicode", include_str!("corpus/unicode.md")),
    ("mixed", include_str!("corpus/mixed.md")),
    ("html", include_str!("corpus/html.md")),
];

fn inline_text(runs: &[Inline]) -> String {
    runs.iter().map(|r| r.text.as_str()).collect()
}

fn only(src: &str) -> Block {
    let mut blocks = parse_blocks(src);
    assert_eq!(blocks.len(), 1, "expected one block in {src:?}: {blocks:?}");
    blocks.remove(0)
}

#[test]
fn headings_carry_their_level() {
    match only("### Title with `code`") {
        Block::Heading { level, inlines } => {
            assert_eq!(level, 3);
            assert_eq!(inline_text(&inlines), "Title with code");
            assert!(inlines.iter().any(|r| r.code && r.text == "code"));
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        only("Setext\n======"),
        Block::Heading { level: 1, .. }
    ));
}

#[test]
fn inline_formatting_flags_nest() {
    let Block::Paragraph { inlines } = only("a **b *c* d** ~~e~~ `f`") else {
        panic!()
    };
    let by_text = |t: &str| inlines.iter().find(|r| r.text == t).unwrap().clone();
    assert!(by_text("b ").bold && !by_text("b ").italic);
    assert!(by_text("c").bold && by_text("c").italic);
    assert!(by_text("e").strike);
    assert!(by_text("f").code);
}

#[test]
fn soft_breaks_stay_line_breaks() {
    let Block::Paragraph { inlines } = only("one\ntwo\\\nthree") else {
        panic!()
    };
    assert_eq!(inline_text(&inlines), "one\ntwo\nthree");
}

#[test]
fn unclosed_emphasis_stays_literal() {
    let Block::Paragraph { inlines } = only("an **open and *half") else {
        panic!()
    };
    assert_eq!(inline_text(&inlines), "an **open and *half");
    assert!(inlines.iter().all(|r| !r.bold && !r.italic));
}

#[test]
fn links_show_a_target_only_when_the_text_differs() {
    let Block::Paragraph { inlines } = only("[docs](https://e.com/d) and <https://e.com/a>") else {
        panic!()
    };
    let docs = inlines.iter().find(|r| r.text == "docs").unwrap();
    assert_eq!(docs.href.as_deref(), Some("https://e.com/d"));
    assert_eq!(docs.href_after.as_deref(), Some("https://e.com/d"));
    let auto = inlines
        .iter()
        .find(|r| r.text == "https://e.com/a")
        .unwrap();
    assert!(auto.href.is_some() && auto.href_after.is_none());
}

#[test]
fn bare_urls_become_links_without_their_punctuation() {
    let Block::Paragraph { inlines } =
        only("go to https://example.com/a_b, then (see https://e.com/x_(y)).")
    else {
        panic!()
    };
    let urls: Vec<_> = inlines.iter().filter_map(|r| r.href.as_deref()).collect();
    assert_eq!(urls, ["https://example.com/a_b", "https://e.com/x_(y)"]);
    assert_eq!(
        inline_text(&inlines),
        "go to https://example.com/a_b, then (see https://e.com/x_(y))."
    );
}

#[test]
fn urls_inside_code_are_not_linked() {
    let Block::Paragraph { inlines } = only("run `curl https://e.com/x` now") else {
        panic!()
    };
    assert!(inlines.iter().all(|r| r.href.is_none()));
}

#[test]
fn images_show_their_alt_text_and_target() {
    let Block::Paragraph { inlines } = only("see ![a diagram](https://e.com/d.png) here") else {
        panic!()
    };
    let image = inlines.iter().find(|r| r.image).unwrap();
    assert_eq!(image.text, "a diagram");
    assert_eq!(image.href, None, "alt text is not link text");
    assert_eq!(image.href_after.as_deref(), Some("https://e.com/d.png"));
    let Block::Paragraph { inlines } = only("![](https://e.com/d.png)") else {
        panic!()
    };
    assert_eq!(inlines[0].text, "image");
}

#[test]
fn task_markers_survive_loose_lists() {
    let Block::List { items, tight, .. } = only(
        "- [ ] open

- [x] done

- plain",
    ) else {
        panic!()
    };
    assert!(!tight);
    assert_eq!(items[0].task, Some(false));
    assert_eq!(items[1].task, Some(true));
    assert_eq!(items[2].task, None);
    assert!(
        items[0]
            .blocks
            .iter()
            .all(|b| !matches!(b, Block::Paragraph { inlines } if inlines.is_empty())),
        "{items:?}"
    );
}

#[test]
fn fenced_code_keeps_language_and_text() {
    match only("```Rust,ignore\nfn a() {}\n\n```") {
        Block::Code { lang, text } => {
            assert_eq!(lang.as_deref(), Some("rust"));
            assert_eq!(text, "fn a() {}\n");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn unterminated_fence_is_code() {
    match only("```rust\nfn main() {\n    let x = 1;") {
        Block::Code { lang, text } => {
            assert_eq!(lang.as_deref(), Some("rust"));
            assert_eq!(text, "fn main() {\n    let x = 1;");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn lists_know_order_start_tightness_and_tasks() {
    match only("3. a\n4. b") {
        Block::List {
            ordered,
            start,
            tight,
            items,
        } => {
            assert!(ordered && tight);
            assert_eq!(start, 3);
            assert_eq!(items.len(), 2);
        }
        other => panic!("{other:?}"),
    }
    match only("- a\n\n- b") {
        Block::List { tight, .. } => assert!(!tight),
        other => panic!("{other:?}"),
    }
    match only("- [ ] open\n- [x] done") {
        Block::List { items, .. } => {
            assert_eq!(items[0].task, Some(false));
            assert_eq!(items[1].task, Some(true));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn nested_lists_sit_inside_their_item() {
    let Block::List { items, .. } = only("- a\n  - b\n  - c\n- d") else {
        panic!()
    };
    assert_eq!(items.len(), 2);
    assert!(matches!(items[0].blocks[0], Block::Paragraph { .. }));
    assert!(matches!(items[0].blocks[1], Block::List { .. }));
}

#[test]
fn tables_keep_alignment_and_cells() {
    let Block::Table {
        align,
        header,
        rows,
    } = only("| a | b |\n|:--|--:|\n| 1 | 2 |\n| 3 | 4 |")
    else {
        panic!()
    };
    assert_eq!(align, ["left", "right"]);
    assert_eq!(header.len(), 2);
    assert_eq!(rows.len(), 2);
    assert_eq!(inline_text(&rows[1][0]), "3");
}

#[test]
fn quotes_nest_and_carry_alert_kinds() {
    match only("> [!WARNING]\n> careful") {
        Block::Quote { alert, blocks } => {
            assert_eq!(alert, Some("warning"));
            assert_eq!(blocks.len(), 1);
        }
        other => panic!("{other:?}"),
    }
    match only("> a\n>\n> > b") {
        Block::Quote { alert, blocks } => {
            assert_eq!(alert, None);
            assert!(matches!(blocks[1], Block::Quote { .. }));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn rules_and_html_blocks_parse() {
    assert!(matches!(only("---"), Block::Rule));
    match only("<div>raw</div>") {
        Block::Html { text } => assert_eq!(text, "<div>raw</div>"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn reference_links_resolve_only_inside_their_block() {
    let Parsed { blocks, .. } = parse("see [a][r]\n\n[r]: https://e.com\n", 0);
    let Block::Paragraph { inlines } = &blocks[0].block else {
        panic!()
    };
    assert!(inlines.iter().all(|r| r.href.is_none()), "{inlines:?}");
}

#[test]
fn parse_reports_the_tail_start() {
    let text = "one\n\ntwo\n\nthree\n\nfour";
    let parsed = parse(text, 0);
    assert_eq!(parsed.blocks.len(), 4);
    assert_eq!(parsed.stable, 2, "the last two blocks are the tail");
    assert_eq!(parsed.next, "one\n\ntwo\n\n".len());
    let resumed = parse(&format!("{text} and more"), parsed.next);
    assert_eq!(resumed.blocks.len(), 2);
    assert_eq!(resumed.stable, 0);
    assert_eq!(resumed.next, parsed.next);
}

#[test]
fn a_partial_list_marker_never_finishes_the_list_above_it() {
    // "7" is a paragraph until "7." turns it into the next list item. The list
    // above must stay in the tail while that can still happen.
    let before = parse("1. a\n2. b\n\n7", 0);
    assert_eq!(before.stable, 0);
    let after = parse("1. a\n2. b\n\n7. c", 0);
    assert_eq!(after.blocks.len(), 1);
}

#[test]
fn parse_of_a_single_block_has_nothing_stable() {
    let parsed = parse("just one paragraph", 0);
    assert_eq!(parsed.stable, 0);
    assert_eq!(parsed.next, 0);
    let empty = parse("", 0);
    assert!(empty.blocks.is_empty());
    let blank = parse("\n\n  \n", 0);
    assert!(blank.blocks.is_empty());
}

#[test]
fn parse_clamps_a_bad_resume_offset() {
    let parsed = parse("héllo\n\nwörld", 2);
    assert!(!parsed.blocks.is_empty());
    let past = parse("short", 99);
    assert!(past.blocks.is_empty());
}

#[test]
fn block_hash_depends_on_the_block_source_only() {
    let a = parse("alpha\n\nbeta", 0);
    let b = parse("alpha\n\ngamma", 0);
    assert_eq!(a.blocks[0].hash, b.blocks[0].hash);
    assert_ne!(a.blocks[1].hash, b.blocks[1].hash);
}

/// Parse `text` the way the Lua side does while it streams: resume from the
/// last tail start and collect the blocks that became final.
fn stream_in_chunks(text: &str, chunk: usize) -> Vec<(Block, i64)> {
    let mut finished: Vec<(Block, i64)> = Vec::new();
    let mut next = 0;
    let mut end = 0;
    loop {
        end = (end + chunk).min(text.len());
        while !text.is_char_boundary(end) {
            end += 1;
        }
        let parsed = parse(&text[..end], next);
        // What streaming has finished so far must already be a prefix of the
        // final document: finished blocks never change.
        for block in parsed.blocks.iter().take(parsed.stable) {
            finished.push((block.block.clone(), block.hash));
        }
        next = parsed.next;
        if end == text.len() {
            // The final parse also yields the tail.
            for block in parsed.blocks.iter().skip(parsed.stable) {
                finished.push((block.block.clone(), block.hash));
            }
            return finished;
        }
        // Check the invariant at every step, not only at the end.
        let full = parse(text, 0);
        assert!(
            finished.len() <= full.blocks.len(),
            "streaming finished more blocks than the final text has"
        );
        for (i, (block, hash)) in finished.iter().enumerate() {
            assert_eq!(
                block, &full.blocks[i].block,
                "block {i} changed (chunk {chunk}, end {end})"
            );
            assert_eq!(*hash, full.blocks[i].hash);
        }
    }
}

#[test]
fn streaming_a_corpus_never_changes_a_finished_block() {
    for (name, text) in CORPUS {
        let full: Vec<(Block, i64)> = parse(text, 0)
            .blocks
            .into_iter()
            .map(|b| (b.block, b.hash))
            .collect();
        assert!(!full.is_empty(), "{name} parsed to nothing");
        for chunk in [1, 3, 7, 29, 128] {
            let streamed = stream_in_chunks(text, chunk);
            assert_eq!(streamed, full, "{name} with chunk size {chunk}");
        }
    }
}

#[test]
fn resuming_agrees_with_one_pass_parsing() {
    // Splitting by block ranges must give what a single parse gives, for text
    // with no reference definitions.
    for (name, text) in CORPUS {
        if *name == "html" {
            continue;
        }
        let split: Vec<Block> = parse(text, 0).blocks.into_iter().map(|b| b.block).collect();
        assert_eq!(split, parse_blocks(text), "{name}");
    }
}

#[test]
fn a_prefix_of_every_corpus_document_parses_without_panicking() {
    for (_, text) in CORPUS {
        let mut end = 0;
        while end < text.len() {
            end += 1;
            if text.is_char_boundary(end) {
                let _ = parse(&text[..end], 0);
            }
        }
    }
}

#[test]
fn pathological_nesting_does_not_overflow_the_stack() {
    let quotes = format!("{} deep", "> ".repeat(5000));
    let parsed = parse(&quotes, 0);
    assert_eq!(parsed.blocks.len(), 1);

    let lists: String = (0..3000)
        .map(|i| format!("{}- item\n", "  ".repeat(i % 400)))
        .collect();
    let _ = parse(&lists, 0);

    let emphasis = format!("{}x{}", "*a ".repeat(4000), " b*".repeat(4000));
    let _ = parse(&emphasis, 0);

    let brackets = format!("{}x{}", "[".repeat(5000), "](u)".repeat(5000));
    let _ = parse(&brackets, 0);
}
