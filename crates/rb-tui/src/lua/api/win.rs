//! `rb.ui.win`: retained, z-ordered windows (design 5.2.1), the frame
//! mirrors `rb.ui.screen`, `rb.ui.cursor_pos` and `rb.ui.panel.rect`, and
//! `rb.ui.focus.get`.
//!
//! A call validates its table strictly and queues an effect. The spec as Lua
//! last set it lives in the [`WinTable`] mirror, so `update` merges against
//! it and `info`/`list` see an `open` at once. The runtime keeps the frame
//! state (cached node, rects, focus) and writes the last frame back.

use super::super::*;
use super::effects::UiEffect;
use super::spec;
use super::statusline::ui_doc;
use crate::keymap::KeySequence;
use crate::render_tree::{LineAlign, LineNode, TextNode};
use crate::runtime::win_input::FieldOwner;
use crate::win_geometry::{
    Anchor, Dock, Padding, Relative, WinBorder, WinGeometry, WinId, WinLimit, WinRects, WinSize,
};
use ratatui::layout::{Position, Rect};
use rb_lua::doc::bind;
use std::collections::HashMap;

/// The most windows open at once.
pub const MAX_WINDOWS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RedrawMode {
    Frame,
    State,
    Manual,
}

/// What a key of a window does.
#[derive(Clone, Debug)]
pub enum WinKeyAction {
    /// A function of the window, by callback id.
    Call(String),
    Close,
    /// A UI action by name, as a keymap binds it.
    Action(UiAction),
    /// `false`: bound to nothing. An unbound Esc no longer closes.
    Unbound,
}

