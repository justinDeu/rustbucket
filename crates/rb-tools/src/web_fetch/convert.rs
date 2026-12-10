//! What a fetched body becomes: decoded text, and for a web page Markdown or
//! plain text.

use htmd::HtmlToMarkdown;
use htmd::options::{BulletListMarker, HrStyle, Options as HtmlOptions};
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::tokenizer::states::RawKind;
use html5ever::tokenizer::{
    BufferQueue, StartTag, TagToken, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
};
use html5ever::tree_builder::{ElementFlags, NodeOrText, QuirksMode, TreeBuilderOpts, TreeSink};
use html5ever::{
    Attribute, ExpandedName, ParseOpts, QualName, expanded_name, local_name, ns, parse_document,
};
use markup5ever_rcdom::{Handle, Node, NodeData, RcDom};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

/// Elements whose content is not page text: code the browser runs, styling,
/// and embedded objects.
///
/// `title` is among them: the converter would print it as a loose first line.
/// [`html_to_markdown`] reads it separately.
const SKIPPED_TAGS: [&str; 10] = [
    "title", "script", "style", "noscript", "template", "svg", "canvas", "iframe", "object",
    "embed",
];

/// Whether a body is a web page: the type says so, or the type is missing
/// and the body opens like one.
pub fn is_html(content_type: Option<&str>, body: &[u8]) -> bool {
    match content_type.map(media_type) {
        Some(media) => media == "text/html" || media == "application/xhtml+xml",
        None => {
            let head = String::from_utf8_lossy(&body[..body.len().min(512)]).to_ascii_lowercase();
            let head = head.trim_start();
            head.starts_with("<!doctype html") || head.starts_with("<html")
        }
    }
}

/// Whether a body is text a model can read. A missing type counts as text
/// when the body holds no NUL byte.
pub fn is_textual(content_type: Option<&str>, body: &[u8]) -> bool {
    let Some(content_type) = content_type else {
        return !body[..body.len().min(8192)].contains(&0);
    };
    let media = media_type(content_type);
    media.starts_with("text/")
        || media.ends_with("+json")
        || media.ends_with("+xml")
        || matches!(
            media.as_str(),
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/x-javascript"
                | "application/ecmascript"
                | "application/x-ndjson"
                | "application/yaml"
                | "application/x-yaml"
                | "application/toml"
                | "application/x-sh"
                | "application/sql"
                | "application/graphql"
        )
}

/// The media type of a `Content-Type` value: lower case, without parameters.
fn media_type(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// Decode `body` as text. The charset comes from the `Content-Type`, then a
/// byte order mark or a `<meta>` tag in the first kilobyte, then UTF-8.
/// Bytes that are invalid in the charset become U+FFFD.
pub fn decode(body: &[u8], content_type: Option<&str>) -> String {
    let label = content_type
        .and_then(charset_param)
        .or_else(|| meta_charset(body));
    let encoding = label
        .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
        .unwrap_or(encoding_rs::UTF_8);
    encoding.decode(body).0.into_owned()
}

fn charset_param(content_type: &str) -> Option<String> {
    content_type.split(';').skip(1).find_map(|param| {
        let (name, value) = param.split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| value.trim().trim_matches('"').to_string())
    })
}

/// The charset a page declares in a `<meta>` tag near its top, read from raw
/// bytes since the page cannot be decoded before its charset is known.
fn meta_charset(body: &[u8]) -> Option<String> {
    let head = String::from_utf8_lossy(&body[..body.len().min(1024)]).to_ascii_lowercase();
    let at = head.find("charset=")? + "charset=".len();
    let value: String = head[at..]
        .trim_start_matches(['"', '\''])
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
        .collect();
    (!value.is_empty()).then_some(value)
}

/// Deepest element nesting the converter sees. htmd recurses once per
/// level, and a page can nest as deep as its size allows: a few thousand
/// unclosed `<div>`s overflow a blocking thread's stack, and a stack overflow
/// ends the whole daemon. [`cap_depth`] enforces the limit on the parsed
/// tree, the one place the head, the body, inline SVG and MathML all end up
/// in. Real pages stay under 60. At this depth the walk takes under 500 KiB
/// of stack in a debug build, a quarter of what a blocking thread has.
const MAX_DEPTH: usize = 128;

/// Nesting at which [`parse`] stops parsing. This bounds time, not the
/// stack: the parser looks through its stack of open elements for most
/// start tags, so its time is quadratic in the nesting. 20 000 unclosed
/// `<div>`s took 18 seconds, and a 10 MiB page could keep a thread busy for
/// hours. The limit sits above [`MAX_DEPTH`], so a page that nests a few
/// hundred levels and comes back up still converts as one tree.
const PARSE_DEPTH_LIMIT: usize = 4 * MAX_DEPTH;

/// Most elements [`parse`] builds. A page can make the parser create far more
/// elements than it has tags: after `</div>` closes formatting elements that
/// differ in an attribute, the next text reopens every one of them, and a
/// dozen bytes repeat that. 2 MiB of such markup came to 3 million elements
/// and 600 MB. Real pages stay under 100 000 elements in the 2 MiB the
/// converter reads.
const MAX_ELEMENTS: usize = 250_000;

/// How much of the page [`parse`] feeds the parser between checks of the
/// nesting. A chunk of tags can add this many bytes divided by the length of
/// the shortest tag in levels past the limit, which costs little.
const PARSE_CHUNK: usize = 4096;

const TOO_DEEP_NOTE: &str = "[the page nests its elements too deeply to convert. \
    Text past the limit follows without formatting.]";

const TOO_MANY_NOTE: &str = "[the page has more elements than the converter reads. \
    Text past the limit follows without formatting.]";

/// Most markup the converter reads. The model never sees more than the output
/// limit, and a page of a few megabytes converts to far more than that. The
/// rest of the page is dropped before the parse, so memory and time stay
/// bounded by this and not by the fetch limit.
pub const MAX_HTML_BYTES: usize = 2 * 1024 * 1024;

/// Most text a page becomes, notes included.
pub const MAX_OUTPUT_BYTES: usize = 1024 * 1024;

/// Room the tool keeps free in a result for the lines it adds around the
/// page: a redirect and a body cut. Text from [`limit_output`] and the
/// converter stays under [`MAX_OUTPUT_BYTES`] by this much.
pub const FRAME_RESERVE: usize = 4096;

const HTML_CUT_NOTE: &str = "[the page holds more markup than the converter reads. \
    Only the start was converted.]";

const OUTPUT_CUT_NOTE: &str = "[the text is longer than the limit. Only the start is shown.]";

/// A page after conversion, in the parts the two text formats put together
/// differently.
struct Converted {
    /// The `<title>`, when the body does not already show it.
    title: Option<String>,
    /// Whether anything was too deep to convert.
    too_deep: bool,
    /// The parse stopped at [`MAX_ELEMENTS`].
    too_many: bool,
    /// The page held more markup than [`MAX_HTML_BYTES`].
    html_cut: bool,
    /// The Markdown was cut at [`MAX_OUTPUT_BYTES`].
    output_cut: bool,
    /// The page as Markdown.
    body: String,
    /// The words of the part of the page left unparsed.
    tail: String,
}

