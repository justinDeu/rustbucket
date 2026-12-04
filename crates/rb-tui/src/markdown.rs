//! Markdown to a presentation-free block model.
//!
//! The UI Lua stdlib owns how Markdown looks. This module owns what it means:
//! it parses CommonMark plus GFM tables, task lists and strikethrough into
//! blocks and flat inline runs, and tells the caller which blocks can no
//! longer change as text keeps streaming in.
//!
//! Every top-level block is parsed from its own source slice. A block's model
//! therefore depends on its own bytes alone, so the model of a finished block
//! is the same whether it was parsed from the final message or from a
//! half-streamed one. The price is that a reference link (`[text][ref]`)
//! resolves only against a definition inside its own block.

use pulldown_cmark::{
    Alignment, BlockQuoteKind, CodeBlockKind, Event, LinkType, Options, Parser, Tag, TagEnd,
};
use serde::Serialize;
use std::iter::Peekable;

fn is_false(b: &bool) -> bool {
    !*b
}

/// A flat run of inline text with the formatting that applies to all of it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Inline {
    pub text: String,
    #[serde(skip_serializing_if = "is_false")]
    pub bold: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub italic: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub strike: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub code: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub image: bool,
    /// Link target when this run is inside a link.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
    /// Set on the last run of a link whose visible text is not the target,
    /// so the presentation can show where the link goes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub href_after: Option<String>,
}