#[derive(Clone, Debug)]
pub struct WinKey {
    pub sequence: KeySequence,
    /// The key as the plugin wrote it, for the footer.
    pub label: String,
    pub action: WinKeyAction,
    pub desc: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum WinFooter {
    Line(LineNode),
    /// Built from the keys that have a `desc`.
    Keys,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WinBackdrop {
    None,
    Dim(u8),
    Style(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WinStyleNames {
    pub normal: String,
    pub border: String,
    pub title: String,
    pub footer: String,
    pub backdrop: String,
}

impl Default for WinStyleNames {
    fn default() -> Self {
        Self {
            normal: "ui.normal".into(),
            border: "ui.border".into(),
            title: "ui.title".into(),
            footer: "ui.footer".into(),
            backdrop: "ui.backdrop".into(),
        }
    }
}

/// The callback ids of a window's functions.
#[derive(Clone, Debug, Default)]
pub struct WinCallbacks {
    pub render: String,
    pub on_close: Option<String>,
    pub on_resize: Option<String>,
    pub on_focus: Option<String>,
    pub on_blur: Option<String>,
    pub on_key: Option<String>,
    /// `on_input(ctx, ev)`: events of the window's `input` nodes.
    pub on_input: Option<String>,
    /// `on_scroll(ctx, ev)`: the wheel over the window when no `scroll`
    /// node of its own is under the pointer.
    pub on_scroll: Option<String>,
    /// `on_click(ctx, ev)`: a plain left click in the window.
    pub on_click: Option<String>,
}

#[derive(Clone, Debug)]
pub struct WinSpec {
    pub id: WinId,
    /// The plugin, user or project that opened it, as `Owner::key` says.
    pub owner: String,
    pub name: Option<String>,
    pub geometry: WinGeometry,
    pub title: Option<LineNode>,
    pub title_pos: LineAlign,
    pub footer: Option<WinFooter>,
    pub footer_pos: LineAlign,
    pub backdrop: WinBackdrop,
    /// Percent the window's cells blend toward what is under them, 0 to 100.
    pub blend: u8,
    pub zindex: u16,
    pub focusable: bool,
    enter: Option<bool>,
    modal: Option<bool>,
    /// `at` was given: it no longer follows `anchor`.
    at_set: bool,
    pub hidden: bool,
    /// The window answers an approval card (`rb.ui.approval`): it takes no
    /// key while the approval quiet gap runs, like the native card.
    pub card: bool,
    pub keys: Vec<WinKey>,
    pub redraw: RedrawMode,
    pub refresh_ms: Option<u64>,
    pub styles: WinStyleNames,
    pub callbacks: WinCallbacks,
}

impl WinSpec {
    /// Takes focus on open and on show.
    pub fn enter(&self) -> bool {
        self.focusable && self.enter.unwrap_or(self.focusable)
    }

    /// Swallows the keys nothing binds while it has focus.
    pub fn modal(&self) -> bool {
        self.modal.unwrap_or_else(|| self.enter())
    }

    /// The keymap context of its bindings and of `keys.pending`.
    pub fn context(&self) -> String {
        match &self.name {
            Some(name) => format!("win:{name}"),
            None => format!("win:{}", self.id),
        }
    }

    /// Every callback id the spec holds.
    pub fn callback_ids(&self) -> Vec<String> {
        let c = &self.callbacks;
        let mut ids = vec![c.render.clone()];
        ids.extend(
            [
                &c.on_close,
                &c.on_resize,
                &c.on_focus,
                &c.on_blur,
                &c.on_key,
                &c.on_input,
                &c.on_scroll,
                &c.on_click,
            ]
            .into_iter()
            .flatten()
            .cloned(),
        );
        ids.extend(self.keys.iter().filter_map(|k| match &k.action {
            WinKeyAction::Call(id) => Some(id.clone()),
            _ => None,
        }));
        ids
    }

    /// Whether Esc is in `keys`, bound or explicitly unbound.
    pub fn binds_esc(&self) -> bool {
        self.keys.iter().any(|k| {
            matches!(k.sequence.0.as_slice(), [c] if c.key == "esc" && !c.ctrl && !c.alt && !c.shift)
        })
    }
}

/// What the last frame showed of a window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WinFrame {
    pub rects: Option<WinRects>,
    pub visible: bool,
    pub focused: bool,
}

/// The top of the focus stack, as `rb.ui.focus.get` reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum FocusTop {
    #[default]
    Input,
    Panel(String),
    Win(WinId),
}

/// The windows as Lua last set them, and what the last frame showed.
#[derive(Default)]
pub struct WinTable {
    pub specs: BTreeMap<WinId, WinSpec>,
    pub frames: BTreeMap<WinId, WinFrame>,
    pub screen: (u16, u16),
    pub cursor: Option<Position>,
    pub panels: HashMap<String, Rect>,
    pub focus: FocusTop,
}

const WIN_KEYS: &[&str] = &[
    "render",
    "name",
    "relative",
    "anchor",
    "at",
    "row",
    "col",
    "dock",
    "width",
    "height",
    "min_width",
    "max_width",
    "min_height",
    "max_height",
    "border",
    "title",
    "title_pos",
    "footer",
    "footer_pos",
    "padding",
    "backdrop",
    "blend",
    "zindex",
    "focusable",
    "enter",
    "modal",
    "hidden",
    "card",
    "keys",
    "redraw",
    "refresh_ms",
    "styles",
    "on_close",
    "on_resize",
    "on_focus",
    "on_blur",
    "on_key",
    "on_input",
    "on_scroll",
    "on_click",
];

/// The fields `false` resets to their default in an `update` patch.
const RESETTABLE: &[&str] = &[
    "title",
    "footer",
    "min_width",
    "max_width",
    "min_height",
    "max_height",
    "refresh_ms",
    "blend",
    "name",
    "keys",
    "styles",
    "on_close",
    "on_resize",
    "on_focus",
    "on_blur",
    "on_key",
    "on_input",
    "on_scroll",
    "on_click",
];

fn default_geometry() -> WinGeometry {
    WinGeometry {
        relative: Relative::Editor,
        anchor: Anchor::C,
        at: Anchor::C,
        row: 0,
        col: 0,
        width: WinSize::Percent(60),
        height: WinSize::Fit,
        min_width: None,
        max_width: None,
        min_height: None,
        max_height: None,
        border: WinBorder::Rounded,
        padding: Padding::default(),
        dock: None,
        title: false,
        footer: false,
    }
}

fn new_spec(id: WinId, owner: String) -> WinSpec {
    WinSpec {
        id,
        owner,
        name: None,
        geometry: default_geometry(),
        title: None,
        title_pos: LineAlign::Left,
        footer: None,
        footer_pos: LineAlign::Left,
        backdrop: WinBackdrop::None,
        blend: 0,
        zindex: 50,
        focusable: true,
        enter: None,
        modal: None,
        at_set: false,
        hidden: false,
        card: false,
        keys: Vec::new(),
        redraw: RedrawMode::State,
        refresh_ms: None,
        styles: WinStyleNames::default(),
        callbacks: WinCallbacks::default(),
    }
}

fn anchor(value: &str, who: &str, key: &str) -> mlua::Result<Anchor> {
    Ok(match value {
        "NW" => Anchor::NW,
        "N" => Anchor::N,
        "NE" => Anchor::NE,
        "W" => Anchor::W,
        "C" => Anchor::C,
        "E" => Anchor::E,
        "SW" => Anchor::SW,
        "S" => Anchor::S,
        "SE" => Anchor::SE,
        other => {
            return Err(spec::error(
                who,
                format!("field '{key}' is {other:?}, expected NW, N, NE, W, C, E, SW, S or SE"),
            ));
        }
    })
}

fn pos(value: &str, who: &str, key: &str) -> mlua::Result<LineAlign> {
    value.parse().map_err(|_| {
        spec::error(
            who,
            format!("field '{key}' is {value:?}, expected left, center or right"),
        )
    })
}

/// `"N%"` with N in 1..=100.
fn percent_of(text: &str) -> Option<u16> {
    text.trim()
        .strip_suffix('%')
        .and_then(|n| n.trim().parse::<u16>().ok())
        .filter(|n| (1..=100).contains(n))
}

fn size(value: Value, who: &str, key: &str) -> mlua::Result<WinSize> {
    match value {
        Value::Integer(n) if (1..=512).contains(&n) => Ok(WinSize::Cells(n as u16)),
        Value::String(text) => {
            let text = text.to_str()?;
            if &*text == "fit" {
                return Ok(WinSize::Fit);
            }
            percent_of(&text).map(WinSize::Percent).ok_or_else(|| {
                spec::error(
                    who,
                    format!(
                        "field '{key}' is {:?}, expected cells 1..512, \"N%\" or \"fit\"",
                        &*text
                    ),
                )
            })
        }
        other => Err(spec::error(
            who,
            format!(
                "field '{key}' must be cells 1..512, \"N%\" or \"fit\", got {}",
                spec::describe(&other)
            ),
        )),
    }
}

fn limit(value: Value, who: &str, key: &str) -> mlua::Result<WinLimit> {
    match value {
        Value::Integer(n) if (1..=512).contains(&n) => Ok(WinLimit::Cells(n as u16)),
        Value::String(text) => {
            let text = text.to_str()?;
            percent_of(&text).map(WinLimit::Percent).ok_or_else(|| {
                spec::error(
                    who,
                    format!(
                        "field '{key}' is {:?}, expected cells 1..512 or \"N%\"",
                        &*text
                    ),
                )
            })
        }
        other => Err(spec::error(
            who,
            format!(
                "field '{key}' must be cells 1..512 or \"N%\", got {}",
                spec::describe(&other)
            ),
        )),
    }
}

fn cells(value: Value, who: &str, key: &str) -> mlua::Result<u16> {
    match value {
        Value::Integer(n) if (1..=512).contains(&n) => Ok(n as u16),
        other => Err(spec::error(
            who,
            format!("field '{key}' must be cells 1..512, got {other:?}"),
        )),
    }
}

fn offset(value: Value, who: &str, key: &str) -> mlua::Result<i16> {
    match value {
        Value::Integer(n) if (-512..=512).contains(&n) => Ok(n as i16),
        other => Err(spec::error(
            who,
            format!("field '{key}' must be an integer -512..512, got {other:?}"),
        )),
    }
}

fn relative(value: Value, who: &str) -> mlua::Result<Relative> {
    match value {
        Value::String(s) => match &*s.to_str()? {
            "editor" => Ok(Relative::Editor),
            "cursor" => Ok(Relative::Cursor),
            other => Err(spec::error(
                who,
                format!(
                    "field 'relative' is {other:?}, expected editor, cursor, {{ panel = id }} or {{ win = id }}"
                ),
            )),
        },
        Value::Table(t) => {
            spec::only_keys(&t, who, &["panel", "win"])?;
            match (
                spec::string(&t, who, "panel")?,
                spec::integer(&t, who, "win")?,
            ) {
                (Some(panel), None) => Ok(Relative::Panel(panel)),
                (None, Some(win)) if win > 0 => Ok(Relative::Win(win as WinId)),
                _ => Err(spec::error(
                    who,
                    "field 'relative' takes one of { panel = id } or { win = id }",
                )),
            }
        }
        other => Err(spec::error(
            who,
            format!(
                "field 'relative' must be a string or a table, got {}",
                spec::describe(&other)
            ),
        )),
    }
}

fn border(value: Value, who: &str) -> mlua::Result<WinBorder> {
    match value {
        Value::String(s) => Ok(match &*s.to_str()? {
            "none" => WinBorder::None,
            "plain" => WinBorder::Plain,
            "rounded" => WinBorder::Rounded,
            "double" => WinBorder::Double,
            "thick" => WinBorder::Thick,
            "horizontal" => WinBorder::Horizontal,
            other => {
                return Err(spec::error(
                    who,
                    format!(
                        "field 'border' is {other:?}, expected none, plain, rounded, double, thick, horizontal or 8 chars"
                    ),
                ));
            }
        }),
        Value::Table(t) => {
            let mut chars: Vec<String> = Vec::with_capacity(8);
            for entry in t.sequence_values::<Value>() {
                match entry? {
                    Value::String(s) => {
                        let s = s.to_str()?.to_string();
                        let width = crate::render_tree::visual_width(&s);
                        if width > 1
                            || s.chars().any(char::is_control)
                            || (width == 0 && !s.is_empty())
                        {
                            return Err(spec::error(
                                who,
                                format!("field 'border': {s:?} must be one cell or empty"),
                            ));
                        }
                        chars.push(s);
                    }
                    other => {
                        return Err(spec::error(
                            who,
                            format!(
                                "field 'border' holds strings, got {}",
                                spec::describe(&other)
                            ),
                        ));
                    }
                }
            }
            let chars: [String; 8] = chars.try_into().map_err(|c: Vec<String>| {
                spec::error(
                    who,
                    format!(
                        "field 'border' needs 8 chars in nvim order, got {}",
                        c.len()
                    ),
                )
            })?;
            Ok(WinBorder::Custom(Box::new(chars)))
        }
        other => Err(spec::error(
            who,
            format!(
                "field 'border' must be a string or 8 chars, got {}",
                spec::describe(&other)
            ),
        )),
    }
}

fn padding(value: Value, who: &str) -> mlua::Result<Padding> {
    let one = |v: Value| -> mlua::Result<u16> {
        match v {
            Value::Integer(n) if (0..=8).contains(&n) => Ok(n as u16),
            other => Err(spec::error(
                who,
                format!("field 'padding' takes integers 0..8, got {other:?}"),
            )),
        }
    };
    match value {
        Value::Table(t) => {
            let sides: Vec<u16> = t
                .sequence_values::<Value>()
                .map(|v| v.and_then(&one))
                .collect::<mlua::Result<_>>()?;
            match sides.as_slice() {
                [v, h] => Ok(Padding {
                    top: *v,
                    right: *h,
                    bottom: *v,
                    left: *h,
                }),
                [t, r, b, l] => Ok(Padding {
                    top: *t,
                    right: *r,
                    bottom: *b,
                    left: *l,
                }),
                _ => Err(spec::error(
                    who,
                    "field 'padding' is n, {v, h} or {top, right, bottom, left}",
                )),
            }
        }
        other => {
            let n = one(other)?;
            Ok(Padding {
                top: n,
                right: n,
                bottom: n,
                left: n,
            })
        }
    }
}

fn style_name(value: &str, who: &str, key: &str) -> mlua::Result<String> {
    if value.is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
        return Err(spec::error(
            who,
            format!("field '{key}' must name a theme style (1..128 bytes)"),
        ));
    }
    Ok(value.to_string())
}

/// A title or footer: a string, or a `line` node of spans.
fn line(value: Value, who: &str, key: &str) -> mlua::Result<LineNode> {
    let node = match value {
        Value::String(s) => {
            return Ok(LineNode {
                id: None,
                fill: None,
                spans: vec![TextNode {
                    fg: None,
                    bg: None,
                    id: None,
                    text: crate::render_tree::sanitize_text(&s.to_str()?),
                    style: None,
                    min_width: None,
                    caret: false,
                }],
                style: None,
                align: LineAlign::Left,
            });
        }
        other => render_node_from_lua_value(other)
            .map_err(|e| spec::error(who, format!("field '{key}': {e}")))?,
    };
    // A hook's tag wraps the node it labels; the title is the node itself.
    let mut node = node;
    while let RenderNode::Tagged(tagged) = node {
        node = *tagged.child;
    }
    match node {
        RenderNode::Line(line) => {
            validate_render_tree(&RenderNode::Line(line.clone()), &RenderBudget::default())
                .map_err(|e| spec::error(who, format!("field '{key}': {e}")))?;
            Ok(line)
        }
        RenderNode::Text(text) => Ok(LineNode {
            id: None,
            fill: None,
            spans: vec![text],
            style: None,
            align: LineAlign::Left,
        }),
        _ => Err(spec::error(
            who,
            format!("field '{key}' must be a string or a line node"),
        )),
    }
}

/// Registers the window's functions under fresh ids.
struct Register<'a> {
    lua: &'a Lua,
    registries: &'a UiRegistries,
    id: WinId,
    /// Ids registered by this call, dropped again when the call fails.
    made: Vec<String>,
}