impl Converted {
    /// The parts as one text, at most [`MAX_OUTPUT_BYTES`] less
    /// [`FRAME_RESERVE`]. `body` is already in the format wanted.
    fn join(&self, body: &str) -> String {
        let mut out = String::with_capacity(body.len() + self.tail.len() + 64);
        if let Some(title) = &self.title {
            out.push_str(&format!("Title: {title}\n\n"));
        }
        if self.too_deep {
            out.push_str(TOO_DEEP_NOTE);
            out.push_str("\n\n");
        }
        if self.too_many {
            out.push_str(TOO_MANY_NOTE);
            out.push_str("\n\n");
        }
        out.push_str(body);
        if !self.tail.is_empty() {
            out.push_str("\n\n");
            out.push_str(&self.tail);
        }
        let mut notes = Vec::new();
        if self.html_cut {
            notes.push(HTML_CUT_NOTE);
        }
        if self.output_cut {
            notes.push(OUTPUT_CUT_NOTE);
        }
        limit_output(out.trim(), &notes)
    }
}

/// `text` followed by `notes`, each after a blank line, within
/// [`MAX_OUTPUT_BYTES`] less [`FRAME_RESERVE`]. Text that does not fit is
/// cut at a line end when one is near, and a note says so. The notes always
/// survive the cut.
pub fn limit_output(text: &str, notes: &[&str]) -> String {
    let limit = MAX_OUTPUT_BYTES - FRAME_RESERVE;
    let mut notes = notes.to_vec();
    let notes_len = |notes: &[&str]| notes.iter().map(|note| note.len() + 2).sum::<usize>();
    let mut shown = text;
    if shown.len() + notes_len(&notes) > limit {
        if !notes.contains(&OUTPUT_CUT_NOTE) {
            notes.push(OUTPUT_CUT_NOTE);
        }
        shown = cut_at_line(shown, limit - notes_len(&notes));
    }
    let mut out = String::with_capacity(shown.len() + notes_len(&notes));
    out.push_str(shown);
    for note in notes {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(note);
    }
    out
}

/// The start of `text` at most `max` bytes long, ended at a line break when
/// one falls in the last kilobyte and else at a character.
pub fn cut_at_line(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    // An ASCII byte is never inside a character, so the search needs no
    // boundary.
    let start = end.saturating_sub(1024);
    match text.as_bytes()[start..end]
        .iter()
        .rposition(|&b| b == b'\n')
    {
        Some(at) => text[..start + at].trim_end(),
        None => &text[..end],
    }
}

/// The start of `html` within [`MAX_HTML_BYTES`], and whether it was cut.
/// The cut falls after a `>` when one is near, so it does not leave half a
/// tag, and else at a character. A page that is text for megabytes keeps
/// that text.
fn cut_html(html: &str) -> (&str, bool) {
    if html.len() <= MAX_HTML_BYTES {
        return (html, false);
    }
    let mut end = MAX_HTML_BYTES;
    while !html.is_char_boundary(end) {
        end -= 1;
    }
    let start = end.saturating_sub(CUT_WINDOW);
    let end = html.as_bytes()[start..end]
        .iter()
        .rposition(|&b| b == b'>')
        .map_or(end, |last| start + last + 1);
    (&html[..end], true)
}

/// How far back from the budget [`cut_html`] looks for the end of a tag.
const CUT_WINDOW: usize = 4096;

/// The part of `html` worth sending to the converter: a little more than
/// [`MAX_HTML_BYTES`], so the converter still sees that the page is longer
/// than it reads and says so. The cost of the rest is a pipe write.
pub fn helper_input(html: &str) -> &str {
    let mut end = html.len().min(MAX_HTML_BYTES + 4);
    while !html.is_char_boundary(end) {
        end -= 1;
    }
    &html[..end]
}

/// A page as Markdown, led by its `<title>` when the text does not already
/// show it. Content nested deeper than [`MAX_DEPTH`] comes back as text with
/// no formatting. The size of the input, the depth and element count of the
/// tree and the size of the result are bounded here: see [`MAX_HTML_BYTES`],
/// [`MAX_DEPTH`], [`MAX_ELEMENTS`] and [`MAX_OUTPUT_BYTES`]. What the
/// converter library itself does with a page it was given is not: the
/// caller runs this in a process with hard limits (see `helper`).
pub fn html_to_markdown(html: &str) -> String {
    let page = convert(html);
    page.join(&page.body)
}

fn convert(html: &str) -> Converted {
    convert_capped(html, MAX_ELEMENTS)
}

/// [`convert`] with the element limit as a parameter, so a test reaches it
/// with a small page.
fn convert_capped(html: &str, max_elements: usize) -> Converted {
    let converter = HtmlToMarkdown::builder()
        .skip_tags(SKIPPED_TAGS.to_vec())
        // Fewer characters for the model to read than the default `*   item`.
        .options(HtmlOptions {
            bullet_list_marker: BulletListMarker::Dash,
            ul_bullet_spacing: 1,
            hr_style: HrStyle::Dashes,
            ..HtmlOptions::default()
        })
        .build();
    let (html, html_cut) = cut_html(html);
    let (tree, unparsed, too_many) = parse_capped(html, max_elements);
    let too_many = too_many && !unparsed.is_empty();
    // Everything below reads the tree after this call. Nothing may walk
    // `html` or an uncapped tree recursively.
    let capped = cap_depth(&tree, MAX_DEPTH);
    let mut body = converter.tree_to_markdown(&tree).trim().to_string();
    // The converter cannot be stopped in the middle of its walk, and some
    // pages make it write far more than they hold. The helper process the
    // walk runs in is what bounds that. What the model cannot read is dropped
    // now, before the text format parses it again.
    let output_cut = body.len() > MAX_OUTPUT_BYTES;
    if output_cut {
        body = cut_at_line(&body, MAX_OUTPUT_BYTES).to_string();
    }
    Converted {
        title: title(&tree).filter(|title| !body.contains(title)),
        too_deep: capped || (!unparsed.is_empty() && !too_many),
        too_many,
        html_cut,
        output_cut,
        body,
        tail: plain_text(unparsed),
    }
}

/// [`parse_capped`] at the limit of the converter.
#[cfg(test)]
fn parse(html: &str) -> (Handle, &str, bool) {
    parse_capped(html, MAX_ELEMENTS)
}

/// Parse a page into a tree and return the part of the page left unparsed,
/// and whether the parse stopped for the number of elements, not for the
/// nesting.
///
/// The parser reads `html` in chunks and stops once the tree nests past
/// [`PARSE_DEPTH_LIMIT`] or holds more than `max_elements` elements
/// ([`MAX_ELEMENTS`] in the converter), so the cost of a deep or crowded
/// page stays bounded. The rest is returned for
/// [`plain_text`]. The tree may still nest deeper than [`MAX_DEPTH`].
/// [`cap_depth`] deals with that.
fn parse_capped(html: &str, max_elements: usize) -> (Handle, &str, bool) {
    let too_deep = Rc::new(Cell::new(false));
    let too_many = Rc::new(Cell::new(false));
    let sink = DepthGuardDom {
        dom: RcDom::default(),
        too_deep: Rc::clone(&too_deep),
        too_many: Rc::clone(&too_many),
        max_elements,
        elements: Cell::new(0),
        fragments: RefCell::default(),
    };
    let mut parser = parse_document(
        sink,
        ParseOpts {
            tree_builder: TreeBuilderOpts {
                // As htmd parses: the content of `<noscript>` is text.
                scripting_enabled: true,
                ..TreeBuilderOpts::default()
            },
            ..ParseOpts::default()
        },
    );
    let mut at = 0;
    while at < html.len() && !too_deep.get() && !too_many.get() {
        // End a chunk after a `>`, so a cut leaves the rest starting at a
        // tag and not in the middle of one.
        let mut end = (at + PARSE_CHUNK).min(html.len());
        while !html.is_char_boundary(end) {
            end += 1;
        }
        if end < html.len() {
            end = html[at..end].rfind('>').map_or(end, |last| at + last + 1);
        }
        parser.process(StrTendril::from_slice(&html[at..end]));
        at = end;
    }
    (parser.finish().document, &html[at..], too_many.get())
}