impl Inline {
    fn same_format(&self, other: &Inline) -> bool {
        self.bold == other.bold
            && self.italic == other.italic
            && self.strike == other.strike
            && self.code == other.code
            && self.image == other.image
            && self.href == other.href
            && self.href_after.is_none()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Item {
    /// `Some(done)` for a `- [ ]` or `- [x]` task item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<bool>,
    pub blocks: Vec<Block>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Paragraph {
        inlines: Vec<Inline>,
    },
    Heading {
        level: u8,
        inlines: Vec<Inline>,
    },
    Code {
        #[serde(skip_serializing_if = "Option::is_none")]
        lang: Option<String>,
        text: String,
    },
    List {
        ordered: bool,
        start: u64,
        tight: bool,
        items: Vec<Item>,
    },
    Quote {
        /// GFM alert kind: note, tip, important, warning or caution.
        #[serde(skip_serializing_if = "Option::is_none")]
        alert: Option<&'static str>,
        blocks: Vec<Block>,
    },
    Table {
        /// One of `left`, `center`, `right`, `none` per column.
        align: Vec<&'static str>,
        header: Vec<Vec<Inline>>,
        rows: Vec<Vec<Vec<Inline>>>,
    },
    Rule,
    Html {
        text: String,
    },
}

fn options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_GFM
}

type Events<'a> = Peekable<Parser<'a>>;

#[derive(Default)]
struct InlineState {
    bold: u32,
    italic: u32,
    strike: u32,
    image: u32,
    links: Vec<LinkFrame>,
}

struct LinkFrame {
    href: String,
    /// Index into the run list where the link's text begins.
    first_run: usize,
    quiet: bool,
    /// An image. Its alt text is not link text, but the target is still shown.
    image: bool,
}

/// Read inline events until the first event that is not inline content.
fn read_inlines(events: &mut Events) -> Vec<Inline> {
    let mut runs: Vec<Inline> = Vec::new();
    let mut st = InlineState::default();

    fn push(runs: &mut Vec<Inline>, st: &InlineState, text: &str, code: bool) {
        if text.is_empty() {
            return;
        }
        let run = Inline {
            text: text.to_string(),
            bold: st.bold > 0,
            italic: st.italic > 0,
            strike: st.strike > 0,
            code,
            image: st.image > 0,
            href: st.links.last().filter(|l| !l.image).map(|l| l.href.clone()),
            href_after: None,
        };
        if let Some(last) = runs.last_mut()
            && last.same_format(&run)
        {
            last.text.push_str(&run.text);
            return;
        }
        runs.push(run);
    }

    while let Some(event) = events.peek() {
        match event {
            Event::Text(_)
            | Event::Code(_)
            | Event::SoftBreak
            | Event::HardBreak
            | Event::InlineHtml(_)
            | Event::FootnoteReference(_)
            | Event::InlineMath(_)
            | Event::DisplayMath(_) => {}
            Event::Start(tag) => {
                if !matches!(
                    tag,
                    Tag::Emphasis
                        | Tag::Strong
                        | Tag::Strikethrough
                        | Tag::Link { .. }
                        | Tag::Image { .. }
                ) {
                    break;
                }
            }
            Event::End(tag) => {
                if !matches!(
                    tag,
                    TagEnd::Emphasis
                        | TagEnd::Strong
                        | TagEnd::Strikethrough
                        | TagEnd::Link
                        | TagEnd::Image
                ) {
                    break;
                }
            }
            _ => break,
        }
        let event = events.next().expect("peeked");
        match event {
            Event::Text(t) => push(&mut runs, &st, &t, false),
            Event::Code(t) => push(&mut runs, &st, &t, true),
            // A soft break stays a line break. Models write one line per
            // sentence and expect the lines to survive.
            Event::SoftBreak | Event::HardBreak => push(&mut runs, &st, "\n", false),
            Event::InlineHtml(t) => push(&mut runs, &st, &t, false),
            Event::FootnoteReference(n) => push(&mut runs, &st, &format!("[^{n}]"), false),
            Event::InlineMath(t) | Event::DisplayMath(t) => push(&mut runs, &st, &t, true),
            Event::Start(Tag::Emphasis) => st.italic += 1,
            Event::Start(Tag::Strong) => st.bold += 1,
            Event::Start(Tag::Strikethrough) => st.strike += 1,
            Event::Start(Tag::Image { dest_url, .. }) => {
                st.image += 1;
                st.links.push(LinkFrame {
                    href: dest_url.to_string(),
                    first_run: runs.len(),
                    quiet: false,
                    image: true,
                });
            }
            Event::Start(Tag::Link {
                dest_url,
                link_type,
                ..
            }) => st.links.push(LinkFrame {
                href: dest_url.to_string(),
                first_run: runs.len(),
                quiet: matches!(link_type, LinkType::Autolink | LinkType::Email),
                image: false,
            }),
            Event::End(TagEnd::Emphasis) => st.italic = st.italic.saturating_sub(1),
            Event::End(TagEnd::Strong) => st.bold = st.bold.saturating_sub(1),
            Event::End(TagEnd::Strikethrough) => st.strike = st.strike.saturating_sub(1),
            Event::End(TagEnd::Image) => {
                st.image = st.image.saturating_sub(1);
                if let Some(frame) = st.links.pop() {
                    if runs.len() == frame.first_run {
                        // No alt text: name the image so the target has a label.
                        push(&mut runs, &st, "image", false);
                        if let Some(last) = runs.last_mut() {
                            last.image = true;
                        }
                    }
                    if !frame.href.is_empty()
                        && let Some(last) = runs.last_mut()
                    {
                        last.href_after = Some(frame.href);
                    }
                }
            }
            Event::End(TagEnd::Link) => {
                if let Some(frame) = st.links.pop() {
                    let text: String = runs[frame.first_run.min(runs.len())..]
                        .iter()
                        .map(|r| r.text.as_str())
                        .collect();
                    if text.is_empty() {
                        // `[](url)`: show the target so the link is not lost.
                        let mut run = Inline {
                            text: frame.href.clone(),
                            href: Some(frame.href),
                            ..Inline::default()
                        };
                        run.bold = st.bold > 0;
                        run.italic = st.italic > 0;
                        runs.push(run);
                    } else if !frame.quiet
                        && text != frame.href
                        && !frame.href.is_empty()
                        && let Some(last) = runs.last_mut()
                    {
                        last.href_after = Some(frame.href);
                    }
                }
            }
            _ => {}
        }
    }
    autolink_bare_urls(runs)
}

/// Split plain runs so a bare `https://...` becomes a link. CommonMark has no
/// bare autolinks, but models paste URLs constantly.
fn autolink_bare_urls(runs: Vec<Inline>) -> Vec<Inline> {
    let mut out = Vec::with_capacity(runs.len());
    for run in runs {
        if run.code || run.href.is_some() || !run.text.contains("://") {
            out.push(run);
            continue;
        }
        let mut rest = run.text.as_str();
        while let Some((start, end)) = find_url(rest) {
            if start > 0 {
                out.push(Inline {
                    text: rest[..start].to_string(),
                    ..run.clone()
                });
            }
            let url = rest[start..end].to_string();
            out.push(Inline {
                text: url.clone(),
                href: Some(url),
                ..run.clone()
            });
            rest = &rest[end..];
        }
        if !rest.is_empty() {
            out.push(Inline {
                text: rest.to_string(),
                ..run.clone()
            });
        }
    }
    // Merge neighbors the split left with the same formatting.
    let mut merged: Vec<Inline> = Vec::with_capacity(out.len());
    for run in out {
        if let Some(last) = merged.last_mut()
            && last.same_format(&run)
            && last.href.is_none()
        {
            last.text.push_str(&run.text);
            last.href_after = run.href_after;
        } else {
            merged.push(run);
        }
    }
    merged
}

/// First `http://` or `https://` URL in `s` as a byte range, trailing
/// punctuation excluded.
fn find_url(s: &str) -> Option<(usize, usize)> {
    let mut from = 0;
    while let Some(pos) = s[from..].find("://") {
        let colon = from + pos;
        let scheme_start = s[..colon]
            .rfind(|c: char| !c.is_ascii_alphabetic())
            .map_or(0, |i| i + 1);
        let scheme = &s[scheme_start..colon];
        from = colon + 3;
        if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
            continue;
        }
        let body_end = s[from..]
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"'))
            .map_or(s.len(), |i| from + i);
        let mut end = body_end;
        loop {
            let url = &s[scheme_start..end];
            let Some(last) = url.chars().last() else {
                break;
            };
            let drop = match last {
                '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '*' => true,
                ')' => url.matches('(').count() < url.matches(')').count(),
                ']' => url.matches('[').count() < url.matches(']').count(),
                _ => false,
            };
            if !drop {
                break;
            }
            end -= last.len_utf8();
        }
        if end > from {
            return Some((scheme_start, end));
        }
    }
    None
}

