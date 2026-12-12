//! Backend-neutral render tree types.
//!
//! Lua renderers return a tree of `RenderNode` values. Rust validates,
//! sanitizes, and converts them into ratatui widgets.

use serde::{Deserialize, Serialize};
use std::fmt;

pub use crate::win_geometry::Padding;

// ---------------------------------------------------------------------------
// Node types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RenderNode {
    Text(TextNode),
    Line(LineNode),
    VStack(StackNode),
    HStack(StackNode),
    Card(CardNode),
    Table(TableNode),
    List(ListNode),
    Gauge(GaugeNode),
    Tree(TreeNode),
    Json(JsonNode),
    Spacer(SpacerNode),
    Float(FloatNode),
    Link(LinkNode),
    Input(InputNode),
    PickerQuery(PickerNode),
    PickerList(PickerNode),
    PickerPreview(PickerNode),
    Scroll(ScrollNode),
    /// A node the surface hook wrapper drew, carrying the `src` it tagged it
    /// with: the identity of the hook or replacement whose answer this is.
    /// Painting ignores the tag except while `/inspect` records the frame,
    /// when every cell the subtree paints is attributed to that src. It is
    /// not a node a renderer declares: the Lua conversion wraps one around
    /// a node whose table carries the tag.
    Tagged(TaggedNode),
}

/// The `src` tag of [`RenderNode::Tagged`]: `hook_identity` of the callable
/// that drew the child, as `/inspect` shows it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaggedNode {
    pub src: String,
    pub child: Box<RenderNode>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TextNode {
    /// Names the node for hit tests and host state. Painting ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
    /// A foreground color word (`#rrggbb`, a name, `ansi:N`) painted over
    /// the style. What the statusline's powerline separators carry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fg: Option<String>,
    /// A background color word painted over the style.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg: Option<String>,
    #[serde(default)]
    pub min_width: Option<u16>,
    /// The span is a text field's caret: the terminal cursor goes on its
    /// first cell while the card that draws it holds the keys.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub caret: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LineNode {
    /// Names the node for hit tests and host state. Painting ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub spans: Vec<TextNode>,
    /// Optional style applied to the entire line area (fills background).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
    /// Where the spans sit when they are narrower than the line's area.
    #[serde(default, skip_serializing_if = "LineAlign::is_left")]
    pub align: LineAlign,
    /// A one-cell glyph repeated over the cells the spans leave, in the
    /// line's style: `─` makes a rule with the spans as its label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineAlign {
    #[default]
    Left,
    Center,
    Right,
}

impl LineAlign {
    fn is_left(&self) -> bool {
        *self == Self::Left
    }
}

impl std::str::FromStr for LineAlign {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "left" => Ok(Self::Left),
            "center" => Ok(Self::Center),
            "right" => Ok(Self::Right),
            other => Err(format!(
                "unknown line align {other:?} (expected left, center or right)"
            )),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StackNode {
    /// Names the node for hit tests and host state. Painting ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default)]
    pub children: Vec<RenderNode>,
    #[serde(default)]
    pub gap: u16,
    /// Per-child sizing along the stack's main axis (HStack widths,
    /// VStack heights). Index `i` applies to child `i`. An empty vec keeps
    /// the legacy even split; if the vec is shorter than the child count,
    /// the unspecified trailing children default to `Grow(1)`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<StackConstraint>,
}

/// Per-child sizing constraint for a stack. Mirrors [`crate::layout::PanelConstraint`].
///
/// Serialized (and parsed from Lua) as a compact string: `"grow:N"`,
/// `"fixed:N"`, or `"percent:N"`. A bare `"grow"` means `Grow(1)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StackConstraint {
    /// Take a share of the leftover space, weighted by the given factor.
    Grow(u16),
    /// Take exactly this many cells along the main axis.
    Fixed(u16),
    /// Take this percentage of the stack's main-axis length.
    Percent(u16),
}

impl fmt::Display for StackConstraint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StackConstraint::Grow(w) => write!(f, "grow:{w}"),
            StackConstraint::Fixed(n) => write!(f, "fixed:{n}"),
            StackConstraint::Percent(p) => write!(f, "percent:{p}"),
        }
    }
}