/// An [`RcDom`] that notices when an element lands deeper than
/// [`PARSE_DEPTH_LIMIT`] and when the tree passes [`MAX_ELEMENTS`]. It
/// changes nothing else about the tree.
struct DepthGuardDom {
    dom: RcDom,
    too_deep: Rc<Cell<bool>>,
    too_many: Rc<Cell<bool>>,
    /// The count of elements at which the parse stops.
    max_elements: usize,
    /// Elements created so far.
    elements: Cell<usize>,
    /// The contents of each `<template>` seen so far, with the depth of the
    /// fragment's root. A fragment has no parent, so the walk up from a node
    /// inside one ends there.
    fragments: RefCell<HashMap<*const Node, (Handle, usize)>>,
}

impl DepthGuardDom {
    /// How many levels `node` sits below the document, or a number past
    /// [`PARSE_DEPTH_LIMIT`] when it sits deeper than that.
    fn depth_of(&self, node: &Handle) -> usize {
        let mut depth = 0;
        let mut at = Rc::clone(node);
        loop {
            let parent = at.parent.take();
            at.parent.set(parent.clone());
            let Some(parent) = parent.and_then(|parent| parent.upgrade()) else {
                let base = self
                    .fragments
                    .borrow()
                    .get(&Rc::as_ptr(&at))
                    .map_or(0, |(_, base)| *base);
                return depth + base;
            };
            depth += 1;
            if depth > PARSE_DEPTH_LIMIT {
                return depth;
            }
            at = parent;
        }
    }

    fn note(&self, node: &Handle) {
        if self.depth_of(node) > PARSE_DEPTH_LIMIT {
            self.too_deep.set(true);
        }
    }

    fn note_child(&self, child: &NodeOrText<Handle>) {
        if let NodeOrText::AppendNode(node) = child {
            self.note(node);
        }
    }
}

fn clone_child(child: &NodeOrText<Handle>) -> NodeOrText<Handle> {
    match child {
        NodeOrText::AppendNode(node) => NodeOrText::AppendNode(Rc::clone(node)),
        NodeOrText::AppendText(text) => NodeOrText::AppendText(text.clone()),
    }
}

impl TreeSink for DepthGuardDom {
    type Handle = Handle;
    type Output = RcDom;
    type ElemName<'a> = ExpandedName<'a>;

    fn finish(self) -> RcDom {
        self.dom.finish()
    }

    // A page can report an error per byte, and nothing reads them.
    fn parse_error(&self, _msg: Cow<'static, str>) {}

    fn get_document(&self) -> Handle {
        self.dom.get_document()
    }

    fn elem_name<'a>(&'a self, target: &'a Handle) -> ExpandedName<'a> {
        self.dom.elem_name(target)
    }

    fn create_element(&self, name: QualName, attrs: Vec<Attribute>, flags: ElementFlags) -> Handle {
        self.elements.set(self.elements.get() + 1);
        if self.elements.get() > self.max_elements {
            self.too_many.set(true);
        }
        self.dom.create_element(name, attrs, flags)
    }

    fn create_comment(&self, text: StrTendril) -> Handle {
        self.dom.create_comment(text)
    }

    fn create_pi(&self, target: StrTendril, data: StrTendril) -> Handle {
        self.dom.create_pi(target, data)
    }

    fn append(&self, parent: &Handle, child: NodeOrText<Handle>) {
        let placed = clone_child(&child);
        self.dom.append(parent, child);
        self.note_child(&placed);
    }

    fn append_based_on_parent_node(
        &self,
        element: &Handle,
        prev_element: &Handle,
        child: NodeOrText<Handle>,
    ) {
        let placed = clone_child(&child);
        self.dom
            .append_based_on_parent_node(element, prev_element, child);
        self.note_child(&placed);
    }

    fn append_doctype_to_document(
        &self,
        name: StrTendril,
        public_id: StrTendril,
        system_id: StrTendril,
    ) {
        self.dom
            .append_doctype_to_document(name, public_id, system_id);
    }

    fn mark_script_already_started(&self, node: &Handle) {
        self.dom.mark_script_already_started(node);
    }

    fn pop(&self, node: &Handle) {
        self.dom.pop(node);
    }

    fn get_template_contents(&self, target: &Handle) -> Handle {
        let contents = self.dom.get_template_contents(target);
        let key = Rc::as_ptr(&contents);
        if !self.fragments.borrow().contains_key(&key) {
            let base = self.depth_of(target) + 1;
            self.fragments
                .borrow_mut()
                .insert(key, (Rc::clone(&contents), base));
        }
        contents
    }

    fn same_node(&self, x: &Handle, y: &Handle) -> bool {
        self.dom.same_node(x, y)
    }

    fn set_quirks_mode(&self, mode: QuirksMode) {
        self.dom.set_quirks_mode(mode);
    }

    fn append_before_sibling(&self, sibling: &Handle, new_node: NodeOrText<Handle>) {
        let placed = clone_child(&new_node);
        self.dom.append_before_sibling(sibling, new_node);
        self.note_child(&placed);
    }

    fn add_attrs_if_missing(&self, target: &Handle, attrs: Vec<Attribute>) {
        self.dom.add_attrs_if_missing(target, attrs);
    }

    fn associate_with_form(
        &self,
        target: &Handle,
        form: &Handle,
        nodes: (&Handle, Option<&Handle>),
    ) {
        self.dom.associate_with_form(target, form, nodes);
    }

    fn remove_from_parent(&self, target: &Handle) {
        self.dom.remove_from_parent(target);
    }

    fn reparent_children(&self, node: &Handle, new_parent: &Handle) {
        self.dom.reparent_children(node, new_parent);
        self.note(new_parent);
    }

    fn is_mathml_annotation_xml_integration_point(&self, handle: &Handle) -> bool {
        self.dom.is_mathml_annotation_xml_integration_point(handle)
    }

    fn maybe_clone_an_option_into_selectedcontent(&self, option: &Handle) {
        self.dom.maybe_clone_an_option_into_selectedcontent(option);
    }
}

/// Enforce the nesting limit on a parsed tree: no element sits more than
/// `max` levels below the root. An element at the limit keeps no children.
/// Its text takes their place as one text node, so a page loses markup past
/// the limit and keeps its words. Returns whether anything was cut.
///
/// This is the only place that decides what is too deep. It walks with a
/// stack of its own, since a deep tree is what it looks for. It covers the
/// whole tree: head, body and the foreign content of inline SVG and MathML
/// are all children of the root. The contents of a `<template>` hang off the
/// element and not under it. The converter skips them, so they are dropped.
fn cap_depth(root: &Handle, max: usize) -> bool {
    let mut capped = false;
    let mut pending = vec![(Rc::clone(root), 0usize)];
    while let Some((node, depth)) = pending.pop() {
        if let NodeData::Element {
            template_contents, ..
        } = &node.data
        {
            drop(template_contents.borrow_mut().take());
        }
        if depth >= max && matches!(node.data, NodeData::Element { .. }) {
            // Text and comments below the limit cannot nest. Only an element
            // among the children makes the cut.
            let holds_elements = node
                .children
                .borrow()
                .iter()
                .any(|child| matches!(child.data, NodeData::Element { .. }));
            if !holds_elements {
                continue;
            }
            capped = true;
            let text = flatten(&node);
            let cut = std::mem::take(&mut *node.children.borrow_mut());
            drop(cut);
            if !text.is_empty() {
                let child = Node::new(NodeData::Text {
                    contents: RefCell::new(StrTendril::from_slice(&text)),
                });
                child.parent.set(Some(Rc::downgrade(&node)));
                node.children.borrow_mut().push(child);
            }
            continue;
        }
        pending.extend(
            node.children
                .borrow()
                .iter()
                .map(|child| (Rc::clone(child), depth + 1)),
        );
    }
    capped
}

/// The words under `root`, one space between text nodes, in document order.
/// Skips what [`SKIPPED_TAGS`] names.
fn flatten(root: &Handle) -> String {
    let mut words: Vec<String> = Vec::new();
    let mut pending: Vec<Handle> = root.children.borrow().iter().rev().map(Rc::clone).collect();
    while let Some(node) = pending.pop() {
        match &node.data {
            NodeData::Text { contents } => {
                let contents = contents.borrow();
                let text = contents.split_whitespace().collect::<Vec<_>>().join(" ");
                if !text.is_empty() {
                    words.push(text);
                }
            }
            NodeData::Element { name, .. } if SKIPPED_TAGS.contains(&&*name.local) => {}
            _ => pending.extend(node.children.borrow().iter().rev().map(Rc::clone)),
        }
    }
    words.join(" ")
}

/// The text of markup that was not parsed, in one line. The tokenizer finds
/// the words, so comments, entities and the contents of `<script>` and
/// `<style>` read as they do in a page. Its elements are not told apart:
/// text in an `<svg>` or `<noscript>` counts as text.
fn plain_text(html: &str) -> String {
    if html.is_empty() {
        return String::new();
    }
    let tokenizer = Tokenizer::new(TextSink::default(), TokenizerOpts::default());
    let input = BufferQueue::default();
    input.push_back(StrTendril::from_slice(html));
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    let text = tokenizer.sink.text.take();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Default)]
struct TextSink {
    text: RefCell<String>,
    /// The element whose content is code or markup text, not page text.
    skipping: RefCell<Option<String>>,
}