fn alignment(a: Alignment) -> &'static str {
    match a {
        Alignment::None => "none",
        Alignment::Left => "left",
        Alignment::Center => "center",
        Alignment::Right => "right",
    }
}

fn alert(kind: BlockQuoteKind) -> &'static str {
    match kind {
        BlockQuoteKind::Note => "note",
        BlockQuoteKind::Tip => "tip",
        BlockQuoteKind::Important => "important",
        BlockQuoteKind::Warning => "warning",
        BlockQuoteKind::Caution => "caution",
    }
}

/// Language name from a fence info string: the first word, lowercased, with
/// braces and a leading dot (`{.rust}`) removed.
fn fence_lang(info: &str) -> Option<String> {
    let word = info
        .split(|c: char| c.is_whitespace() || c == ',')
        .next()
        .unwrap_or("");
    let word = word.trim_matches(|c| matches!(c, '{' | '}' | '.'));
    let word: String = word
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, '+' | '-' | '_' | '#' | '.'))
        .collect::<String>()
        .to_lowercase();
    (!word.is_empty()).then_some(word)
}

fn read_table_cells(events: &mut Events, end: TagEnd) -> Vec<Vec<Inline>> {
    let mut cells = Vec::new();
    while let Some(event) = events.next() {
        match event {
            Event::Start(Tag::TableCell) => {
                cells.push(read_inlines(events));
                if matches!(events.peek(), Some(Event::End(TagEnd::TableCell))) {
                    events.next();
                }
            }
            Event::End(e) if e == end => break,
            _ => {}
        }
    }
    cells
}

/// Quotes and lists nested deeper than this are flattened to their text. The
/// reader recurses once per level and the Lua layout does too, so input like
/// five thousand `>` must not reach either.
const MAX_DEPTH: usize = 24;

/// After the start of a container: its text, without structure, up to and
/// including the matching end.
fn flatten_container(events: &mut Events) -> String {
    let mut text = String::new();
    let mut open = 1usize;
    for event in events.by_ref() {
        match event {
            Event::Start(_) => {
                open += 1;
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
            }
            Event::End(_) => {
                open -= 1;
                if open == 0 {
                    break;
                }
            }
            Event::Text(t) | Event::Code(t) | Event::Html(t) | Event::InlineHtml(t) => {
                text.push_str(&t)
            }
            Event::SoftBreak | Event::HardBreak => text.push('\n'),
            _ => {}
        }
    }
    text.trim_end().to_string()
}

