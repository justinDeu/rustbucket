//! The host side of the `input` render node (design 5.3.1): the one line
//! editor the input node, the Lua picker's query and the main input share,
//! the state of every field by (window or panel, node id), and the painter.
//!
//! Lua declares a field; the host owns what is typed into it. A key edits
//! the state here and the frame paints the cached node from it, so typing
//! calls no `render` and no Lua besides the `change` event.

use crate::input_layout::{self, WrapCache};
use crate::keymap::KeyChord;
use crate::render_tree::InputNode;
use crate::theme::ThemeRegistry;
use ratatui::layout::{Position, Rect};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

// ---------------------------------------------------------------------------
// The editor
// ---------------------------------------------------------------------------

/// Edits on a text and a byte cursor into it. Moves and deletes go by
/// grapheme, so a combining mark or a joined emoji is one step. Words are
/// runs of non-whitespace, as the main input's `<C-w>` has them.
pub(crate) mod edit {
    use unicode_segmentation::UnicodeSegmentation;

    /// The cursor on a char boundary inside `text`.
    pub fn clamp(text: &str, cursor: usize) -> usize {
        text.floor_char_boundary(cursor.min(text.len()))
    }

    /// The start of the grapheme before `cursor`.
    pub fn prev_grapheme(text: &str, cursor: usize) -> usize {
        let cursor = clamp(text, cursor);
        text[..cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(at, _)| at)
    }

    /// The end of the grapheme at `cursor`.
    pub fn next_grapheme(text: &str, cursor: usize) -> usize {
        let cursor = clamp(text, cursor);
        text[cursor..]
            .graphemes(true)
            .next()
            .map_or(text.len(), |g| cursor + g.len())
    }

    pub fn insert(text: &mut String, cursor: &mut usize, s: &str) {
        *cursor = clamp(text, *cursor);
        text.insert_str(*cursor, s);
        *cursor += s.len();
    }

    /// Delete `text[from..to]` and leave the cursor at `from`. True when
    /// anything went.
    fn cut(text: &mut String, cursor: &mut usize, from: usize, to: usize) -> bool {
        if from >= to {
            return false;
        }
        text.drain(from..to);
        *cursor = from;
        true
    }

    pub fn delete_before(text: &mut String, cursor: &mut usize) -> bool {
        let to = clamp(text, *cursor);
        let from = prev_grapheme(text, to);
        cut(text, cursor, from, to)
    }

    pub fn delete_at(text: &mut String, cursor: &mut usize) -> bool {
        let from = clamp(text, *cursor);
        let to = next_grapheme(text, from);
        cut(text, cursor, from, to)
    }

    /// The start of the word before `cursor`, past the whitespace before it.
    pub fn word_left(text: &str, cursor: usize) -> usize {
        let cursor = clamp(text, cursor);
        let head = &text[..cursor];
        let end = head.trim_end().len();
        head[..end].rfind(char::is_whitespace).map_or(0, |at| {
            at + head[at..].chars().next().map_or(1, char::len_utf8)
        })
    }

    /// The end of the word at or after `cursor`, past the whitespace before it.
    pub fn word_right(text: &str, cursor: usize) -> usize {
        let cursor = clamp(text, cursor);
        let tail = &text[cursor..];
        let skip = tail.len() - tail.trim_start().len();
        let word = &tail[skip..];
        cursor + skip + word.find(char::is_whitespace).unwrap_or(word.len())
    }

    pub fn delete_word_before(text: &mut String, cursor: &mut usize) -> bool {
        let to = clamp(text, *cursor);
        let from = word_left(text, to);
        cut(text, cursor, from, to)
    }

    pub fn delete_word_after(text: &mut String, cursor: &mut usize) -> bool {
        let from = clamp(text, *cursor);
        let to = word_right(text, from);
        cut(text, cursor, from, to)
    }

    pub fn line_start(text: &str, cursor: usize) -> usize {
        let cursor = clamp(text, cursor);
        text[..cursor].rfind('\n').map_or(0, |at| at + 1)
    }