impl TokenSink for TextSink {
    type Handle = ();

    fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
        match token {
            Token::CharacterTokens(text) => {
                if self.skipping.borrow().is_none() {
                    self.text.borrow_mut().push_str(&text);
                }
            }
            TagToken(tag) => {
                // A tag ends a word: `</p><p>` is a gap, not a join.
                self.text.borrow_mut().push(' ');
                let name: &str = &tag.name;
                if tag.kind != StartTag {
                    if self.skipping.borrow().as_deref() == Some(name) {
                        *self.skipping.borrow_mut() = None;
                    }
                    return TokenSinkResult::Continue;
                }
                let raw = match name {
                    "script" => Some(RawKind::ScriptData),
                    "style" | "xmp" | "iframe" | "noembed" | "noframes" => Some(RawKind::Rawtext),
                    "title" | "textarea" => Some(RawKind::Rcdata),
                    "plaintext" => return TokenSinkResult::Plaintext,
                    _ => None,
                };
                if let Some(raw) = raw {
                    if name != "textarea" && !tag.self_closing {
                        *self.skipping.borrow_mut() = Some(name.to_string());
                    }
                    return TokenSinkResult::RawData(raw);
                }
            }
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

/// A page as plain text: Markdown with its markup read away. Block
/// elements keep their line breaks, a link keeps its words and a table row
/// becomes one line.
pub fn html_to_text(html: &str) -> String {
    let page = convert(html);
    page.join(&markdown_to_text(&page.body))
}

fn markdown_to_text(markdown: &str) -> String {
    let mut text = String::with_capacity(markdown.len());
    let parser = Parser::new_ext(markdown, Options::ENABLE_TABLES);
    for event in parser {
        match event {
            Event::Text(t) | Event::Code(t) => text.push_str(&t),
            Event::SoftBreak | Event::HardBreak => text.push('\n'),
            Event::Rule => text.push_str("\n\n"),
            Event::Start(Tag::Item) => text.push_str("- "),
            Event::End(TagEnd::TableCell) => text.push_str(" | "),
            Event::End(TagEnd::TableRow | TagEnd::TableHead | TagEnd::Item) => {
                trim_trailing_separator(&mut text);
                text.push('\n');
            }
            Event::End(
                TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::CodeBlock | TagEnd::BlockQuote(_),
            ) => text.push_str("\n\n"),
            Event::End(TagEnd::List(_) | TagEnd::Table) => text.push('\n'),
            _ => {}
        }
    }
    collapse_blank_lines(&text)
}

/// Drop the ` | ` a table cell left at the end of its row.
fn trim_trailing_separator(text: &mut String) {
    if text.ends_with(" | ") {
        text.truncate(text.len() - 3);
    }
}

/// At most one blank line in a row, no trailing space on a line, no blank
/// lines at the ends.
fn collapse_blank_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank_run = 0;
    for line in text.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            blank_run += 1;
            if blank_run > 1 {
                continue;
            }
        } else {
            blank_run = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim().to_string()
}

/// The text of the page's `<title>`, as the parser decoded it.
fn title(root: &Handle) -> Option<String> {
    let mut pending = vec![Rc::clone(root)];
    while let Some(node) = pending.pop() {
        if let NodeData::Element { name, .. } = &node.data
            && name.expanded() == expanded_name!(html "title")
        {
            let mut text = String::new();
            for child in node.children.borrow().iter() {
                if let NodeData::Text { contents } = &child.data {
                    text.push_str(&contents.borrow());
                }
            }
            let title = text.split_whitespace().collect::<Vec<_>>().join(" ");
            return (!title.is_empty()).then_some(title);
        }
        pending.extend(node.children.borrow().iter().rev().map(Rc::clone));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn html_is_told_by_type_or_by_its_opening() {
        assert!(is_html(Some("text/html; charset=utf-8"), b""));
        assert!(is_html(Some("application/xhtml+xml"), b""));
        assert!(!is_html(Some("text/plain"), b"<html>"));
        assert!(!is_html(Some("application/json"), b"{}"));
        assert!(is_html(None, b"\n  <!DOCTYPE html><title>x</title>"));
        assert!(is_html(None, b"<HTML><body>"));
        assert!(!is_html(None, b"plain words"));
    }

    #[test]
    fn text_types_are_readable_and_binary_types_are_not() {
        for text in [
            "text/plain",
            "text/css; charset=utf-8",
            "application/json",
            "application/ld+json",
            "application/atom+xml",
            "application/javascript",
        ] {
            assert!(is_textual(Some(text), b""), "{text}");
        }
        for binary in ["image/png", "application/pdf", "application/octet-stream"] {
            assert!(!is_textual(Some(binary), b""), "{binary}");
        }
        assert!(is_textual(None, b"words"));
        assert!(!is_textual(None, b"PK\x03\x04\0\0"));
    }

    #[test]
    fn the_declared_charset_decodes_the_body() {
        // "café" in ISO-8859-1.
        let body = b"caf\xe9";
        assert_eq!(decode(body, Some("text/plain; charset=iso-8859-1")), "café");
        assert_eq!(decode(body, Some("text/plain")), "caf\u{fffd}");
        assert_eq!(decode("café".as_bytes(), None), "café");
    }

    #[test]
    fn a_meta_tag_names_the_charset_when_the_header_does_not() {
        let mut body = b"<html><head><meta charset=\"iso-8859-1\"></head><body>caf".to_vec();
        body.push(0xe9);
        assert!(decode(&body, Some("text/html")).ends_with("café"));
    }

    #[test]
    fn markdown_keeps_structure_and_drops_scripts() {
        let html = r#"<html><head><title>Guide &amp; Notes</title>
            <style>body { color: red }</style></head>
            <body><script>alert(1)</script>
            <h1>Setup</h1>
            <p>Run <code>make</code> and read <a href="https://example.com/docs">the docs</a>.</p>
            <ul><li>one</li><li>two</li></ul>
            <pre><code>cargo test</code></pre>
            </body></html>"#;
        let markdown = html_to_markdown(html);
        assert!(
            markdown.starts_with("Title: Guide & Notes\n\n"),
            "{markdown}"
        );
        assert!(markdown.contains("# Setup"), "{markdown}");
        assert!(
            markdown.contains("[the docs](https://example.com/docs)"),
            "{markdown}"
        );
        assert!(markdown.contains("`make`"), "{markdown}");
        assert!(
            markdown.contains("-   one") || markdown.contains("- one"),
            "{markdown}"
        );
        assert!(markdown.contains("cargo test"), "{markdown}");
        assert!(!markdown.contains("alert"), "{markdown}");
        assert!(!markdown.contains("color: red"), "{markdown}");
    }

    #[test]
    fn a_title_the_page_already_shows_is_not_repeated() {
        let markdown = html_to_markdown("<title>Setup</title><h1>Setup</h1><p>x</p>");
        assert!(markdown.starts_with("# Setup"), "{markdown}");
    }

    #[test]
    fn text_reads_the_markup_away() {
        let html = "<h1>Setup</h1><p>Run <b>make</b>, then <a href=\"/x\">read on</a>.</p>\
            <ul><li>one</li><li>two</li></ul>\
            <table><tr><th>a</th><th>b</th></tr><tr><td>1</td><td>2</td></tr></table>";
        let text = html_to_text(html);
        assert!(
            text.starts_with("Setup\n\nRun make, then read on."),
            "{text}"
        );
        assert!(text.contains("- one\n- two"), "{text}");
        assert!(text.contains("a | b\n1 | 2"), "{text}");
        assert!(!text.contains('#') && !text.contains("]("), "{text}");
    }

    /// How long a conversion may take before its test fails. A page that
    /// nests deep took minutes before the parse was bounded, and a hung test
    /// says nothing.
    const CONVERSION_DEADLINE: Duration = Duration::from_secs(120);

    /// Half the stack of a tokio blocking thread, so a pass leaves room to
    /// spare.
    const SMALL_STACK: usize = 1024 * 1024;

    /// Run `work` on a thread with [`SMALL_STACK`]. A stack overflow aborts
    /// the whole test process: that is how these tests fail when a part of the
    /// conversion recurses once per level, and the abort is the report. A hung
    /// conversion fails the test at the deadline.
    fn on_small_stack<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let (done, result) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .stack_size(SMALL_STACK)
            .spawn(move || {
                let _ = done.send(work());
            })
            .expect("spawn");
        match result.recv_timeout(CONVERSION_DEADLINE) {
            Ok(value) => value,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!("the conversion did not finish in {CONVERSION_DEADLINE:?}")
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("the conversion panicked")
            }
        }
    }