impl std::str::FromStr for StackConstraint {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        let (kind, rest) = s.split_once(':').unwrap_or((s, ""));
        let kind = kind.trim();
        let rest = rest.trim();
        let parse_num = || -> Result<u16, String> {
            rest.parse::<u16>()
                .map_err(|_| format!("stack constraint \"{s}\" needs a numeric value"))
        };
        match kind {
            "grow" => Ok(StackConstraint::Grow(if rest.is_empty() {
                1
            } else {
                parse_num()?
            })),
            "fixed" => Ok(StackConstraint::Fixed(parse_num()?)),
            "percent" | "pct" => Ok(StackConstraint::Percent(parse_num()?)),
            _ => Err(format!(
                "unknown stack constraint \"{s}\" (expected grow:N, fixed:N, or percent:N)"
            )),
        }
    }
}

impl Serialize for StackConstraint {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for StackConstraint {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CardNode {
    /// Names the node for hit tests and host state. Painting ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub footer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub footer_style: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
    /// Border shape: plain (default), rounded, thick, double, or none.
    /// A borderless card renders its children over the full area; the
    /// title, when present, becomes the first content line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border: Option<CardBorder>,
    /// Style for the title text; falls back to the card style.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_style: Option<String>,
    /// Where the title sits in its row.
    #[serde(default, skip_serializing_if = "LineAlign::is_left")]
    pub title_pos: LineAlign,
    /// Where the footer sits in its row.
    #[serde(default, skip_serializing_if = "LineAlign::is_left")]
    pub footer_pos: LineAlign,
    /// Blank cells inside the border, per side.
    #[serde(default, skip_serializing_if = "Padding::is_zero")]
    pub padding: Padding,
    #[serde(default)]
    pub children: Vec<RenderNode>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CardBorder {
    #[default]
    Plain,
    Rounded,
    Thick,
    Double,
    Horizontal,
    None,
}

impl CardBorder {
    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            "rounded" => Self::Rounded,
            "thick" => Self::Thick,
            "double" => Self::Double,
            "none" => Self::None,
            "horizontal" => Self::Horizontal,
            _ => Self::Plain,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TableNode {
    /// Names the node for hit tests and host state. Painting ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default)]
    pub headers: Vec<TextNode>,
    #[serde(default)]
    pub rows: Vec<Vec<TextNode>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
    /// Column widths, one constraint per column, as for a stack's children.
    /// Empty keeps the plain ` | ` join of the cells. Columns past the list
    /// share what is left.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub widths: Vec<StackConstraint>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ListNode {
    /// Names the node for hit tests and host state. Painting ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default)]
    pub items: Vec<RenderNode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GaugeNode {
    /// Names the node for hit tests and host state. Painting ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub ratio: f32,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TreeNode {
    /// Names the node for hit tests and host state. Painting ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub label: TextNode,
    #[serde(default)]
    pub children: Vec<TreeNode>,
    #[serde(default = "default_true")]
    pub expanded: bool,
}

/// Text that leads somewhere. A terminal that takes OSC 8 makes it a link
/// to `url`. Any other shows the text alone.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LinkNode {
    /// Names the node for hit tests and host state. Painting ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub text: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
}

/// A text field whose value the host owns, keyed by the window or panel
/// that draws it and `id` (design 5.3.1). The node only declares the field:
/// `default` seeds it the first time the host sees the id.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InputNode {
    /// Required: names the field in its window or panel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default)]
    pub multiline: bool,
    #[serde(default = "default_input_min_height")]
    pub min_height: u16,
    #[serde(default = "default_input_max_height")]
    pub max_height: u16,
    /// Takes the keys when its window or panel has several fields.
    #[serde(default)]
    pub focus: bool,
    /// A host history ring by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<String>,
    /// Draw `*` per character.
    #[serde(default)]
    pub secret: bool,
    #[serde(default = "default_input_max_bytes")]
    pub max_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_style: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder_style: Option<String>,
}

/// One view of an open native picker (`rb.ui.picker.open` with
/// `render = "nodes"`): the query line, the visible slice of matched
/// entries, or the preview of the highlighted entry. The node names the
/// picker by the id `rb.ui.picker.open` returned; the picker owns the
/// matching, the query and the selection, and the node paints them each
/// frame, sized to the rect it lands in. A picker whose id is not open
/// paints nothing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PickerNode {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The id `rb.ui.picker.open` returned.
    pub picker: String,
}

pub fn default_input_min_height() -> u16 {
    1
}

pub fn default_input_max_height() -> u16 {
    8
}

pub fn default_input_max_bytes() -> usize {
    65536
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JsonNode {
    /// Names the node for hit tests and host state. Painting ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub value: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpacerNode {
    /// Names the node for hit tests and host state. Painting ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default = "default_spacer_height")]
    pub height: u16,
}

impl Default for SpacerNode {
    fn default() -> Self {
        Self {
            id: None,
            height: 1,
        }
    }
}

fn default_spacer_height() -> u16 {
    1
}

/// A floating overlay that renders outside normal stack flow. Floats are
/// collected during tree traversal and drawn after every panel, sorted by
/// `z` (higher `z` on top). A float positions its child relative to the
/// rect it was collected in — for a float returned as a panel's node, that
/// is the panel's rect; for the command palette (rendered against the full
/// frame) that is the whole screen.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FloatNode {
    /// Names the node for hit tests and host state. Painting ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default)]
    pub anchor: FloatAnchor,
    /// Horizontal offset from the anchored position. For `absolute` this is
    /// the offset from the context origin; for every other anchor it nudges
    /// the resolved position.
    #[serde(default)]
    pub x: i16,
    /// Vertical offset, mirroring `x`.
    #[serde(default)]
    pub y: i16,
    #[serde(default = "default_float_dim")]
    pub width: FloatDim,
    #[serde(default = "default_float_dim")]
    pub height: FloatDim,
    /// Draw order among floats. Higher values render last (on top).
    #[serde(default)]
    pub z: i16,
    /// Wipe the region behind the float before drawing the child.
    #[serde(default = "default_true")]
    pub clear: bool,
    pub child: Box<RenderNode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FloatAnchor {
    #[default]
    Center,
    Top,
    Bottom,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    /// Position the child at `(x, y)` relative to the context origin.
    Absolute,
}

impl FloatAnchor {
    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            "top" => Self::Top,
            "bottom" => Self::Bottom,
            "top_left" | "topleft" => Self::TopLeft,
            "top_right" | "topright" => Self::TopRight,
            "bottom_left" | "bottomleft" => Self::BottomLeft,
            "bottom_right" | "bottomright" => Self::BottomRight,
            "absolute" => Self::Absolute,
            _ => Self::Center,
        }
    }
}

/// A float dimension: either a fixed number of cells or a percentage of the
/// context rect's corresponding axis. Serialized externally-tagged
/// (`{"cells": 40}` / `{"percent": 50}`) so it round-trips through JSON.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FloatDim {
    Cells(u16),
    Percent(u16),
}