    pub fn line_end(text: &str, cursor: usize) -> usize {
        let cursor = clamp(text, cursor);
        text[cursor..]
            .find('\n')
            .map_or(text.len(), |at| cursor + at)
    }

    pub fn kill_to_line_start(text: &mut String, cursor: &mut usize) -> bool {
        let to = clamp(text, *cursor);
        let from = line_start(text, to);
        cut(text, cursor, from, to)
    }

    pub fn kill_to_line_end(text: &mut String, cursor: &mut usize) -> bool {
        let from = clamp(text, *cursor);
        let to = line_end(text, from);
        cut(text, cursor, from, to)
    }
}

/// What a key does in a field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EditKey {
    Insert(char),
    DeleteBefore,
    DeleteAt,
    Left,
    Right,
    WordLeft,
    WordRight,
    Home,
    End,
    DeleteWordBefore,
    DeleteWordAfter,
    KillStart,
    KillEnd,
    Submit,
    Newline,
    Up,
    Down,
}

/// The editor key `chord` is, per the table of 5.3.1. Printable characters
/// come in as `Insert`.
pub(crate) fn edit_key(chord: &KeyChord) -> Option<EditKey> {
    use EditKey::*;
    if let Some(c) = super::helpers::chord_to_char(chord) {
        return Some(Insert(c));
    }
    let (c, a, s) = (chord.ctrl, chord.alt, chord.shift);
    Some(match chord.key.as_str() {
        "backspace" if a || c => DeleteWordBefore,
        "backspace" => DeleteBefore,
        "h" if c && !a => DeleteBefore,
        "delete" if !c && !a => DeleteAt,
        "left" if c || a => WordLeft,
        "left" => Left,
        "right" if c || a => WordRight,
        "right" => Right,
        "b" if c && !a => Left,
        "f" if c && !a => Right,
        "b" if a && !c => WordLeft,
        "f" if a && !c => WordRight,
        "home" => Home,
        "end" => End,
        "a" if c && !a => Home,
        "e" if c && !a => End,
        "w" if c && !a => DeleteWordBefore,
        "d" if a && !c => DeleteWordAfter,
        "u" if c && !a => KillStart,
        "k" if c && !a => KillEnd,
        "enter" if s || a => Newline,
        "enter" if !c => Submit,
        "j" if c && !a => Newline,
        "up" if !c && !a && !s => Up,
        "down" if !c && !a && !s => Down,
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Field state
// ---------------------------------------------------------------------------

/// Whose fields: a `rb.ui.win` window or a panel.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum FieldOwner {
    Win(u64),
    Panel(String),
}

/// Most fields one window or panel holds.
pub(crate) const MAX_FIELDS: usize = 64;
/// Largest value any field takes (`max_bytes` is capped here).
pub(crate) const MAX_FIELD_BYTES: usize = 1024 * 1024;
/// Entries a history ring keeps.
const HISTORY_CAP: usize = 100;
/// History rings the host keeps.
const MAX_HISTORIES: usize = 256;

/// One field: what is typed and how the node last declared it.
pub(crate) struct Field {
    pub value: String,
    pub cursor: usize,
    multiline: bool,
    max_bytes: usize,
    history: Option<String>,
    /// While recalling: the ring index shown, and the text typed before.
    recall: Option<(usize, String)>,
    /// Single line: the first cell shown.
    scroll: usize,
    /// The text width of the last paint, which `<Up>`/`<Down>` move over.
    width: usize,
    wrap: WrapCache,
    /// Whether a node has declared the field yet. The value can predate the
    /// first declare (`rb.ui.field.set` before a draw, or the node's
    /// `default`), so the first declare folds it to the field's line shape
    /// and caps it at the node's `max_bytes`.
    declared: bool,
}

impl Field {
    fn new(value: String) -> Self {
        let cursor = value.len();
        Self {
            value,
            cursor,
            multiline: false,
            max_bytes: 65536,
            history: None,
            recall: None,
            scroll: 0,
            width: 1,
            wrap: WrapCache::default(),
            declared: false,
        }
    }

    fn declare(&mut self, node: &InputNode) {
        let first = !self.declared;
        self.declared = true;
        self.multiline = node.multiline;
        self.max_bytes = node.max_bytes;
        self.history.clone_from(&node.history);
        if first {
            // The node has said what the field takes, so a value that
            // arrived before it folds and caps now: what a submit delivers
            // is what was painted.
            let value = self.clean(&self.value);
            self.value = value;
            self.cursor = edit::clamp(&self.value, self.cursor);
            self.cap();
        }
    }

    /// Hold the value at `max_bytes`, cut on a char boundary, the cursor
    /// pulled in with it.
    fn cap(&mut self) {
        if self.value.len() > self.max_bytes {
            self.value
                .truncate(self.value.floor_char_boundary(self.max_bytes));
            self.cursor = self.cursor.min(self.value.len());
        }
    }

    /// Replace the value, as `rb.ui.field.set` and history recall do.
    pub fn set(&mut self, value: String, cursor: Option<usize>) {
        self.cursor = edit::clamp(&value, cursor.unwrap_or(value.len()));
        self.value = value;
    }

    /// Text that fits the field: one line keeps no line break.
    fn clean(&self, text: &str) -> String {
        let text = super::paste::normalize_paste(text);
        if self.multiline {
            text
        } else {
            text.replace(['\n', '\t'], " ")
        }
    }

    /// Insert pasted `text` as one edit. False when it is empty or would
    /// pass `max_bytes`.
    pub fn paste(&mut self, text: &str) -> bool {
        let text = self.clean(text);
        if text.is_empty() || self.value.len() + text.len() > self.max_bytes {
            return false;
        }
        edit::insert(&mut self.value, &mut self.cursor, &text);
        self.recall = None;
        true
    }

    /// Where `<Up>`/`<Down>` lands inside a multiline value, `None` on its
    /// first or last row.
    fn move_row(&mut self, delta: isize) -> Option<usize> {
        if !self.multiline {
            return None;
        }
        let rows = self.wrap.rows(&self.value, self.width);
        input_layout::move_vertical(&self.value, rows, self.cursor, delta)
    }

    /// Recall an older (`-1`) or newer (`1`) history entry. False when there
    /// is none in that direction.
    fn recall(&mut self, delta: isize, histories: &HashMap<String, VecDeque<String>>) -> bool {
        let Some(ring) = self.history.as_ref().and_then(|h| histories.get(h)) else {
            return false;
        };
        let len = ring.len();
        let (shown, draft) = match self.recall.take() {
            Some(state) => state,
            None if delta < 0 && len > 0 => (len, self.value.clone()),
            None => return false,
        };
        let next = shown as isize + delta;
        if next < 0 {
            self.recall = Some((shown, draft));
            return false;
        }
        let next = next as usize;
        if next >= len {
            // Past the newest entry: the draft comes back.
            self.set(draft, None);
            return true;
        }
        self.set(ring[next].clone(), None);
        self.recall = Some((next, draft));
        true
    }

    /// Apply `key`. What it did, for the events.
    fn apply(&mut self, key: EditKey, histories: &HashMap<String, VecDeque<String>>) -> Outcome {
        use EditKey::*;
        let (text, cur) = (&mut self.value, &mut self.cursor);
        let changed = match key {
            Insert(c) => {
                if text.len() + c.len_utf8() > self.max_bytes {
                    return Outcome::Handled;
                }
                let mut buf = [0u8; 4];
                edit::insert(text, cur, c.encode_utf8(&mut buf));
                true
            }
            Newline if self.multiline => {
                if text.len() + 1 > self.max_bytes {
                    return Outcome::Handled;
                }
                edit::insert(text, cur, "\n");
                true
            }
            Newline => return Outcome::Handled,
            DeleteBefore => edit::delete_before(text, cur),
            DeleteAt => edit::delete_at(text, cur),
            DeleteWordBefore => edit::delete_word_before(text, cur),
            DeleteWordAfter => edit::delete_word_after(text, cur),
            KillStart => edit::kill_to_line_start(text, cur),
            KillEnd => edit::kill_to_line_end(text, cur),
            Left => {
                *cur = edit::prev_grapheme(text, *cur);
                false
            }
            Right => {
                *cur = edit::next_grapheme(text, *cur);
                false
            }
            WordLeft => {
                *cur = edit::word_left(text, *cur);
                false
            }
            WordRight => {
                *cur = edit::word_right(text, *cur);
                false
            }
            Home => {
                *cur = edit::line_start(text, *cur);
                false
            }
            End => {
                *cur = edit::line_end(text, *cur);
                false
            }
            Submit => return Outcome::Submit,
            Up | Down => {
                let delta = if key == Up { -1 } else { 1 };
                if let Some(to) = self.move_row(delta) {
                    self.cursor = to;
                    return Outcome::Handled;
                }
                if self.history.is_none() {
                    return Outcome::NotMine;
                }
                return if self.recall(delta, histories) {
                    Outcome::Changed
                } else {
                    Outcome::Handled
                };
            }
        };
        if changed {
            self.recall = None;
            Outcome::Changed
        } else {
            Outcome::Handled
        }
    }
}

/// What a key did to a field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Not an editor key here: it routes on.
    NotMine,
    /// Moved the cursor, or refused an edit.
    Handled,
    /// The value changed.
    Changed,
    Submit,
}

/// The fields of one window or panel.
#[derive(Default)]
pub(crate) struct OwnerFields {
    fields: BTreeMap<String, Field>,
    /// The field that takes the keys, as the last paint found it.
    pub active: Option<String>,
    first_seen: Option<String>,
    focus_seen: Option<String>,
    /// Screen cells of the cursors the last paint drew.
    cells: Vec<(String, Position)>,
}

/// Every field's state and the history rings. Shared by the runtime, the
/// painter and `rb.ui.field`.
#[derive(Default)]
pub struct InputStore {
    owners: HashMap<FieldOwner, OwnerFields>,
    histories: HashMap<String, VecDeque<String>>,
}

/// What an event tells Lua.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputEvent {
    pub id: String,
    pub kind: &'static str,
    pub value: String,
    pub cursor: usize,
}