impl Register<'_> {
    fn function(&mut self, name: &str, f: mlua::Function) -> mlua::Result<String> {
        let cb = format!(
            "win.{}.{name}.{}",
            self.id,
            self.registries.effects.next_id()
        );
        self.registries
            .callbacks
            .lock()
            .map_err(lock_err)?
            .register(self.lua, cb.clone(), f)?;
        self.made.push(cb.clone());
        Ok(cb)
    }

    fn forget(self) {
        if let Ok(mut table) = self.registries.callbacks.lock() {
            for id in &self.made {
                table.remove(id);
            }
        }
    }
}

fn key_action(
    reg: &mut Register,
    who: &str,
    name: &str,
    value: Value,
) -> mlua::Result<(WinKeyAction, Option<String>)> {
    Ok(match value {
        Value::Boolean(false) => (WinKeyAction::Unbound, None),
        Value::Function(f) => (WinKeyAction::Call(reg.function("key", f)?), None),
        Value::String(s) => {
            let action = s.to_str()?.to_string();
            if action == "close" {
                return Ok((WinKeyAction::Close, None));
            }
            let resolved = action_from_string(&action);
            if let UiAction::LuaCallback { callback_id } = &resolved
                && !reg
                    .registries
                    .callbacks
                    .lock()
                    .map_err(lock_err)?
                    .contains(callback_id)
            {
                return Err(spec::error(
                    who,
                    format!("key {name:?} names the action {action:?}, which does not exist"),
                ));
            }
            (WinKeyAction::Action(resolved), None)
        }
        Value::Table(t) => {
            for pair in t.pairs::<Value, Value>() {
                let (k, _) = pair?;
                let ok = match &k {
                    Value::Integer(1) => true,
                    Value::String(s) => &*s.to_str()? == "desc",
                    _ => false,
                };
                if !ok {
                    return Err(spec::error(
                        who,
                        format!("key {name:?} takes {{ action, desc = ... }}"),
                    ));
                }
            }
            let desc = spec::string(&t, who, "desc")?;
            if let Some(desc) = &desc
                && (desc.len() > 128 || desc.chars().any(char::is_control))
            {
                return Err(spec::error(
                    who,
                    format!("key {name:?}: desc must be at most 128 bytes without controls"),
                ));
            }
            let inner: Value = t.get(1)?;
            if !matches!(inner, Value::String(_) | Value::Function(_)) {
                return Err(spec::error(
                    who,
                    format!("key {name:?}: [1] must be an action name or a function"),
                ));
            }
            let (action, _) = key_action(reg, who, name, inner)?;
            (action, desc)
        }
        other => {
            return Err(spec::error(
                who,
                format!(
                    "key {name:?} must map to an action name, a function, false or {{ action, desc }}, got {}",
                    spec::describe(&other)
                ),
            ));
        }
    })
}