impl Default for FloatDim {
    fn default() -> Self {
        Self::Percent(50)
    }
}

fn default_float_dim() -> FloatDim {
    FloatDim::default()
}

/// A scroll region: content taller than its rect, clipped to it, showing
/// the content rows from `offset` down. The offset the wheel moves lives
/// in the host, keyed by the window or panel that draws this node and its
/// `id`; the node's `offset` seeds it the first time the host sees the id,
/// as an `input` node's `default` seeds its field. A node with no `id`
/// clips at the node's own `offset` and takes no wheel.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScrollNode {
    /// Names the region for hit tests and host offset state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The content row at the top of the viewport when the host first sees
    /// the node. Later renders do not move what the wheel moved.
    #[serde(default)]
    pub offset: u16,
    pub child: Box<RenderNode>,
}

impl RenderNode {
    /// The node's `id` slot.
    pub fn id_mut(&mut self) -> &mut Option<String> {
        match self {
            Self::Text(n) => &mut n.id,
            Self::Line(n) => &mut n.id,
            Self::VStack(n) | Self::HStack(n) => &mut n.id,
            Self::Card(n) => &mut n.id,
            Self::Table(n) => &mut n.id,
            Self::List(n) => &mut n.id,
            Self::Gauge(n) => &mut n.id,
            Self::Tree(n) => &mut n.id,
            Self::Json(n) => &mut n.id,
            Self::Spacer(n) => &mut n.id,
            Self::Float(n) => &mut n.id,
            Self::Link(n) => &mut n.id,
            Self::Input(n) => &mut n.id,
            Self::PickerQuery(n) | Self::PickerList(n) | Self::PickerPreview(n) => &mut n.id,
            Self::Scroll(n) => &mut n.id,
            Self::Tagged(n) => n.child.id_mut(),
        }
    }