    fn nested(open: &str, close: &str, depth: usize, text: &str) -> String {
        format!("{}{text}{}", open.repeat(depth), close.repeat(depth))
    }

    /// Both text formats of `html`, converted on the small stack.
    fn convert_both(html: &str) -> (String, String) {
        let for_markdown = html.to_string();
        let for_text = html.to_string();
        (
            on_small_stack(move || html_to_markdown(&for_markdown)),
            on_small_stack(move || html_to_text(&for_text)),
        )
    }

    /// What a page of the hostile list keeps.
    #[derive(Clone, Copy, PartialEq)]
    enum Keeps {
        /// The word `needle` comes out, as page text.
        Needle,
        /// The converter drops what the page nests deep, as it drops it at any
        /// depth: text in inline SVG, in a template, or in the head.
        Nothing,
    }

    /// Pages built to nest as deep as their size allows. Each starts with
    /// the word `before` outside the deep part where it can, and holds the
    /// word `needle` in or after it.
    fn hostile_pages() -> Vec<(&'static str, String, Keeps)> {
        use Keeps::{Needle, Nothing};
        // Past the parse limit and the levels one chunk can add to it, so the
        // parse has to stop on its own.
        let deep = PARSE_DEPTH_LIMIT + PARSE_CHUNK / 3 + 1_000;
        let page = |name, html, keeps| (name, html, keeps);
        vec![
            page(
                "closed divs",
                nested("<div>", "</div>", deep, "<p>needle</p>"),
                Needle,
            ),
            page(
                "unclosed divs",
                format!("{}needle", "<div>".repeat(deep)),
                Needle,
            ),
            page(
                "unclosed divs in a document",
                format!("<!doctype html><html><body>{}needle", "<div>".repeat(deep)),
                Needle,
            ),
            page(
                "unclosed bold",
                format!("{}needle", "<b>".repeat(deep)),
                Needle,
            ),
            page(
                "unclosed links",
                format!("{}needle", "<a href='/x'>".repeat(deep)),
                Needle,
            ),
            page(
                "stray end tags",
                format!("{}needle", "<div></b>".repeat(deep)),
                Needle,
            ),
            page(
                "quoted angle brackets",
                format!("{}needle", "<DIV CLASS='a>b'>".repeat(deep)),
                Needle,
            ),
            page(
                "nested lists",
                format!("{}needle", "<ul><li>".repeat(deep)),
                Needle,
            ),
            page(
                "nested quotes",
                format!("{}needle", "<blockquote>".repeat(deep)),
                Needle,
            ),
            page(
                "nested tables",
                format!("{}needle", "<table><tr><td>".repeat(deep)),
                Needle,
            ),
            page(
                "nested preformatted text",
                format!("{}needle", "<pre><code><span>".repeat(deep)),
                Needle,
            ),
            page(
                "nested spans in a heading",
                format!("<h1>{}needle", "<span>".repeat(deep)),
                Needle,
            ),
            page(
                "deep inline svg",
                format!(
                    "<p>before</p><svg>{}</svg><p>needle</p>",
                    "<g>".repeat(deep)
                ),
                Needle,
            ),
            page(
                "deep inline svg, closed",
                format!(
                    "<p>before</p><svg>{}</svg><p>needle</p>",
                    nested("<g>", "</g>", deep, "<text>x</text>")
                ),
                Needle,
            ),
            page(
                "deep inline svg with html inside",
                format!(
                    "<p>before</p><svg><foreignObject>{}needle</foreignObject></svg>",
                    "<div>".repeat(deep)
                ),
                Nothing,
            ),
            page(
                "deep inline svg, self-closing",
                format!(
                    "<p>before</p><svg>{}</svg><p>needle</p>",
                    "<g/><g><path/>".repeat(deep)
                ),
                Needle,
            ),
            page(
                "deep mathml",
                format!(
                    "<p>before</p><math>{}<mi>needle</mi></math>",
                    "<mrow>".repeat(deep)
                ),
                Needle,
            ),
            page(
                "deep mathml, closed",
                format!(
                    "<p>before</p><math>{}</math><p>needle</p>",
                    nested("<mrow>", "</mrow>", deep, "<mi>x</mi>")
                ),
                Needle,
            ),
            page(
                "deep mathml, self-closing",
                format!(
                    "<p>before</p><math>{}<mi>needle</mi></math>",
                    "<mrow><mspace/>".repeat(deep)
                ),
                Needle,
            ),
            page(
                "mathml annotation in html",
                format!(
                    "<math><semantics><annotation-xml encoding='text/html'>{}needle",
                    "<div>".repeat(deep)
                ),
                Needle,
            ),
            page(
                "unclosed templates in the body",
                format!(
                    "<p>before</p><p>needle</p>{}<p>inert</p>",
                    "<template>".repeat(deep)
                ),
                Needle,
            ),
            page(
                "closed templates in the body",
                format!(
                    "<p>before</p>{}<p>needle</p>",
                    nested("<template>", "</template>", deep, "<p>inert</p>")
                ),
                Needle,
            ),
            page(
                "unclosed templates in the head",
                format!(
                    "<html><head><title>t</title>{}<meta charset=utf-8>",
                    "<template>".repeat(deep)
                ),
                Nothing,
            ),
            page(
                "closed templates in the head",
                format!(
                    "<html><head>{}</head><body><p>needle</p></body>",
                    nested("<template>", "</template>", deep, "<meta>")
                ),
                Needle,
            ),
            page(
                "tags in the title",
                format!(
                    "<html><head><title>{}</title></head><body><p>needle</p></body></html>",
                    "<div>".repeat(deep)
                ),
                Needle,
            ),
            page(
                "deep body after a head",
                format!(
                    "<html><head><title>t</title><meta charset=utf-8><link rel=x></head>\
                     <body>{}needle",
                    "<section>".repeat(deep)
                ),
                Needle,
            ),
            page(
                "head content that never ends",
                format!(
                    "<html><head>{}<body><p>needle</p>",
                    "<script>1</script><style>a{}</style><noscript>".repeat(deep)
                ),
                Nothing,
            ),
            page(
                "deep select",
                format!("<select>{}needle", "<option><div>".repeat(deep)),
                Needle,
            ),
            page(
                "quote markers in text",
                format!("<p>{}needle</p>", "> ".repeat(deep)),
                Needle,
            ),
            page(
                "quote markers in text after a break",
                format!("<p>a<br>{}needle</p>", "&gt; ".repeat(deep)),
                Needle,
            ),
            page(
                "list markers in text",
                format!("<p>{}needle</p>", "- ".repeat(deep)),
                Needle,
            ),
            page(
                "list markers in text, numbered",
                format!("<p>{}needle</p>", "1. ".repeat(deep)),
                Needle,
            ),
            page(
                "brackets in text",
                format!("<p>{}needle</p>", "[".repeat(deep)),
                Needle,
            ),
            page(
                "emphasis marks in text",
                format!("<p>{}needle</p>", "*_".repeat(deep)),
                Needle,
            ),
            page(
                "backticks in text",
                format!("<p>{}needle</p>", "`".repeat(deep)),
                Needle,
            ),
            page(
                "deep form",
                format!("{}needle", "<form><fieldset><legend>".repeat(deep)),
                Needle,
            ),
        ]
    }