fn keys(reg: &mut Register, who: &str, table: Table) -> mlua::Result<Vec<WinKey>> {
    let mut keys = Vec::new();
    for pair in table.pairs::<Value, Value>() {
        let (name, value) = pair?;
        let Value::String(name) = name else {
            return Err(spec::error(who, "field 'keys' maps key strings to actions"));
        };
        let name = name.to_str()?.to_string();
        let sequence =
            parse_lua_key(&name).map_err(|e| spec::error(who, format!("key {name:?}: {e}")))?;
        if sequence.0.iter().any(|c| c.ctrl && !c.alt && c.key == "c") {
            return Err(spec::error(
                who,
                format!("key {name:?}: <C-c> always closes the window, so it cannot be bound"),
            ));
        }
        let (action, desc) = key_action(reg, who, &name, value)?;
        keys.push(WinKey {
            sequence,
            label: name,
            action,
            desc,
        });
    }
    keys.sort_by(|a, b| a.label.cmp(&b.label));
    Ok(keys)
}

/// Apply the fields of `table` to `spec`. `patch` allows `false` resets.
fn apply(
    reg: &mut Register,
    spec_out: &mut WinSpec,
    table: &Table,
    who: &str,
    patch: bool,
) -> mlua::Result<()> {
    spec::only_keys(table, who, WIN_KEYS)?;
    let fresh = new_spec(spec_out.id, String::new());
    for key in WIN_KEYS {
        let value: Value = table.get(*key)?;
        if matches!(value, Value::Nil) {
            continue;
        }
        if patch && matches!(value, Value::Boolean(false)) && RESETTABLE.contains(key) {
            let s = &mut *spec_out;
            match *key {
                "title" => {
                    s.title = None;
                    s.geometry.title = false;
                }
                "footer" => {
                    s.footer = None;
                    s.geometry.footer = false;
                }
                "min_width" => s.geometry.min_width = None,
                "max_width" => s.geometry.max_width = None,
                "min_height" => s.geometry.min_height = None,
                "max_height" => s.geometry.max_height = None,
                "refresh_ms" => s.refresh_ms = None,
                "blend" => s.blend = 0,
                "name" => s.name = None,
                "keys" => s.keys.clear(),
                "styles" => s.styles = fresh.styles.clone(),
                "on_close" => s.callbacks.on_close = None,
                "on_resize" => s.callbacks.on_resize = None,
                "on_focus" => s.callbacks.on_focus = None,
                "on_blur" => s.callbacks.on_blur = None,
                "on_key" => s.callbacks.on_key = None,
                "on_input" => s.callbacks.on_input = None,
                "on_scroll" => s.callbacks.on_scroll = None,
                "on_click" => s.callbacks.on_click = None,
                _ => {}
            }
            continue;
        }
        let g = &mut spec_out.geometry;
        let string = || -> mlua::Result<String> {
            spec::string(table, who, key)?.ok_or_else(|| spec::error(who, "unreachable"))
        };
        match *key {
            "render" => {
                let f = spec::function(table, who, key)?.expect("not nil");
                spec_out.callbacks.render = reg.function("render", f)?;
            }
            "on_close" | "on_resize" | "on_focus" | "on_blur" | "on_key" | "on_input"
            | "on_scroll" | "on_click" => {
                let f = spec::function(table, who, key)?.expect("not nil");
                let cb = Some(reg.function(key, f)?);
                let c = &mut spec_out.callbacks;
                match *key {
                    "on_close" => c.on_close = cb,
                    "on_resize" => c.on_resize = cb,
                    "on_focus" => c.on_focus = cb,
                    "on_blur" => c.on_blur = cb,
                    "on_input" => c.on_input = cb,
                    "on_scroll" => c.on_scroll = cb,
                    "on_click" => c.on_click = cb,
                    _ => c.on_key = cb,
                }
            }
            "name" => {
                let name = string()?;
                let ok = (1..=64).contains(&name.len())
                    && name.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.-".contains(&b)
                    });
                if !ok {
                    return Err(spec::error(
                        who,
                        format!("field 'name' is {name:?}, expected 1..64 of a-z 0-9 _ . -"),
                    ));
                }
                spec_out.name = Some(name);
            }
            "relative" => g.relative = relative(value, who)?,
            "anchor" => g.anchor = anchor(&string()?, who, key)?,
            "at" => {
                g.at = anchor(&string()?, who, key)?;
                spec_out.at_set = true;
            }
            "row" => g.row = offset(value, who, key)?,
            "col" => g.col = offset(value, who, key)?,
            "dock" => {
                g.dock = Some(match &*string()? {
                    "top" => Dock::Top,
                    "bottom" => Dock::Bottom,
                    "left" => Dock::Left,
                    "right" => Dock::Right,
                    other => {
                        return Err(spec::error(
                            who,
                            format!(
                                "field 'dock' is {other:?}, expected top, bottom, left or right"
                            ),
                        ));
                    }
                })
            }
            "width" => g.width = size(value, who, key)?,
            "height" => g.height = size(value, who, key)?,
            "min_width" => g.min_width = Some(cells(value, who, key)?),
            "min_height" => g.min_height = Some(cells(value, who, key)?),
            "max_width" => g.max_width = Some(limit(value, who, key)?),
            "max_height" => g.max_height = Some(limit(value, who, key)?),
            "border" => g.border = border(value, who)?,
            "padding" => g.padding = padding(value, who)?,
            "title" => {
                spec_out.title = Some(line(value, who, key)?);
                spec_out.geometry.title = true;
            }
            "footer" => {
                let footer = match &value {
                    Value::String(s) if &*s.to_str()? == "keys" => WinFooter::Keys,
                    _ => WinFooter::Line(line(value, who, key)?),
                };
                spec_out.footer = Some(footer);
                spec_out.geometry.footer = true;
            }
            "title_pos" => spec_out.title_pos = pos(&string()?, who, key)?,
            "footer_pos" => spec_out.footer_pos = pos(&string()?, who, key)?,
            "backdrop" => {
                spec_out.backdrop = match value {
                    Value::Boolean(false) => WinBackdrop::None,
                    Value::Integer(n) if (1..=100).contains(&n) => WinBackdrop::Dim(n as u8),
                    Value::String(s) => WinBackdrop::Style(style_name(&s.to_str()?, who, key)?),
                    other => {
                        return Err(spec::error(
                            who,
                            format!(
                                "field 'backdrop' must be false, a dim percent 1..100 or a style name, got {other:?}"
                            ),
                        ));
                    }
                }
            }
            "blend" => match spec::integer(table, who, key)? {
                Some(n) if (0..=100).contains(&n) => spec_out.blend = n as u8,
                _ => return Err(spec::error(who, "field 'blend' must be 0..100")),
            },
            "zindex" => match spec::integer(table, who, key)? {
                Some(z) if (1..=1000).contains(&z) => spec_out.zindex = z as u16,
                _ => return Err(spec::error(who, "field 'zindex' must be 1..1000")),
            },
            "focusable" => spec_out.focusable = spec::boolean(table, who, key)?.expect("not nil"),
            "enter" => spec_out.enter = spec::boolean(table, who, key)?,
            "modal" => spec_out.modal = spec::boolean(table, who, key)?,
            "hidden" => spec_out.hidden = spec::boolean(table, who, key)?.expect("not nil"),
            "card" => spec_out.card = spec::boolean(table, who, key)?.expect("not nil"),
            "keys" => {
                let t = spec::table(table, who, key)?.expect("not nil");
                spec_out.keys = keys(reg, who, t)?;
            }
            "redraw" => {
                spec_out.redraw = match &*string()? {
                    "frame" => RedrawMode::Frame,
                    "state" => RedrawMode::State,
                    "manual" => RedrawMode::Manual,
                    other => {
                        return Err(spec::error(
                            who,
                            format!("field 'redraw' is {other:?}, expected frame, state or manual"),
                        ));
                    }
                }
            }
            "refresh_ms" => match spec::integer(table, who, key)? {
                Some(ms) if (50..=60_000).contains(&ms) => spec_out.refresh_ms = Some(ms as u64),
                Some(ms) => {
                    return Err(spec::error(
                        who,
                        format!("field 'refresh_ms' is {ms}, expected 50 to 60000"),
                    ));
                }
                None => {}
            },
            "styles" => {
                let t = spec::table(table, who, key)?.expect("not nil");
                spec::only_keys(
                    &t,
                    who,
                    &["normal", "border", "title", "footer", "backdrop"],
                )?;
                let mut styles = fresh.styles.clone();
                for (name, slot) in [
                    ("normal", &mut styles.normal),
                    ("border", &mut styles.border),
                    ("title", &mut styles.title),
                    ("footer", &mut styles.footer),
                    ("backdrop", &mut styles.backdrop),
                ] {
                    if let Some(v) = spec::string(&t, who, name)? {
                        *slot = style_name(&v, who, &format!("styles.{name}"))?;
                    }
                }
                spec_out.styles = styles;
            }
            _ => {}
        }
    }
    // `at` defaults to `anchor` (5.2.1) until a call names it.
    if !spec_out.at_set {
        spec_out.geometry.at = spec_out.geometry.anchor;
    }
    check(spec_out, who)
}