impl InputStore {
    pub(crate) fn field(&self, owner: &FieldOwner, id: &str) -> Option<&Field> {
        self.owners.get(owner)?.fields.get(id)
    }

    /// The field that takes `owner`'s keys.
    pub(crate) fn active(&self, owner: &FieldOwner) -> Option<&str> {
        self.owners.get(owner)?.active.as_deref()
    }

    /// `rb.ui.field.set`: create or replace. False past the field cap.
    pub(crate) fn set(
        &mut self,
        owner: FieldOwner,
        id: &str,
        value: String,
        cursor: Option<usize>,
    ) -> bool {
        let fields = &mut self.owners.entry(owner).or_default().fields;
        if let Some(field) = fields.get_mut(id) {
            let value = field.clean(&value);
            field.set(value, cursor);
            field.cap();
            field.recall = None;
            return true;
        }
        if fields.len() >= MAX_FIELDS {
            return false;
        }
        // A field no node has declared yet takes the value raw: whether it
        // folds line breaks, and how many bytes it takes, are the node's to
        // say, and the first declare applies both.
        let mut field = Field::new(String::new());
        field.set(super::paste::normalize_paste(&value), cursor);
        fields.insert(id.to_string(), field);
        true
    }

    /// Forget a closed window's or a removed panel's fields.
    pub(crate) fn drop_owner(&mut self, owner: &FieldOwner) {
        self.owners.remove(owner);
    }