    /// The most levels any node sits below `root`, counted with a stack of
    /// its own.
    fn tree_depth(root: &Handle) -> usize {
        let mut deepest = 0;
        let mut pending = vec![(Rc::clone(root), 0usize)];
        while let Some((node, depth)) = pending.pop() {
            deepest = deepest.max(depth);
            pending.extend(
                node.children
                    .borrow()
                    .iter()
                    .map(|child| (Rc::clone(child), depth + 1)),
            );
        }
        deepest
    }

    #[test]
    fn a_page_at_the_depth_limit_still_converts_to_markdown() {
        let html = nested("<div>", "</div>", MAX_DEPTH - 8, "<h1>Deep</h1><p>text</p>");
        let markdown = on_small_stack(move || html_to_markdown(&html));
        assert!(markdown.starts_with("# Deep"), "{markdown}");
        assert!(!markdown.contains("too deeply"), "{markdown}");
    }

    #[test]
    fn the_deepest_page_the_limit_allows_converts_on_the_small_stack() {
        // The elements that take the most stack per level in htmd: lists,
        // quotes, tables, links, code and emphasis, each nested to the limit.
        for open in [
            "<ul><li>",
            "<ol><li>",
            "<blockquote>",
            "<table><tbody><tr><td>",
            "<a href='/x'>",
            "<pre><code>",
            "<em><strong>",
            "<span>",
            "<dl><dd>",
        ] {
            let levels = (MAX_DEPTH - 8) / open.matches('<').count();
            let html = format!("<h1>Top</h1>{}<p>needle</p>", open.repeat(levels));
            let (markdown, text) = convert_both(&html);
            assert!(markdown.contains("needle"), "{open}: {markdown}");
            assert!(text.contains("needle"), "{open}: {text}");
            assert!(!markdown.contains("too deeply"), "{open}: {markdown}");
        }
    }

    #[test]
    fn a_page_nested_past_the_limit_keeps_its_text_and_its_markup_elsewhere() {
        let html = format!(
            "<h1>Top</h1><p>before</p>{}<h2>after</h2>",
            nested("<div>", "</div>", MAX_DEPTH + 100, "<p>needle</p>")
        );
        let (markdown, text) = convert_both(&html);
        assert!(markdown.contains(TOO_DEEP_NOTE), "{markdown}");
        assert!(markdown.contains("# Top"), "{markdown}");
        assert!(markdown.contains("needle"), "{markdown}");
        assert!(markdown.contains("## after"), "{markdown}");
        assert!(text.contains("needle"), "{text}");
        assert!(text.contains("\n\nafter"), "{text}");
        assert!(!text.contains('#'), "{text}");
    }

    #[test]
    fn every_hostile_page_converts_on_the_small_stack_and_keeps_its_words() {
        for (name, html, keeps) in hostile_pages() {
            let (markdown, text) = convert_both(&html);
            if keeps == Keeps::Needle {
                assert!(markdown.contains("needle"), "{name}: {markdown:.200}");
                assert!(text.contains("needle"), "{name}: {text:.200}");
            }
            if html.starts_with("<p>before") {
                assert!(markdown.contains("before"), "{name}: {markdown:.200}");
            }
            assert_parse_bounded(name, html);
        }
    }