/// Rules across fields.
fn check(spec_out: &WinSpec, who: &str) -> mlua::Result<()> {
    if spec_out.callbacks.render.is_empty() {
        return Err(spec::error(who, "field 'render' is required"));
    }
    if spec_out.enter == Some(true) && !spec_out.focusable {
        return Err(spec::error(who, "enter = true needs focusable"));
    }
    let g = &spec_out.geometry;
    if let Some(dock) = g.dock {
        let docked = match dock {
            Dock::Top | Dock::Bottom => g.height,
            Dock::Left | Dock::Right => g.width,
        };
        if docked == WinSize::Fit {
            return Err(spec::error(
                who,
                "a dock takes cells or \"N%\" on its docked axis, not \"fit\"",
            ));
        }
        if g.relative != Relative::Editor
            || g.anchor != Anchor::C
            || g.at != Anchor::C
            || g.row != 0
            || g.col != 0
        {
            return Err(spec::error(
                who,
                "a dock takes no relative, anchor, at, row or col",
            ));
        }
    }
    if let Relative::Win(target) = g.relative
        && target == spec_out.id
    {
        return Err(spec::error(who, "a window cannot be relative to itself"));
    }
    Ok(())
}

/// Who is opening a window, as the diagnostics name them.
fn opener(lua: &Lua) -> String {
    rb_lua::attribution::effective(lua).owner.key()
}

fn open(lua: &Lua, regs: &UiRegistries, table: Table) -> mlua::Result<WinId> {
    let who = "rb.ui.win.open";
    let id = regs.effects.next_id();
    if regs.windows.lock().map_err(lock_err)?.specs.len() >= MAX_WINDOWS {
        return Err(spec::error(
            who,
            format!("{MAX_WINDOWS} windows are open already"),
        ));
    }
    let mut spec_out = new_spec(id, opener(lua));
    let mut reg = Register {
        lua,
        registries: regs,
        id,
        made: Vec::new(),
    };
    // `false` resets only in a patch; in an open it is a wrong type, except
    // where it is a value (`backdrop`, booleans).
    if let Err(e) = apply(&mut reg, &mut spec_out, &table, who, false) {
        reg.forget();
        return Err(e);
    }
    spec_out.geometry.title = spec_out.title.is_some();
    spec_out.geometry.footer = spec_out.footer.is_some();
    regs.windows
        .lock()
        .map_err(lock_err)?
        .specs
        .insert(id, spec_out.clone());
    regs.effects.push(UiEffect::WinOpen(Box::new(spec_out)));
    Ok(id)
}

/// The id a call names, which must be open.
fn known(regs: &UiRegistries, who: &str, id: i64) -> mlua::Result<WinSpec> {
    let table = regs.windows.lock().map_err(lock_err)?;
    u64::try_from(id)
        .ok()
        .and_then(|id| table.specs.get(&id))
        .cloned()
        .ok_or_else(|| spec::error(who, format!("no window {id}")))
}