    /// Apply an editor key to `owner`'s active field.
    pub(crate) fn key(
        &mut self,
        owner: &FieldOwner,
        key: EditKey,
    ) -> Option<(Outcome, InputEvent)> {
        let fields = self.owners.get_mut(owner)?;
        let id = fields.active.clone()?;
        let field = fields.fields.get_mut(&id)?;
        let outcome = field.apply(key, &self.histories);
        if outcome == Outcome::Submit
            && let Some(name) = field.history.clone()
            && !field.value.is_empty()
        {
            let value = field.value.clone();
            field.recall = None;
            self.push_history(&name, value);
        }
        let field = self.owners.get(owner)?.fields.get(&id)?;
        let kind = match outcome {
            Outcome::Submit => "submit",
            _ => "change",
        };
        Some((outcome, event(&id, kind, field)))
    }

    /// Put pasted text into `owner`'s active field. The `change` event when
    /// it took it.
    pub(crate) fn paste(&mut self, owner: &FieldOwner, text: &str) -> Option<InputEvent> {
        let fields = self.owners.get_mut(owner)?;
        let id = fields.active.clone()?;
        let field = fields.fields.get_mut(&id)?;
        field.paste(text).then(|| event(&id, "change", field))
    }

    /// The `cancel` event of `owner`'s active field.
    pub(crate) fn cancel(&self, owner: &FieldOwner) -> Option<InputEvent> {
        let fields = self.owners.get(owner)?;
        let id = fields.active.as_deref()?;
        Some(event(id, "cancel", fields.fields.get(id)?))
    }