    /// The parser's work on `html` stays bounded, counted and not timed. It
    /// looks through its stack of open elements for most start tags, so its
    /// cost grows with the nesting times the elements: unbounded, 20 000
    /// unclosed `<div>`s took 18 seconds, and the hostile pages minutes.
    /// The parse of what the converter reads must stop near
    /// [`PARSE_DEPTH_LIMIT`] and [`MAX_ELEMENTS`]. One chunk can pass either
    /// limit before the parse notices: a level for each tag of at least
    /// three bytes, and the formatting elements the page reopens.
    fn assert_parse_bounded(name: &str, html: String) {
        let (depth, built) = on_small_stack(move || {
            let (cut, _) = cut_html(&html);
            let (tree, _, _) = parse(cut);
            (tree_depth(&tree), element_count(&tree))
        });
        assert!(
            depth <= PARSE_DEPTH_LIMIT + PARSE_CHUNK / 3 + 1,
            "{name}: depth {depth}"
        );
        assert!(built <= 2 * MAX_ELEMENTS, "{name}: {built} elements");
    }

    #[test]
    fn a_hostile_page_leaves_a_tree_no_deeper_than_the_limit() {
        // The converter, the flattening and the title all read this tree.
        for (name, html, _) in hostile_pages() {
            let depth = on_small_stack(move || {
                let (tree, _, _) = parse(&html);
                cap_depth(&tree, MAX_DEPTH);
                tree_depth(&tree)
            });
            // The text that replaces the children of an element at the limit
            // sits one level below it.
            assert!(depth <= MAX_DEPTH + 1, "{name}: {depth}");
        }
    }

    #[test]
    fn a_page_past_the_markup_limit_converts_whether_it_is_wide_or_deep() {
        let wide = {
            let words = "Some text with a link in it. ".repeat(8);
            let row = format!("<tr><td><a href='/p'>cell</a></td><td><em>{words}</em></td></tr>");
            let item = format!("<li>entry <code>x</code> and <strong>{words}</strong></li>");
            let para = format!("<p>{words}<a href='https://example.com/a'>a link</a>.</p>");
            let shortest = row.len().min(item.len()).min(para.len());
            let each = MAX_HTML_BYTES / 3 / shortest + 1;
            format!(
                "<html><head><title>Big</title></head><body><p>needle</p>\
                 <table>{}</table><ul>{}</ul>{}</body></html>",
                row.repeat(each),
                item.repeat(each),
                para.repeat(each)
            )
        };
        let deep = format!("needle{}", "<div>".repeat(MAX_HTML_BYTES / 5 + 1_000));
        for (name, html, too_deep) in [("wide", wide, false), ("deep", deep, true)] {
            // Past the markup the converter reads, and the words that count
            // come first.
            assert!(html.len() > MAX_HTML_BYTES, "{name}: {}", html.len());
            let (markdown, text) = convert_both(&html);
            assert!(markdown.contains("needle"), "{name}: {markdown:.200}");
            assert!(text.contains("needle"), "{name}: {text:.200}");
            assert!(markdown.contains(HTML_CUT_NOTE), "{name}: {markdown:.200}");
            assert_eq!(markdown.contains(TOO_DEEP_NOTE), too_deep, "{name}");
        }
    }

    #[test]
    fn self_closing_tags_in_foreign_content_open_nothing() {
        let paths = "<path d='M0 0'/>".repeat(5_000);
        let spaces = "<mspace/>".repeat(5_000);
        let html = format!(
            "<html><body><h1>Chart</h1><p>important text</p><svg>{paths}</svg>\
             <math><mi>x</mi>{spaces}</math><p>after</p></body></html>"
        );
        let (markdown, text) = convert_both(&html);
        assert!(!markdown.contains("too deeply"), "{markdown}");
        assert!(markdown.contains("# Chart"), "{markdown}");
        assert!(markdown.contains("important text"), "{markdown}");
        assert!(markdown.contains("after"), "{markdown}");
        assert!(text.contains("important text"), "{text}");
        assert!(!text.contains("too deeply"), "{text}");
    }

    #[test]
    fn markup_the_parser_closes_on_its_own_is_long_and_not_deep() {
        let unclosed = "<ul>".to_string() + &"<li>item".repeat(10_000) + "</ul>";
        let paragraphs = "<p>one".repeat(10_000);
        let table = "<table>".to_string() + &"<tr><td>cell".repeat(10_000) + "</table>";
        let void = "<br><img src=a><hr>".repeat(10_000);
        let script = format!("<script>{}</script>", "<div>".repeat(10_000));
        let comment = format!("<!--{}-->", "<div>".repeat(10_000));
        let text = "a < b and 1 <2 ".repeat(10_000);
        let closed = "<div><span>x</span></div>".repeat(10_000);
        let links = "<a href='/x'>link".repeat(1_000);
        let options = "<select>".to_string() + &"<option>o".repeat(10_000) + "</select>";
        for html in [
            unclosed, paragraphs, table, void, script, comment, text, closed, links, options,
        ] {
            let name = html[..30].to_string();
            let (tree, unparsed, _) = parse(&html);
            assert!(unparsed.is_empty(), "{name}");
            assert!(!cap_depth(&tree, MAX_DEPTH), "{name}");
        }
    }

    #[test]
    fn the_parse_stops_after_the_limit_and_hands_back_the_rest() {
        on_small_stack(|| {
            let html = format!("{}needle", "<div>".repeat(50_000));
            let (tree, unparsed, _) = parse(&html);
            assert!(!unparsed.is_empty());
            assert!(unparsed.ends_with("needle"));
            // One chunk of tags can pass the limit before the parse notices.
            assert!(tree_depth(&tree) <= PARSE_DEPTH_LIMIT + PARSE_CHUNK / 5 + 1);
            assert_eq!(plain_text(unparsed), "needle");
            // A page that nests a few hundred levels and comes back up is
            // one tree.
            let html = nested("<div>", "</div>", PARSE_DEPTH_LIMIT - 50, "needle");
            assert!(parse(&html).1.is_empty());
        });
    }

    #[test]
    fn the_unparsed_rest_of_a_page_reads_as_words() {
        let rest = "<p>one</p><script>track(<b>)</script><style>a{}</style>\
            <p>two &amp; <i>three</i></p><!-- no --><title>t</title>\
            <textarea>four</textarea><p>five";
        assert_eq!(plain_text(rest), "one two & three four five");
        assert_eq!(plain_text(""), "");
    }

    #[test]
    fn the_depth_cap_flattens_one_element_and_leaves_the_rest() {
        let html = format!(
            "<div><p>kept</p><div>{}</div></div>",
            nested(
                "<section>",
                "</section>",
                20,
                "<b>bold</b> <script>x</script><i>word</i>"
            )
        );
        let (tree, _, _) = parse(&html);
        assert!(cap_depth(&tree, 8));
        let markdown = HtmlToMarkdown::new().tree_to_markdown(&tree);
        assert!(markdown.contains("kept"), "{markdown}");
        assert!(markdown.contains("bold word"), "{markdown}");
        assert!(!markdown.contains("**"), "{markdown}");
        assert!(!markdown.contains('x'), "{markdown}");
        assert!(!cap_depth(&tree, 8));
    }