pub(in crate::lua) fn update(
    lua: &Lua,
    regs: &UiRegistries,
    id: i64,
    patch: Table,
) -> mlua::Result<()> {
    let who = "rb.ui.win.update";
    let mut spec_out = known(regs, who, id)?;
    let mut reg = Register {
        lua,
        registries: regs,
        id: spec_out.id,
        made: Vec::new(),
    };
    if let Err(e) = apply(&mut reg, &mut spec_out, &patch, who, true) {
        reg.forget();
        return Err(e);
    }
    let mut table = regs.windows.lock().map_err(lock_err)?;
    let Some(slot) = table.specs.get_mut(&spec_out.id) else {
        drop(table);
        reg.forget();
        return Err(spec::error(who, format!("no window {id}")));
    };
    *slot = spec_out.clone();
    drop(table);
    regs.effects.push(UiEffect::WinUpdate(Box::new(spec_out)));
    Ok(())
}

/// Take window `id` out of the mirror at once, so `info`, `list` and the
/// count see the close, and ask the runtime to unmount it.
fn close(regs: &UiRegistries, id: WinId) -> mlua::Result<()> {
    if regs
        .windows
        .lock()
        .map_err(lock_err)?
        .specs
        .remove(&id)
        .is_some()
    {
        regs.effects.push(UiEffect::WinClose(id));
    }
    Ok(())
}

fn rect_table(lua: &Lua, rect: Rect) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("x", rect.x)?;
    t.set("y", rect.y)?;
    t.set("width", rect.width)?;
    t.set("height", rect.height)?;
    Ok(t)
}

fn info_table(lua: &Lua, spec_in: &WinSpec, frame: Option<&WinFrame>) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("id", spec_in.id)?;
    if let Some(name) = &spec_in.name {
        t.set("name", name.as_str())?;
    }
    let frame = frame.copied().unwrap_or_default();
    if let Some(rects) = frame.rects {
        t.set("rect", rect_table(lua, rects.outer)?)?;
        t.set("inner", rect_table(lua, rects.inner)?)?;
    }
    t.set("visible", frame.visible)?;
    t.set("focused", frame.focused)?;
    t.set("hidden", spec_in.hidden)?;
    t.set("card", spec_in.card)?;
    t.set("focusable", spec_in.focusable)?;
    t.set("z", spec_in.zindex)?;
    t.set("blend", spec_in.blend)?;
    t.set("owner", spec_in.owner.as_str())?;
    Ok(t)
}