    fn push_history(&mut self, name: &str, value: String) {
        if !self.histories.contains_key(name) && self.histories.len() >= MAX_HISTORIES {
            return;
        }
        let ring = self.histories.entry(name.to_string()).or_default();
        if ring.back() == Some(&value) {
            return;
        }
        if ring.len() >= HISTORY_CAP {
            ring.pop_front();
        }
        ring.push_back(value);
    }

    #[cfg(test)]
    pub(crate) fn history(&self, name: &str) -> Vec<String> {
        self.histories
            .get(name)
            .map(|r| r.iter().cloned().collect())
            .unwrap_or_default()
    }
}

fn event(id: &str, kind: &'static str, field: &Field) -> InputEvent {
    InputEvent {
        id: id.to_string(),
        kind,
        value: field.value.clone(),
        cursor: field.cursor,
    }
}

// ---------------------------------------------------------------------------
// Painting
// ---------------------------------------------------------------------------

struct Scope {
    store: Arc<Mutex<InputStore>>,
    owner: FieldOwner,
}

thread_local! {
    /// The window or panel being painted, so the painter finds its fields.
    static SCOPE: RefCell<Option<Scope>> = const { RefCell::new(None) };
}

/// Paint inside `owner`'s scope: an `input` node `f` paints draws the field
/// state of `owner`. Returns what `f` returned and the screen cell of the
/// active field's cursor, when one was drawn.
pub(crate) fn paint_scope<R>(
    store: &Arc<Mutex<InputStore>>,
    owner: FieldOwner,
    f: impl FnOnce() -> R,
) -> (R, Option<Position>) {
    if let Ok(mut s) = store.lock()
        && let Some(fields) = s.owners.get_mut(&owner)
    {
        fields.first_seen = None;
        fields.focus_seen = None;
        fields.cells.clear();
    }
    let previous = SCOPE.with(|slot| {
        slot.borrow_mut().replace(Scope {
            store: store.clone(),
            owner: owner.clone(),
        })
    });
    let out = f();
    SCOPE.with(|slot| *slot.borrow_mut() = previous);
    let Ok(mut s) = store.lock() else {
        return (out, None);
    };
    let Some(fields) = s.owners.get_mut(&owner) else {
        return (out, None);
    };
    fields.active = fields.focus_seen.take().or(fields.first_seen.take());
    let cell = fields.active.as_ref().and_then(|id| {
        fields
            .cells
            .iter()
            .find(|(cell_id, _)| cell_id == id)
            .map(|(_, pos)| *pos)
    });
    (out, cell)
}

/// Measure inside `owner`'s scope: `preferred_height` of an `input` node
/// reads the field's value. Nothing is marked as drawn.
pub(crate) fn measure_scope<R>(
    store: &Arc<Mutex<InputStore>>,
    owner: FieldOwner,
    f: impl FnOnce() -> R,
) -> R {
    let previous = SCOPE.with(|slot| {
        slot.borrow_mut().replace(Scope {
            store: store.clone(),
            owner,
        })
    });
    let out = f();
    SCOPE.with(|slot| *slot.borrow_mut() = previous);
    out
}