    #[test]
    fn the_title_is_the_text_of_the_html_title_element() {
        assert_eq!(
            html_to_markdown("<title> A &amp;\n B </title><p>x</p>"),
            "Title: A & B\n\nx"
        );
        // A title inside inline SVG is a caption, not the page title.
        assert_eq!(
            html_to_markdown("<svg><title>caption</title></svg><p>x</p>"),
            "x"
        );
        // Tags in a title are text.
        assert_eq!(
            html_to_markdown("<title>a <b>b</b></title><p>x</p>"),
            "Title: a <b>b</b>\n\nx"
        );
    }

    #[test]
    fn a_title_full_of_tags_does_not_nest() {
        let html = format!(
            "<html><head><title>{}</title></head><body><p>hi</p></body></html>",
            "<div>".repeat(50_000)
        );
        let (markdown, text) = convert_both(&html);
        assert!(markdown.starts_with("Title: <div><div>"), "{markdown:.60}");
        assert!(markdown.ends_with("\n\nhi"), "{markdown:.60}");
        assert!(text.ends_with("\n\nhi"), "{text:.60}");
    }

    #[test]
    fn the_text_of_a_page_too_deep_skips_scripts_and_keeps_the_title() {
        let html = format!(
            "<title>Maze</title><script>track()</script>{}<p>one</p> <p>two</p>",
            "<div>".repeat(400)
        );
        let text = on_small_stack(move || html_to_text(&html));
        assert!(text.starts_with("Title: Maze"), "{text}");
        assert!(text.contains("one two"), "{text}");
        assert!(!text.contains("track"), "{text}");
    }

    /// What the tool may return, spelled out so that a bound that is changed
    /// or lost in the code does not move the test with it.
    const ONE_MIB: usize = 1024 * 1024;

    /// `html` padded with `line` to `size` bytes.
    fn fill_to(size: usize, head: &str, line: &str, tail: &str) -> String {
        let room = size - head.len() - tail.len();
        let mut html = String::with_capacity(size);
        html.push_str(head);
        html.push_str(&line.repeat(room / line.len()));
        html.push_str(tail);
        html
    }

    /// A page a little past what the converter reads.
    const PAST_THE_LIMIT: usize = MAX_HTML_BYTES + 64 * 1024;

    fn assert_bounded(name: &str, html_len: usize, converted: (String, String)) {
        let (markdown, text) = converted;
        assert!(html_len > MAX_HTML_BYTES, "{name}: {html_len}");
        for (format, out) in [("markdown", &markdown), ("text", &text)] {
            assert!(out.len() <= ONE_MIB, "{name} {format}: {}", out.len());
            assert!(out.contains(HTML_CUT_NOTE), "{name} {format}: {:.100}", out);
            assert!(!out.trim().is_empty(), "{name} {format}");
        }
    }

    #[test]
    fn a_page_past_the_markup_limit_converts_to_a_bounded_text() {
        // Paragraphs of text, as few elements as the size allows: the cut
        // and the output limit are under test, not the element limit.
        let paragraph = format!("<p>{}</p>", "words of a long paragraph ".repeat(40));
        let html = fill_to(
            PAST_THE_LIMIT,
            "<html><body>",
            &paragraph,
            "<p>needle</p></body></html>",
        );
        let len = html.len();
        assert_bounded("paragraphs", len, convert_both(&html));
    }

    #[test]
    fn markup_is_cut_after_a_tag_and_never_inside_a_character() {
        // A tag and a four-byte character astride the budget.
        let filler = "<p>é</p>".repeat(MAX_HTML_BYTES / 9);
        let html = format!("{filler}<p>😀 <a href=\"/x\">link</a></p>{filler}");
        let (cut, was_cut) = cut_html(&html);
        assert!(was_cut);
        assert!(cut.len() <= MAX_HTML_BYTES);
        assert!(cut.ends_with('>'), "{}", &cut[cut.len() - 20..]);
        let (kept, was_cut) = cut_html("<p>short</p>");
        assert_eq!((kept, was_cut), ("<p>short</p>", false));
        // No tag to end on: the cut falls on a character.
        let words = "é".repeat(MAX_HTML_BYTES);
        let (cut, was_cut) = cut_html(&words);
        assert!(was_cut && cut.len() == MAX_HTML_BYTES);
    }

    #[test]
    fn a_page_under_the_limits_carries_no_note() {
        let markdown = html_to_markdown("<p>one</p><blockquote><p>two</p></blockquote>");
        assert_eq!(markdown, "one\n\n> two");
    }

    #[test]
    fn text_past_the_output_limit_is_cut_with_a_note_that_survives() {
        let lines = "line of text\n".repeat(MAX_OUTPUT_BYTES / 10);
        let out = limit_output(&lines, &[HTML_CUT_NOTE]);
        assert!(
            out.len() <= MAX_OUTPUT_BYTES - FRAME_RESERVE,
            "{}",
            out.len()
        );
        assert!(
            out.ends_with(OUTPUT_CUT_NOTE),
            "{}",
            &out[out.len() - 200..]
        );
        assert!(out.contains(HTML_CUT_NOTE));
        // The cut falls at the end of a line.
        let body = out.split("\n\n[the page holds").next().unwrap();
        assert!(
            body.ends_with("line of text"),
            "{}",
            &body[body.len() - 40..]
        );
        assert_eq!(limit_output("fits", &[]), "fits");
        assert_eq!(
            limit_output("  keeps its edges\n", &[]),
            "  keeps its edges\n"
        );
    }

    #[test]
    fn markup_that_makes_the_parser_build_many_elements_stays_bounded() {
        // After `</div>` closes 400 formatting elements that differ in an
        // attribute, the text in the next `<div>` reopens all of them. A
        // dozen bytes made 400 elements: 600 MB of tree from 2 MiB. The
        // limit and the formatting elements are fewer here, so the page is
        // a few kilobytes.
        const LIMIT: usize = 3_000;
        const FORMATS: usize = 50;
        let formats: String = (0..FORMATS).map(|i| format!("<b class={i}>")).collect();
        let head = format!("<html><body><div>{formats}</div>");
        // More than one chunk of the parse: it stops with part of the page
        // left. Unbounded, the page builds several times the limit.
        let repeats = 2 * (PARSE_CHUNK / "<div>x</div>".len() + 1);
        let html = format!("{head}{}</body></html>", "<div>x</div>".repeat(repeats));
        let page = convert_capped(&html, LIMIT);
        assert!(page.too_many);
        let markdown = page.join(&page.body);
        let text = page.join(&markdown_to_text(&page.body));
        for out in [&markdown, &text] {
            assert!(out.contains(TOO_MANY_NOTE), "{out:.200}");
        }
        // The work is bounded by the elements the parse builds. One chunk of
        // `<div>x</div>` can pass the limit before the parse notices, each
        // reopening the formatting elements.
        let built = on_small_stack(move || {
            let (tree, unparsed, too_many) = parse_capped(&html, LIMIT);
            assert!(too_many && !unparsed.is_empty());
            element_count(&tree)
        });
        let one_chunk = (PARSE_CHUNK / "<div>x</div>".len() + 1) * (FORMATS + 1);
        assert!(built <= LIMIT + one_chunk, "{built}");
    }

    /// The elements under `root`, counted with a stack of its own.
    fn element_count(root: &Handle) -> usize {
        let mut count = 0;
        let mut pending = vec![Rc::clone(root)];
        while let Some(node) = pending.pop() {
            if matches!(node.data, NodeData::Element { .. }) {
                count += 1;
            }
            pending.extend(node.children.borrow().iter().map(Rc::clone));
        }
        count
    }
}