/// `task` receives the state of a task list marker that opens the first
/// paragraph of a loose item, where the parser puts it after the paragraph
/// start.
fn read_blocks(events: &mut Events, task: &mut Option<bool>, depth: usize) -> Vec<Block> {
    let mut blocks = Vec::new();
    loop {
        // Bare inline events are the content of a tight list item.
        let starts_inline = match events.peek() {
            Some(Event::Text(_))
            | Some(Event::Code(_))
            | Some(Event::SoftBreak)
            | Some(Event::HardBreak)
            | Some(Event::InlineHtml(_))
            | Some(Event::FootnoteReference(_))
            | Some(Event::InlineMath(_))
            | Some(Event::DisplayMath(_)) => true,
            Some(Event::Start(tag)) => matches!(
                tag,
                Tag::Emphasis
                    | Tag::Strong
                    | Tag::Strikethrough
                    | Tag::Link { .. }
                    | Tag::Image { .. }
            ),
            _ => false,
        };
        if starts_inline {
            let inlines = read_inlines(events);
            if !inlines.is_empty() {
                blocks.push(Block::Paragraph { inlines });
            }
            continue;
        }
        let Some(event) = events.next() else { break };
        match event {
            Event::End(_) => break,
            Event::Start(Tag::Paragraph) => {
                if let Some(Event::TaskListMarker(done)) = events.peek() {
                    *task = Some(*done);
                    events.next();
                }
                let inlines = read_inlines(events);
                events.next_if(|e| matches!(e, Event::End(TagEnd::Paragraph)));
                blocks.push(Block::Paragraph { inlines });
            }
            Event::Start(Tag::Heading { level, .. }) => {
                let inlines = read_inlines(events);
                events.next_if(|e| matches!(e, Event::End(TagEnd::Heading(_))));
                blocks.push(Block::Heading {
                    level: level as u8,
                    inlines,
                });
            }
            Event::Start(Tag::BlockQuote(_)) | Event::Start(Tag::List(_)) if depth >= MAX_DEPTH => {
                let text = flatten_container(events);
                if !text.is_empty() {
                    blocks.push(Block::Paragraph {
                        inlines: vec![Inline {
                            text,
                            ..Inline::default()
                        }],
                    });
                }
            }
            Event::Start(Tag::BlockQuote(kind)) => {
                let inner = read_blocks(events, &mut None, depth + 1);
                blocks.push(Block::Quote {
                    alert: kind.map(alert),
                    blocks: inner,
                });
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => fence_lang(&info),
                    CodeBlockKind::Indented => None,
                };
                let mut text = String::new();
                for event in events.by_ref() {
                    match event {
                        Event::Text(t) => text.push_str(&t),
                        Event::End(TagEnd::CodeBlock) => break,
                        _ => {}
                    }
                }
                if text.ends_with('\n') {
                    text.pop();
                }
                blocks.push(Block::Code { lang, text });
            }
            Event::Start(Tag::List(start)) => {
                let mut items = Vec::new();
                let mut tight = true;
                while let Some(event) = events.next() {
                    match event {
                        Event::Start(Tag::Item) => {
                            let mut task = match events.peek() {
                                Some(Event::TaskListMarker(done)) => {
                                    let done = *done;
                                    events.next();
                                    Some(done)
                                }
                                _ => None,
                            };
                            if matches!(events.peek(), Some(Event::Start(Tag::Paragraph))) {
                                tight = false;
                            }
                            let blocks = read_blocks(events, &mut task, depth + 1);
                            items.push(Item { task, blocks });
                        }
                        Event::End(TagEnd::List(_)) => break,
                        _ => {}
                    }
                }
                // A loose item can also hold a paragraph after its first block.
                if items.iter().any(|i| {
                    i.blocks
                        .iter()
                        .filter(|b| matches!(b, Block::Paragraph { .. }))
                        .count()
                        > 1
                }) {
                    tight = false;
                }
                blocks.push(Block::List {
                    ordered: start.is_some(),
                    start: start.unwrap_or(1),
                    tight,
                    items,
                });
            }
            Event::Start(Tag::Table(aligns)) => {
                let align = aligns.into_iter().map(alignment).collect();
                let mut header = Vec::new();
                let mut rows = Vec::new();
                while let Some(event) = events.next() {
                    match event {
                        Event::Start(Tag::TableHead) => {
                            header = read_table_cells(events, TagEnd::TableHead);
                        }
                        Event::Start(Tag::TableRow) => {
                            rows.push(read_table_cells(events, TagEnd::TableRow));
                        }
                        Event::End(TagEnd::Table) => break,
                        _ => {}
                    }
                }
                blocks.push(Block::Table {
                    align,
                    header,
                    rows,
                });
            }
            Event::Start(Tag::HtmlBlock) => {
                let mut text = String::new();
                for event in events.by_ref() {
                    match event {
                        Event::Html(t) | Event::Text(t) => text.push_str(&t),
                        Event::End(TagEnd::HtmlBlock) => break,
                        _ => {}
                    }
                }
                blocks.push(Block::Html {
                    text: text.trim_end().to_string(),
                });
            }
            Event::Rule => blocks.push(Block::Rule),
            // Containers this parser does not enable. Skip their content
            // rather than dropping out of the current block.
            _ => {}
        }
    }
    blocks
}