/// Run `f` on the field `node` names in the scope being painted, made from
/// `default` when it is new. `None` outside a scope, or past the field cap.
fn with_field<R>(node: &InputNode, f: impl FnOnce(&mut Field, &mut OwnerFields) -> R) -> Option<R> {
    let id = node.id.as_deref()?;
    SCOPE.with(|slot| {
        let slot = slot.borrow();
        let scope = slot.as_ref()?;
        let mut store = scope.store.lock().ok()?;
        let fields = store.owners.entry(scope.owner.clone()).or_default();
        if !fields.fields.contains_key(id) {
            if fields.fields.len() >= MAX_FIELDS {
                return None;
            }
            let value = node.default.clone().unwrap_or_default();
            fields.fields.insert(id.to_string(), Field::new(value));
        }
        let mut field = fields.fields.remove(id)?;
        field.declare(node);
        let out = f(&mut field, fields);
        fields.fields.insert(id.to_string(), field);
        Some(out)
    })
}

fn in_scope() -> bool {
    SCOPE.with(|slot| slot.borrow().is_some())
}

/// Cells of `s`.
fn cells(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// The text of a single line field from cell `skip`, at most `width` cells.
/// A wide grapheme the left edge cuts is replaced by the spaces of the cells
/// it still covers, so what follows keeps its column and the cursor's cell
/// stays `col - skip`. A grapheme the right edge cuts is dropped: nothing
/// follows it in the window, and only a grapheme at or after the cursor can
/// sit there.
fn slice_cells(text: &str, skip: usize, width: usize) -> String {
    let mut out = String::new();
    let mut col = 0;
    for g in text.graphemes(true) {
        let w = cells(g);
        if col >= skip + width {
            break;
        }
        if col < skip {
            if col + w > skip {
                out.push_str(&" ".repeat(col + w - skip));
            }
        } else if col + w <= skip + width {
            out.push_str(g);
        }
        col += w;
    }
    out
}

/// The rows a multiline input wants for `width` cells of its area.
pub(crate) fn preferred_height(node: &InputNode, width: u16) -> u16 {
    if !node.multiline {
        return 1;
    }
    let text_width = usize::from(width)
        .saturating_sub(node.prompt.as_deref().map_or(0, cells))
        .max(1);
    let rows = with_field(node, |field, _| {
        input_layout::wrap(&field.value, text_width).len()
    })
    .unwrap_or_else(|| input_layout::wrap(node.default.as_deref().unwrap_or(""), text_width).len());
    (rows as u16).clamp(node.min_height, node.max_height.max(node.min_height))
}

fn style(themes: &ThemeRegistry, name: Option<&str>, default: &str) -> ratatui::style::Style {
    themes.to_ratatui_style(name.unwrap_or(default))
}

/// Paint an `input` node into `area`.
pub(crate) fn paint(
    node: InputNode,
    frame: &mut ratatui::Frame,
    area: Rect,
    themes: &ThemeRegistry,
) {
    use ratatui::text::{Line, Span};
    use ratatui::widgets::Paragraph;

    let base = style(themes, node.style.as_deref(), "ui.input");
    let prompt_style = style(themes, node.prompt_style.as_deref(), "ui.input.prompt");
    let placeholder_style = style(
        themes,
        node.placeholder_style.as_deref(),
        "ui.input.placeholder",
    );
    let prompt = node.prompt.clone().unwrap_or_default();
    let prompt_w = cells(&prompt).min(usize::from(area.width).saturating_sub(1));
    let text_w = usize::from(area.width).saturating_sub(prompt_w).max(1);
    let height = usize::from(area.height);
    if in_scope() && with_field(&node, |_, _| ()).is_none() {
        let line = Line::from(Span::styled(
            format!("too many input fields (at most {MAX_FIELDS})"),
            themes.to_ratatui_style("status.error"),
        ));
        frame.render_widget(Paragraph::new(line), Rect { height: 1, ..area });
        return;
    }
    // What the field shows: rows of text and the cursor's (row, col).
    let drawn = with_field(&node, |field, owner| {
        field.width = text_w;
        let id = node.id.clone().unwrap_or_default();
        if owner.first_seen.is_none() {
            owner.first_seen = Some(id.clone());
        }
        if node.focus && owner.focus_seen.is_none() {
            owner.focus_seen = Some(id.clone());
        }
        let shown = if node.secret {
            field.value.graphemes(true).map(|_| '*').collect::<String>()
        } else {
            field.value.clone()
        };
        let cursor = if node.secret {
            field.value[..edit::clamp(&field.value, field.cursor)]
                .graphemes(true)
                .count()
        } else {
            edit::clamp(&field.value, field.cursor)
        };
        if field.multiline {
            let rows = field.wrap.rows(&shown, text_w).to_vec();
            let view = input_layout::view(&shown, &rows, cursor, height, None);
            let at = view.cursor_row - view.first;
            (view.rows, at, view.cursor_col, id, field.value.is_empty())
        } else {
            let line: String = shown
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            let col = cells(&line[..cursor.min(line.len())]);
            if col < field.scroll {
                field.scroll = col;
            } else if col >= field.scroll + text_w {
                field.scroll = col + 1 - text_w;
            }
            let shown = slice_cells(&line, field.scroll, text_w);
            (
                vec![shown],
                0,
                col - field.scroll,
                id,
                field.value.is_empty(),
            )
        }
    });
    let (rows, cursor_row, cursor_col, id, empty) = match drawn {
        Some((rows, row, col, id, empty)) => (rows, row, col, Some(id), empty),
        None => {
            let text = node.default.clone().unwrap_or_default();
            let empty = text.is_empty();
            let rows = if node.multiline {
                input_layout::wrap(&text, text_w)
                    .iter()
                    .take(height)
                    .map(|r| text[r.start..r.end].to_string())
                    .collect()
            } else {
                vec![slice_cells(&text, 0, text_w)]
            };
            (rows, 0, 0, None, empty)
        }
    };
    let lines: Vec<Line> = (0..height.min(rows.len().max(1)))
        .map(|i| {
            let lead = if i == 0 {
                Span::styled(prompt.clone(), prompt_style)
            } else {
                Span::raw(" ".repeat(prompt_w))
            };
            let body = if empty && i == 0 {
                let placeholder = node.placeholder.as_deref().unwrap_or("");
                Span::styled(slice_cells(placeholder, 0, text_w), placeholder_style)
            } else {
                Span::raw(rows.get(i).cloned().unwrap_or_default())
            };
            Line::from(vec![lead, body])
        })
        .collect();
    // The field's own style covers its area; the prompt and the placeholder
    // paint their runs of the first row.
    super::inspection::styled(node.style.as_deref().or(Some("ui.input")), area);
    if prompt_w > 0 {
        super::inspection::styled_span(
            node.prompt_style.as_deref().or(Some("ui.input.prompt")),
            area.y,
            area.x,
            prompt_w as u16,
        );
    }
    if empty && area.width > 0 {
        let shown = cells(node.placeholder.as_deref().unwrap_or("")).min(text_w);
        if shown > 0 {
            super::inspection::styled_span(
                node.placeholder_style
                    .as_deref()
                    .or(Some("ui.input.placeholder")),
                area.y,
                area.x + prompt_w as u16,
                shown as u16,
            );
        }
    }
    frame.render_widget(Paragraph::new(lines).style(base), area);
    if let Some(id) = id
        && cursor_row < height
    {
        let x = area.x + (prompt_w + cursor_col.min(text_w.saturating_sub(1))) as u16;
        let y = area.y + cursor_row as u16;
        // Inside a scroll region's scratch buffer this translates into the
        // region's cells on screen, and a cursor scrolled out of view is
        // none of this paint's.
        if let Some(pos) = super::scroll::shifted_cell(x, y) {
            SCOPE.with(|slot| {
                if let Some(scope) = slot.borrow().as_ref()
                    && let Ok(mut store) = scope.store.lock()
                    && let Some(fields) = store.owners.get_mut(&scope.owner)
                {
                    fields.cells.push((id, pos));
                }
            });
        }
    }
}

#[cfg(test)]
#[path = "win_input_tests.rs"]
mod tests;