pub(in crate::lua) fn register(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let win = lua.create_table()?;

    let regs = registries.clone();
    bind(
        lua,
        &win,
        ui_doc(
            "rb.ui.win.open",
            "fun(opts: table): integer",
            "Mount a window and return its id. `render(ctx)` returns its node. Geometry: `relative` (editor, cursor, { panel = id }, { win = id }), `anchor` (the window's point, NW..SE, default C) placed on the target's `at` point (default = anchor), `row`/`col` offsets, `width`/`height` (outer cells, \"N%\" or \"fit\", default \"60%\"/\"fit\"), `min_*`/`max_*`, or `dock` (top, bottom, left, right) to take space from the layout. Chrome: `border` (none, plain, rounded, double, thick, horizontal or 8 chars in nvim order, default rounded), `title`/`footer` (string or line node; footer \"keys\" lists keys that have a desc) with `*_pos`, `padding` (n, {v, h} or {t, r, b, l}), `backdrop` (false, dim percent 1..100 or a style name), `blend` (0..100, default 0: how far the window's colors move toward what is under it, so a window can fade out; needs RGB colors under and in it, and at 100 the window shows what is under it), `styles` (normal, border, title, footer, backdrop). Stacking and input: `zindex` (1..1000, default 50), `focusable` (default true), `enter` (take focus, default = focusable), `modal` (swallow unbound keys, default = enter), `hidden`, `card` (the window answers an approval card: it takes no key while the approval quiet gap runs), `name` (keymap context `win:<name>`), `keys` (key or sequence to \"close\", a UI action name, a function, false, or { action, desc }), `on_key(ctx, key, char)` for unbound keys, `on_input(ctx, ev)` for the events of its `input` nodes (ev = { id, kind = change|submit|cancel, value, cursor }), `on_scroll(ctx, ev)` for the wheel when no `scroll` node is under it and `on_click(ctx, ev)` for a left click (ev = { node_id?, row, col, dir|button }, row and col relative to the node under the pointer; mouse capture must be on). `redraw` is frame, state (default) or manual; `refresh_ms` 50..60000. Callbacks `on_close` (once, however it closes), `on_resize`, `on_focus`, `on_blur`. Ctrl-c always closes a focused window; Esc closes it unless bound. A native approval parks focusable windows and nothing draws over the card. At most 64 windows.",
        ),
        move |lua, table: Table| open(lua, &regs, table),
    )?;

    let regs = registries.clone();
    bind(
        lua,
        &win,
        ui_doc(
            "rb.ui.win.update",
            "fun(id: integer, patch: table)",
            "Merge `patch` into a window's spec. A field given replaces the old one; `keys` and `styles` replace the whole table. `false` resets title, footer, min_*/max_*, refresh_ms, blend, name, keys, styles and each on_* to its default. The next frame renders it again. An unknown id is an error.",
        ),
        move |lua, (id, patch): (i64, Table)| update(lua, &regs, id, patch),
    )?;

    for (name, shown) in [("show", true), ("hide", false)] {
        let regs = registries.clone();
        let path = format!("rb.ui.win.{name}");
        let doc = if shown {
            "Draw a hidden window again. It takes focus when `enter`. An unknown id is an error."
        } else {
            "Stop drawing a window and take it off the focus stack. Its spec and Lua state stay. An unknown id is an error."
        };
        bind(
            lua,
            &win,
            ui_doc(&path, "fun(id: integer)", doc),
            move |_, id: i64| {
                let who = if shown {
                    "rb.ui.win.show"
                } else {
                    "rb.ui.win.hide"
                };
                let spec_in = known(&regs, who, id)?;
                if let Some(spec_out) = regs
                    .windows
                    .lock()
                    .map_err(lock_err)?
                    .specs
                    .get_mut(&spec_in.id)
                {
                    spec_out.hidden = !shown;
                }
                regs.effects.push(UiEffect::WinShow {
                    id: spec_in.id,
                    shown,
                });
                Ok(())
            },
        )?;
    }

    let regs = registries.clone();
    bind(
        lua,
        &win,
        ui_doc(
            "rb.ui.win.focus",
            "fun(id: integer)",
            "Put a window on top of the focus stack, so it takes the keys. A window that is hidden, not focusable or unknown is an error.",
        ),
        move |_, id: i64| {
            let who = "rb.ui.win.focus";
            let spec_in = known(&regs, who, id)?;
            if !spec_in.focusable {
                return Err(spec::error(who, format!("window {id} is not focusable")));
            }
            if spec_in.hidden {
                return Err(spec::error(who, format!("window {id} is hidden")));
            }
            regs.effects.push(UiEffect::WinFocus(spec_in.id));
            Ok(())
        },
    )?;

    let regs = registries.clone();
    bind(
        lua,
        &win,
        ui_doc(
            "rb.ui.win.close",
            "fun(id: integer)",
            "Unmount a window. Its `on_close` runs once, whatever closed it. An unknown or closed id does nothing.",
        ),
        move |_, id: i64| {
            if let Ok(id) = u64::try_from(id) {
                close(&regs, id)?;
            }
            Ok(())
        },
    )?;

    let regs = registries.clone();
    bind(
        lua,
        &win,
        ui_doc(
            "rb.ui.win.redraw",
            "fun(id: integer)",
            "Render a window again on the next frame, for `redraw = \"manual\"` or `\"state\"`. An unknown id is an error.",
        ),
        move |_, id: i64| {
            let spec_in = known(&regs, "rb.ui.win.redraw", id)?;
            regs.effects.push(UiEffect::WinRedraw(spec_in.id));
            Ok(())
        },
    )?;

    let regs = registries.clone();
    bind(
        lua,
        &win,
        ui_doc(
            "rb.ui.win.info",
            "fun(id: integer): { id: integer, name: string?, rect: table?, inner: table?, visible: boolean, focused: boolean, hidden: boolean, focusable: boolean, z: integer, owner: string }?",
            "A window as the last frame drew it: `rect` (outer) and `inner` as { x, y, width, height }, nil before it was drawn. nil for an unknown id.",
        ),
        move |lua, id: i64| {
            let table = regs.windows.lock().map_err(lock_err)?;
            let Some(spec_in) = u64::try_from(id).ok().and_then(|id| table.specs.get(&id)) else {
                return Ok(Value::Nil);
            };
            Ok(Value::Table(info_table(
                lua,
                spec_in,
                table.frames.get(&spec_in.id),
            )?))
        },
    )?;

    let regs = registries.clone();
    bind(
        lua,
        &win,
        ui_doc(
            "rb.ui.win.list",
            "fun(): table[]",
            "The open windows as `rb.ui.win.info` rows, in draw order (zindex, then open order), bottom first.",
        ),
        move |lua, ()| {
            let table = regs.windows.lock().map_err(lock_err)?;
            let mut specs: Vec<&WinSpec> = table.specs.values().collect();
            specs.sort_by_key(|s| (s.zindex, s.id));
            let out = lua.create_table()?;
            for (i, spec_in) in specs.into_iter().enumerate() {
                out.set(
                    i + 1,
                    info_table(lua, spec_in, table.frames.get(&spec_in.id))?,
                )?;
            }
            Ok(out)
        },
    )?;

    let regs = registries.clone();
    bind(
        lua,
        &win,
        ui_doc(
            "rb.ui.win.scroll",
            "fun(owner: integer|string, id: string, offset?: integer): { offset: integer, content: integer, viewport: integer, max: integer }?",
            "The state of a `scroll` node's region of a window or panel: the `offset` the wheel moves (the content row at the top of the viewport, so `max` = content - viewport is the largest it takes) and what the last paint saw. With `offset`, set it, clamped to `max`, and redraw the window. nil until the region has painted once.",
        ),
        move |lua, (who_owns, id, offset): (Value, String, Option<u16>)| {
            let who = "rb.ui.win.scroll";
            let owner = super::field::owner(&regs, who, who_owns)?;
            super::field::field_id(who, &id)?;
            let mut scrolls = regs.scrolls.lock().map_err(lock_err)?;
            if let Some(offset) = offset {
                if !scrolls.set(owner.clone(), &id, offset) {
                    return Err(mlua::Error::RuntimeError(format!(
                        "{who}: at most {} scroll regions per window or panel",
                        crate::runtime::scroll::MAX_SCROLLS
                    )));
                }
                if let FieldOwner::Win(id) = owner {
                    regs.effects.push(UiEffect::WinRedraw(id));
                }
            }
            let Some(region) = scrolls.region(&owner, &id) else {
                return Ok(Value::Nil);
            };
            let t = lua.create_table()?;
            t.set("offset", region.offset)?;
            t.set("content", region.content)?;
            t.set("viewport", region.viewport)?;
            t.set("max", region.max_offset())?;
            Ok(Value::Table(t))
        },
    )?;
    ui.set("win", win)?;

    let regs = registries.clone();
    bind(
        lua,
        ui,
        ui_doc(
            "rb.ui.screen",
            "fun(): { width: integer, height: integer }",
            "The size of the screen at the last frame.",
        ),
        move |lua, ()| {
            let (width, height) = regs.windows.lock().map_err(lock_err)?.screen;
            let t = lua.create_table()?;
            t.set("width", width)?;
            t.set("height", height)?;
            Ok(t)
        },
    )?;

    let regs = registries.clone();
    bind(
        lua,
        ui,
        ui_doc(
            "rb.ui.cursor_pos",
            "fun(): { x: integer, y: integer }?",
            "The screen cell of the input cursor at the last frame, 0-based. nil when no cursor showed.",
        ),
        move |lua, ()| {
            let Some(cursor) = regs.windows.lock().map_err(lock_err)?.cursor else {
                return Ok(Value::Nil);
            };
            let t = lua.create_table()?;
            t.set("x", cursor.x)?;
            t.set("y", cursor.y)?;
            Ok(Value::Table(t))
        },
    )?;

    let panel: Table = ui.get("panel")?;
    let regs = registries.clone();
    bind(
        lua,
        &panel,
        ui_doc(
            "rb.ui.panel.rect",
            "fun(id: string): { x: integer, y: integer, width: integer, height: integer }?",
            "Where a panel was drawn at the last frame. nil when it was not drawn.",
        ),
        move |lua, id: String| {
            let rect = regs
                .windows
                .lock()
                .map_err(lock_err)?
                .panels
                .get(&id)
                .copied();
            match rect {
                Some(rect) => Ok(Value::Table(rect_table(lua, rect)?)),
                None => Ok(Value::Nil),
            }
        },
    )?;

    let focus: Table = ui.get("focus")?;
    let regs = registries.clone();
    bind(
        lua,
        &focus,
        ui_doc(
            "rb.ui.focus.get",
            "fun(): { kind: 'input'|'panel'|'win', id: string|integer|nil }",
            "The top of the focus stack, as the runtime last applied it: the input, a panel or a window.",
        ),
        move |lua, ()| {
            let top = regs.windows.lock().map_err(lock_err)?.focus.clone();
            let t = lua.create_table()?;
            match top {
                FocusTop::Input => t.set("kind", "input")?,
                FocusTop::Panel(id) => {
                    t.set("kind", "panel")?;
                    t.set("id", id)?;
                }
                FocusTop::Win(id) => {
                    t.set("kind", "win")?;
                    t.set("id", id)?;
                }
            }
            Ok(t)
        },
    )
}