    /// The node's `id`, when it has one.
    pub fn id(&self) -> Option<&str> {
        match self {
            Self::Text(n) => n.id.as_deref(),
            Self::Line(n) => n.id.as_deref(),
            Self::VStack(n) | Self::HStack(n) => n.id.as_deref(),
            Self::Card(n) => n.id.as_deref(),
            Self::Table(n) => n.id.as_deref(),
            Self::List(n) => n.id.as_deref(),
            Self::Gauge(n) => n.id.as_deref(),
            Self::Tree(n) => n.id.as_deref(),
            Self::Json(n) => n.id.as_deref(),
            Self::Spacer(n) => n.id.as_deref(),
            Self::Float(n) => n.id.as_deref(),
            Self::Link(n) => n.id.as_deref(),
            Self::Input(n) => n.id.as_deref(),
            Self::PickerQuery(n) | Self::PickerList(n) | Self::PickerPreview(n) => n.id.as_deref(),
            Self::Scroll(n) => n.id.as_deref(),
            Self::Tagged(n) => n.child.id(),
        }
    }

    /// The `src` tag of a [`Self::Tagged`] wrapper: the identity of the
    /// hook or replacement that drew this subtree, when it has one.
    pub fn src(&self) -> Option<&str> {
        match self {
            Self::Tagged(n) => Some(n.src.as_str()),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Budget and validation
// ---------------------------------------------------------------------------

/// Budget for render tree validation.
#[derive(Clone, Debug)]
pub struct RenderBudget {
    pub max_nodes: usize,
    pub max_text_bytes: usize,
    pub max_depth: usize,
}

impl Default for RenderBudget {
    fn default() -> Self {
        Self {
            max_nodes: 10_000,
            max_text_bytes: 64 * 1024,
            max_depth: 32,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RenderTreeError {
    TooManyNodes { count: usize, limit: usize },
    TooMuchText { bytes: usize, limit: usize },
    TooDeep { depth: usize, limit: usize },
    InvalidText { reason: String },
}

impl fmt::Display for RenderTreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyNodes { count, limit } => {
                write!(f, "render tree has {count} nodes (limit {limit})")
            }
            Self::TooMuchText { bytes, limit } => {
                write!(f, "render tree has {bytes} bytes of text (limit {limit})")
            }
            Self::TooDeep { depth, limit } => {
                write!(f, "render tree depth {depth} exceeds limit {limit}")
            }
            Self::InvalidText { reason } => write!(f, "invalid text: {reason}"),
        }
    }
}
impl std::error::Error for RenderTreeError {}

/// Validate a render tree against a budget.
pub fn validate_render_tree(
    node: &RenderNode,
    budget: &RenderBudget,
) -> Result<(), RenderTreeError> {
    let mut node_count = 0usize;
    let mut text_bytes = 0usize;
    validate_node(node, budget, 0, &mut node_count, &mut text_bytes)
}

fn validate_node(
    node: &RenderNode,
    budget: &RenderBudget,
    depth: usize,
    node_count: &mut usize,
    text_bytes: &mut usize,
) -> Result<(), RenderTreeError> {
    *node_count += 1;
    if *node_count > budget.max_nodes {
        return Err(RenderTreeError::TooManyNodes {
            count: *node_count,
            limit: budget.max_nodes,
        });
    }
    if depth > budget.max_depth {
        return Err(RenderTreeError::TooDeep {
            depth,
            limit: budget.max_depth,
        });
    }

    *text_bytes += node.id().map_or(0, str::len);
    match node {
        RenderNode::Text(t) => {
            *text_bytes += t.text.len();
        }
        RenderNode::Line(l) => {
            for span in &l.spans {
                *text_bytes += span.text.len();
            }
            *text_bytes += l.fill.as_ref().map_or(0, String::len);
        }
        RenderNode::VStack(s) | RenderNode::HStack(s) => {
            for child in &s.children {
                validate_node(child, budget, depth + 1, node_count, text_bytes)?;
            }
        }
        RenderNode::Card(c) => {
            if let Some(title) = &c.title {
                *text_bytes += title.len();
            }
            if let Some(footer) = &c.footer {
                *text_bytes += footer.len();
            }
            for child in &c.children {
                validate_node(child, budget, depth + 1, node_count, text_bytes)?;
            }
        }
        RenderNode::Table(t) => {
            for h in &t.headers {
                *text_bytes += h.text.len();
            }
            for row in &t.rows {
                for cell in row {
                    *text_bytes += cell.text.len();
                }
            }
        }
        RenderNode::List(l) => {
            for item in &l.items {
                validate_node(item, budget, depth + 1, node_count, text_bytes)?;
            }
        }
        RenderNode::Gauge(g) => {
            *text_bytes += g.label.len();
        }
        RenderNode::Tree(t) => {
            *text_bytes += t.label.text.len();
            for child in &t.children {
                validate_tree_node(child, budget, depth + 1, node_count, text_bytes)?;
            }
        }
        RenderNode::Json(j) => {
            *text_bytes += j.value.to_string().len();
        }
        RenderNode::Spacer(_) => {}
        RenderNode::Link(l) => {
            *text_bytes += l.text.len() + l.url.len();
        }
        RenderNode::Input(i) => {
            *text_bytes += [&i.default, &i.prompt, &i.placeholder]
                .into_iter()
                .flatten()
                .map(String::len)
                .sum::<usize>();
        }
        RenderNode::PickerQuery(p) | RenderNode::PickerList(p) | RenderNode::PickerPreview(p) => {
            *text_bytes += p.picker.len();
        }
        RenderNode::Float(f) => {
            // A float counts as one node (already tallied above); its child
            // is a nested subtree bounded by the same depth limit, so a
            // float-inside-a-float is allowed but capped by `max_depth`.
            validate_node(&f.child, budget, depth + 1, node_count, text_bytes)?;
        }
        RenderNode::Scroll(s) => {
            validate_node(&s.child, budget, depth + 1, node_count, text_bytes)?;
        }
        RenderNode::Tagged(t) => {
            *text_bytes += t.src.len();
            validate_node(&t.child, budget, depth + 1, node_count, text_bytes)?;
        }
    }

    if *text_bytes > budget.max_text_bytes {
        return Err(RenderTreeError::TooMuchText {
            bytes: *text_bytes,
            limit: budget.max_text_bytes,
        });
    }

    Ok(())
}

fn validate_tree_node(
    node: &TreeNode,
    budget: &RenderBudget,
    depth: usize,
    node_count: &mut usize,
    text_bytes: &mut usize,
) -> Result<(), RenderTreeError> {
    *node_count += 1;
    *text_bytes += node.label.text.len();
    if *node_count > budget.max_nodes {
        return Err(RenderTreeError::TooManyNodes {
            count: *node_count,
            limit: budget.max_nodes,
        });
    }
    if depth > budget.max_depth {
        return Err(RenderTreeError::TooDeep {
            depth,
            limit: budget.max_depth,
        });
    }
    for child in &node.children {
        validate_tree_node(child, budget, depth + 1, node_count, text_bytes)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Text utilities
// ---------------------------------------------------------------------------

/// Sanitize text: remove ANSI escape sequences, replace tabs.
pub fn sanitize_text(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\t' => result.push_str("    "),
            '\x1b' => {
                // Skip ANSI escape sequences.
                let next = chars.peek().copied();
                match next {
                    Some('[') => {
                        chars.next();
                        // A CSI sequence ends at its final byte, from `@` to `~`.
                        for c in chars.by_ref() {
                            if ('\u{40}'..='\u{7e}').contains(&c) {
                                break;
                            }
                        }
                    }
                    // A string sequence (OSC, DCS, PM, APC) runs to BEL or to
                    // `ESC \`. Its text is not for the screen.
                    Some(']' | 'P' | '^' | '_') => {
                        chars.next();
                        while let Some(c) = chars.next() {
                            if c == '\x07' {
                                break;
                            }
                            if c == '\x1b' && chars.peek() == Some(&'\\') {
                                chars.next();
                                break;
                            }
                        }
                    }
                    Some(_) => {
                        chars.next();
                    }
                    None => {}
                }
            }
            '\x00'..='\x08' | '\x0b' | '\x0c' | '\x0e'..='\x1a' | '\x1c'..='\x1f' => {
                // Skip control characters except \n and \r.
            }
            _ => result.push(ch),
        }
    }

    result
}

/// Calculate visual display width of a string, accounting for CJK wide chars.
pub fn visual_width(input: &str) -> usize {
    let sanitized = sanitize_text(input);
    let mut width = 0usize;
    for ch in sanitized.chars() {
        if ch == '\n' {
            // Newlines don't contribute to width.
            continue;
        }
        width += char_width(ch);
    }
    width
}

/// Width of a single character for display purposes.
pub fn char_width(ch: char) -> usize {
    // CJK Unified Ideographs and related ranges are double-width.
    if ch == '\t' {
        return 4;
    }
    if ch.is_control() {
        return 0;
    }
    // East Asian Width property plus common emoji/symbol ranges.
    match ch {
        '\u{2600}'..='\u{27BF}'   // Misc symbols / dingbats
        | '\u{3000}'..='\u{303F}' // CJK symbols and punctuation
        | '\u{3040}'..='\u{309F}' // Hiragana
        | '\u{30A0}'..='\u{30FF}' // Katakana
        | '\u{3100}'..='\u{312F}' // Bopomofo
        | '\u{3130}'..='\u{318F}' // Hangul Compatibility Jamo
        | '\u{4E00}'..='\u{9FFF}' // CJK Unified Ideographs
        | '\u{AC00}'..='\u{D7AF}' // Hangul Syllables
        | '\u{F900}'..='\u{FAFF}' // CJK Compatibility Ideographs
        | '\u{FF01}'..='\u{FF60}' // Fullwidth punctuation/latin
        | '\u{FFE0}'..='\u{FFE6}' // Fullwidth signs
        | '\u{1F300}'..='\u{1FAFF}' // Emoji and pictographs
        => 2,
        _ => 1,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_constraint_parses_and_displays_roundtrip() {
        for (s, want) in [
            ("grow:2", StackConstraint::Grow(2)),
            ("grow", StackConstraint::Grow(1)),
            ("fixed:12", StackConstraint::Fixed(12)),
            ("percent:30", StackConstraint::Percent(30)),
            ("  pct:5 ", StackConstraint::Percent(5)),
        ] {
            let parsed: StackConstraint = s.parse().unwrap();
            assert_eq!(parsed, want, "parsing {s:?}");
        }
        // Display round-trips through the canonical string form.
        for c in [
            StackConstraint::Grow(3),
            StackConstraint::Fixed(8),
            StackConstraint::Percent(50),
        ] {
            let back: StackConstraint = c.to_string().parse().unwrap();
            assert_eq!(back, c);
        }
        assert!("bogus:1".parse::<StackConstraint>().is_err());
        assert!("fixed".parse::<StackConstraint>().is_err());
    }

    #[test]
    fn stack_node_json_roundtrip_with_constraints() {
        let node = RenderNode::HStack(StackNode {
            id: None,
            children: vec![
                RenderNode::Text(TextNode {
                    fg: None,
                    bg: None,
                    id: None,
                    text: "a".into(),
                    style: None,
                    min_width: None,
                    caret: false,
                }),
                RenderNode::Text(TextNode {
                    fg: None,
                    bg: None,
                    id: None,
                    text: "b".into(),
                    style: None,
                    min_width: None,
                    caret: false,
                }),
            ],
            gap: 1,
            constraints: vec![StackConstraint::Fixed(12), StackConstraint::Grow(1)],
        });
        let json = serde_json::to_string(&node).unwrap();
        assert!(
            json.contains("\"fixed:12\"") && json.contains("\"grow:1\""),
            "constraints should serialize as compact strings: {json}"
        );
        let back: RenderNode = serde_json::from_str(&json).unwrap();
        assert_eq!(back, node);
    }

    #[test]
    fn stack_node_json_omits_empty_constraints() {
        let node = RenderNode::HStack(StackNode {
            id: None,
            children: vec![],
            gap: 0,
            constraints: Vec::new(),
        });
        let json = serde_json::to_string(&node).unwrap();
        assert!(
            !json.contains("constraints"),
            "empty constraints must not appear in JSON (backward compat): {json}"
        );
        // And a legacy payload without the field still deserializes.
        let legacy = r#"{"kind":"h_stack","children":[],"gap":0}"#;
        let back: RenderNode = serde_json::from_str(legacy).unwrap();
        assert_eq!(back, node);
    }

    #[test]
    fn render_tree_budget_rejects_too_many_nodes() {
        let mut children = Vec::new();
        for i in 0..100 {
            children.push(RenderNode::Text(TextNode {
                fg: None,
                bg: None,
                id: None,
                text: format!("node {i}"),
                style: None,
                min_width: None,
                caret: false,
            }));
        }
        let root = RenderNode::VStack(StackNode {
            id: None,
            children,
            gap: 0,
            constraints: Vec::new(),
        });
        let budget = RenderBudget {
            max_nodes: 50,
            max_text_bytes: 64 * 1024,
            max_depth: 32,
        };
        let err = validate_render_tree(&root, &budget).unwrap_err();
        assert!(matches!(err, RenderTreeError::TooManyNodes { .. }));
    }

    #[test]
    fn render_tree_budget_rejects_too_much_text() {
        let root = RenderNode::Text(TextNode {
            fg: None,
            bg: None,
            id: None,
            text: "x".repeat(1000),
            style: None,
            min_width: None,
            caret: false,
        });
        let budget = RenderBudget {
            max_nodes: 10_000,
            max_text_bytes: 100,
            max_depth: 32,
        };
        let err = validate_render_tree(&root, &budget).unwrap_err();
        assert!(matches!(err, RenderTreeError::TooMuchText { .. }));
    }

    #[test]
    fn render_tree_budget_rejects_too_deep() {
        let mut node = RenderNode::Text(TextNode {
            fg: None,
            bg: None,
            id: None,
            text: "leaf".into(),
            style: None,
            min_width: None,
            caret: false,
        });
        for _ in 0..40 {
            node = RenderNode::VStack(StackNode {
                id: None,
                children: vec![node],
                gap: 0,
                constraints: Vec::new(),
            });
        }
        let budget = RenderBudget {
            max_nodes: 10_000,
            max_text_bytes: 64 * 1024,
            max_depth: 16,
        };
        let err = validate_render_tree(&node, &budget).unwrap_err();
        assert!(matches!(err, RenderTreeError::TooDeep { .. }));
    }

    #[test]
    fn sanitize_text_drops_escapes_and_control_characters_and_expands_tabs() {
        assert_eq!(sanitize_text("\x1b[31mhello\x1b[0m world"), "hello world");
        assert_eq!(sanitize_text("hello\tworld"), "hello    world");
        assert_eq!(sanitize_text("hello\x07world"), "helloworld");
    }

    #[test]
    fn string_sequences_are_removed_with_their_text() {
        assert_eq!(sanitize_text("a\x1b]0;window title\x07b"), "ab");
        assert_eq!(
            sanitize_text("a\x1b]8;;https://x.test\x1b\\link\x1b]8;;\x1b\\b"),
            "alinkb"
        );
        assert_eq!(sanitize_text("a\x1bPq data\x1b\\b"), "ab");
        // An unterminated one takes the rest of the text.
        assert_eq!(sanitize_text("a\x1b]0;never ends"), "a");
    }

    #[test]
    fn csi_sequences_end_at_their_final_byte() {
        assert_eq!(sanitize_text("a\x1b[3~b"), "ab");
        assert_eq!(sanitize_text("a\x1b[1;31;4mb"), "ab");
        assert_eq!(sanitize_text("a\x1b[?25lb"), "ab");
    }

    #[test]
    fn visual_width_counts_terminal_cells() {
        assert_eq!(visual_width("hello"), 5);
        assert_eq!(visual_width("你好"), 4);
        assert_eq!(visual_width("👋"), 2);
    }

    #[test]
    fn picker_nodes_round_trip_json_with_their_tags() {
        let mk = |kind: &str| {
            serde_json::from_str::<RenderNode>(&format!(
                r#"{{"kind":"{kind}","picker":"picker-3"}}"#
            ))
            .unwrap()
        };
        for (node, kind) in [
            (mk("picker_query"), "picker_query"),
            (mk("picker_list"), "picker_list"),
            (mk("picker_preview"), "picker_preview"),
        ] {
            let json = serde_json::to_string(&node).unwrap();
            assert!(json.contains(&format!("\"kind\":\"{kind}\"")), "{json}");
            let back: RenderNode = serde_json::from_str(&json).unwrap();
            assert_eq!(back, node, "{kind}");
            assert_eq!(node.id(), None);
            // The tag alone fails: a picker node needs its picker id.
            assert!(
                serde_json::from_str::<RenderNode>(&format!(r#"{{"kind":"{kind}"}}"#)).is_err()
            );
        }
    }

    #[test]
    fn float_validates_within_budget() {
        let node = RenderNode::Float(FloatNode {
            id: None,
            anchor: FloatAnchor::Center,
            x: 0,
            y: 0,
            width: FloatDim::Percent(50),
            height: FloatDim::Percent(50),
            z: 0,
            clear: true,
            child: Box::new(RenderNode::Text(TextNode {
                fg: None,
                bg: None,
                id: None,
                text: "content".into(),
                style: None,
                min_width: None,
                caret: false,
            })),
            style: None,
        });
        assert!(validate_render_tree(&node, &RenderBudget::default()).is_ok());
    }

    #[test]
    fn nested_floats_respect_depth_limit() {
        // A float whose child is another float exceeds a depth-2 budget.
        let inner = RenderNode::Float(FloatNode {
            id: None,
            anchor: FloatAnchor::Center,
            x: 0,
            y: 0,
            width: FloatDim::default(),
            height: FloatDim::default(),
            z: 0,
            clear: true,
            child: Box::new(RenderNode::Text(TextNode {
                fg: None,
                bg: None,
                id: None,
                text: "leaf".into(),
                style: None,
                min_width: None,
                caret: false,
            })),
            style: None,
        });
        let outer = RenderNode::Float(FloatNode {
            id: None,
            anchor: FloatAnchor::Center,
            x: 0,
            y: 0,
            width: FloatDim::default(),
            height: FloatDim::default(),
            z: 0,
            clear: true,
            child: Box::new(inner),
            style: None,
        });
        let budget = RenderBudget {
            max_nodes: 10_000,
            max_text_bytes: 64 * 1024,
            max_depth: 1,
        };
        let err = validate_render_tree(&outer, &budget).unwrap_err();
        assert!(matches!(err, RenderTreeError::TooDeep { .. }));
    }

    #[test]
    fn float_dim_defaults_to_half() {
        assert_eq!(FloatDim::default(), FloatDim::Percent(50));
    }

    #[test]
    fn scroll_node_round_trips_json() {
        let node = RenderNode::Scroll(ScrollNode {
            id: Some("rows".into()),
            offset: 12,
            child: Box::new(RenderNode::VStack(StackNode {
                id: None,
                children: vec![RenderNode::Text(TextNode {
                    fg: None,
                    bg: None,
                    id: None,
                    text: "content".into(),
                    style: None,
                    min_width: None,
                    caret: false,
                })],
                gap: 0,
                constraints: Vec::new(),
            })),
        });
        let json = serde_json::to_string(&node).unwrap();
        assert!(json.contains("\"scroll\""), "tagged as scroll: {json}");
        let back: RenderNode = serde_json::from_str(&json).unwrap();
        assert_eq!(back, node);
        // A legacy payload without `offset` starts at the top.
        let no_offset = r#"{"kind":"scroll","id":"rows","child":{"kind":"text","text":"x"}}"#;
        let back: RenderNode = serde_json::from_str(no_offset).unwrap();
        let RenderNode::Scroll(s) = back else {
            panic!("not a scroll");
        };
        assert_eq!(s.offset, 0);
    }

    #[test]
    fn spacer_default_height_is_one() {
        let node = RenderNode::Spacer(SpacerNode::default());
        if let RenderNode::Spacer(s) = node {
            assert_eq!(s.height, 1);
        }
    }
}