/// Parse a complete Markdown string into blocks.
pub fn parse_blocks(src: &str) -> Vec<Block> {
    let mut events = Parser::new_ext(src, options()).peekable();
    let mut blocks = Vec::new();
    while events.peek().is_some() {
        blocks.extend(read_blocks(&mut events, &mut None, 0));
    }
    blocks
}

/// Byte ranges of the top-level blocks, each starting at a line start.
pub fn block_ranges(src: &str) -> Vec<std::ops::Range<usize>> {
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    let mut depth = 0usize;
    for (event, range) in Parser::new_ext(src, options()).into_offset_iter() {
        match event {
            Event::Start(_) => {
                if depth == 0 {
                    ranges.push(range);
                }
                depth += 1;
            }
            Event::End(_) => depth = depth.saturating_sub(1),
            Event::Rule if depth == 0 => ranges.push(range),
            _ => {}
        }
    }
    let mut floor = 0usize;
    for range in &mut ranges {
        let line_start = src[..range.start].rfind('\n').map_or(0, |i| i + 1);
        range.start = line_start.max(floor);
        range.end = range.end.max(range.start).min(src.len());
        floor = range.end;
    }
    ranges
}

#[derive(Clone, Debug)]
pub struct ParsedBlock {
    pub block: Block,
    /// Cache key: depends on the block's source bytes only.
    pub hash: i64,
}

#[derive(Clone, Debug, Default)]
pub struct Parsed {
    pub blocks: Vec<ParsedBlock>,
    /// The first `stable` blocks cannot change as more text is appended.
    pub stable: usize,
    /// Byte offset where the unstable tail begins. Pass it back as `from`
    /// to skip everything before it on the next parse.
    pub next: usize,
}

/// Parse `src[from..]`. `from` is the `next` of an earlier parse of a prefix
/// of the same text, or 0.
///
/// The last two blocks are the unstable tail. The last block is still being
/// written. The one before it can change too, because text that is not yet a
/// complete token looks like a new paragraph and then turns out to continue
/// the block above: `7` after a list is a paragraph until `7.` makes it the
/// list's next item. A block with two blocks after it can no longer change:
/// the second one only exists after a blank line closed the first.
pub fn parse(src: &str, from: usize) -> Parsed {
    let mut from = from.min(src.len());
    while !src.is_char_boundary(from) {
        from -= 1;
    }
    let slice = &src[from..];
    let ranges = block_ranges(slice);
    let stable_ranges = ranges.len().saturating_sub(2);
    let next = ranges.get(stable_ranges).map_or(0, |r| r.start);
    let mut blocks = Vec::with_capacity(ranges.len());
    let mut stable = 0;
    for (index, range) in ranges.into_iter().enumerate() {
        let source = &slice[range];
        let base = crate::text::hash(source.as_bytes());
        for (sub, block) in parse_blocks(source).into_iter().enumerate() {
            blocks.push(ParsedBlock {
                block,
                hash: base.wrapping_add(sub as i64 * 0x9E37_79B9),
            });
        }
        if index < stable_ranges {
            stable = blocks.len();
        }
    }
    Parsed {
        blocks,
        stable,
        next: from + next,
    }
}

#[cfg(test)]
pub(crate) mod tests;