/// What a window callback gets besides its `ctx`.
pub enum WinCall<'a> {
    /// A key function, `on_close`, `on_resize`, `on_focus`, `on_blur`.
    Plain,
    /// `on_key(ctx, key, char)`.
    Key { key: &'a str, char: Option<char> },
    /// `on_input(ctx, ev)`.
    Input(&'a crate::runtime::win_input::InputEvent),
    /// `on_scroll(ctx, ev)`, `on_click(ctx, ev)`.
    Mouse(&'a WinMouseEvent),
}

/// A mouse event a window's `on_scroll` and `on_click` receive: the
/// pointer's cell relative to the node it is over (the window's inner
/// rect when no node with an `id` covers it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WinMouseEvent {
    /// The `id` of the node under the pointer, when it has one.
    pub node_id: Option<String>,
    /// 0-based row of the pointer inside that rect.
    pub row: u16,
    /// 0-based column of the pointer inside that rect.
    pub col: u16,
    pub kind: WinMouseKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WinMouseKind {
    /// A plain left click: the table carries `button = "left"`.
    Click,
    /// The wheel towards the start of the content: `dir = "up"`.
    ScrollUp,
    /// The wheel towards the end of the content: `dir = "down"`.
    ScrollDown,
}

/// The frame facts a window's `ctx` carries.
pub struct WinCtxArgs<'a> {
    pub width: u16,
    pub height: u16,
    pub focused: bool,
    pub state: &'a Value,
    pub session_id: Option<&'a str>,
}

/// What the runtime calls into a window's functions and timers with.
impl UiLuaHost {
    fn win_function(&self, callback: &str) -> Result<mlua::Function> {
        self.registries
            .callbacks
            .lock()
            .map_err(|e| anyhow!("callback table poisoned: {e}"))?
            .function(&self.lua, callback)
            .map_err(lua_err)?
            .ok_or_else(|| anyhow!("callback '{callback}' not found"))
    }

    fn win_ctx(&self, id: WinId, args: &WinCtxArgs) -> mlua::Result<Table> {
        let lua = &self.lua;
        let ctx = lua.create_table()?;
        ctx.set("id", id)?;
        let area = lua.create_table()?;
        area.set("width", args.width)?;
        area.set("height", args.height)?;
        ctx.set("area", area)?;
        ctx.set("state", args.state.clone())?;
        ctx.set("focused", args.focused)?;
        if let Some(session_id) = args.session_id {
            ctx.set("session_id", session_id)?;
        }
        ctx.set("ipc", super::super::json::build_ipc_table(lua)?)?;
        let regs = self.registries.clone();
        ctx.set("close", lua.create_function(move |_, ()| close(&regs, id))?)?;
        let effects = self.registries.effects.clone();
        ctx.set(
            "redraw",
            lua.create_function(move |_, ()| {
                effects.push(UiEffect::WinRedraw(id));
                Ok(())
            })?,
        )?;
        let regs = self.registries.clone();
        ctx.set(
            "update",
            lua.create_function(move |lua, patch: Table| update(lua, &regs, id as i64, patch))?,
        )?;
        Ok(ctx)
    }

    /// The node a window's `render` returns, checked against the budget.
    pub fn call_win_render(&self, spec_in: &WinSpec, args: &WinCtxArgs) -> Result<RenderNode> {
        let callback = &spec_in.callbacks.render;
        let func = self.win_function(callback)?;
        let ctx = self.win_ctx(spec_in.id, args).map_err(lua_err)?;
        let deadline =
            Instant::now() + std::time::Duration::from_millis(self.budget.panel_render_ms);
        let raw: Value = with_deadline(&self.lua, deadline, || func.call::<Value>(ctx))
            .map_err(|e| anyhow!("window render '{callback}': {e}"))?;
        let node = render_node_from_lua_value(raw)?;
        let budget = RenderBudget {
            max_text_bytes: self.budget.max_render_bytes,
            ..Default::default()
        };
        validate_render_tree(&node, &budget).map_err(|e| anyhow!("'{callback}' output: {e}"))?;
        Ok(node)
    }

    /// Run one of a window's functions. What it returns is a command result,
    /// as a window key does; `on_key` answers with a boolean in `handled`.
    pub fn call_win_callback(
        &self,
        id: WinId,
        callback: &str,
        args: &WinCtxArgs,
        call: WinCall,
    ) -> Result<(crate::lua::CommandResult, bool)> {
        let func = self.win_function(callback)?;
        let ctx = self.win_ctx(id, args).map_err(lua_err)?;
        let deadline =
            Instant::now() + std::time::Duration::from_millis(self.budget.command_callback_ms);
        let raw: Value = with_deadline(&self.lua, deadline, || match call {
            WinCall::Plain => func.call::<Value>(ctx),
            WinCall::Key { key, char } => {
                let char = char.map(|c| c.to_string());
                func.call::<Value>((ctx, key.to_string(), char))
            }
            WinCall::Input(ev) => {
                func.call::<Value>((ctx, super::field::event_table(&self.lua, ev)?))
            }
            WinCall::Mouse(ev) => {
                let t = self.lua.create_table()?;
                if let Some(id) = &ev.node_id {
                    t.set("node_id", id.clone())?;
                }
                t.set("row", ev.row)?;
                t.set("col", ev.col)?;
                match ev.kind {
                    WinMouseKind::Click => t.set("button", "left")?,
                    WinMouseKind::ScrollUp => t.set("dir", "up")?,
                    WinMouseKind::ScrollDown => t.set("dir", "down")?,
                }
                func.call::<Value>((ctx, t))
            }
        })
        .map_err(|e| anyhow!("window callback '{callback}': {e}"))?;
        if let Value::Boolean(handled) = raw {
            return Ok((crate::lua::CommandResult::None, handled));
        }
        let handled = !matches!(raw, Value::Nil);
        Ok((
            super::super::render_node::command_result_from_lua_value(raw)?,
            handled,
        ))
    }

    /// Forget the functions of a closed window, or the ones an update left.
    pub fn forget_win_callbacks(&self, ids: &[String]) {
        if let Ok(mut table) = self.registries.callbacks.lock() {
            for id in ids {
                table.remove(id);
            }
        }
    }

    /// Run a timer's function under the command budget.
    pub fn call_timer(&self, callback: &str) -> Result<()> {
        let func = self.win_function(callback)?;
        let deadline =
            Instant::now() + std::time::Duration::from_millis(self.budget.command_callback_ms);
        let result = with_deadline(&self.lua, deadline, || func.call::<Value>(()));
        self.forget_win_callbacks(&[callback.to_string()]);
        result.map(|_| ()).map_err(|e| anyhow!("timer: {e}"))
    }
}
