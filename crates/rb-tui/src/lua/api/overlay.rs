//! `rb.ui.picker`: the spec a plugin hands over, and the calls the runtime
//! makes back into it.
//!
//! A spec is read once, strictly, when the plugin opens it. Its functions go
//! into the callback table under `overlay.<id>.<name>` and leave it when the
//! overlay closes. The runtime owns what is on screen: the picker's query and
//! selection. Lua supplies content and reacts.

use super::super::*;
use super::effects::UiEffect;
use super::spec;
use super::statusline::ui_doc;
use rb_lua::doc::bind;

/// The most entries a picker shows or holds.
pub const MAX_PICKER_ITEMS: usize = 10_000;
/// The most overlays open at once. A plugin that opens one per event would
/// otherwise stack them without end.
pub const MAX_OVERLAYS: usize = 16;

#[derive(Clone, Debug, PartialEq)]
pub struct PickerItem {
    pub label: String,
    pub detail: Option<String>,
    pub value: serde_json::Value,
    pub icon: Option<String>,
    /// Shown at the right edge, dim: the keys that do what the item does.
    pub hint: Option<String>,
    /// A heading over the run of items that share it. Shown while the query
    /// is empty, when the list is in the order it was given.
    pub section: Option<String>,
    /// A highlight group the label draws in, so a list can show each row as
    /// it paints (the `/highlight` picker). None draws the picker's own
    /// style.
    pub style: Option<String>,
    /// The columns of a columned row, in order. None draws the label (and
    /// its detail) as the single-line row the picker always drew.
    pub columns: Option<Vec<PickerColumn>>,
}

/// The most one load of items may spend in the `picker.row` hook, all rows
/// together.
pub const PICKER_ROW_LOAD_BUDGET: std::time::Duration = std::time::Duration::from_millis(250);

/// What the `picker.row` hook answered for one item.
#[derive(Clone, Debug)]
pub enum RowAnswer {
    /// Nothing, or a raise: the item's own columns stand.
    Keep,
    /// Columns (`Some`), or `false` (`None`).
    Columns(Option<Vec<PickerColumn>>),
}

/// A picker's answers of the `picker.row` hook, by item identity, so a query
/// picker asks once per item and not once per keystroke.
#[derive(Debug, Default)]
pub struct RowCache {
    pub generation: u64,
    pub answers: std::collections::HashMap<String, RowAnswer>,
}

/// One column of a picker row.
#[derive(Clone, Debug, PartialEq)]
pub struct PickerColumn {
    pub text: String,
    /// A highlight group the column draws in, over the row's own style.
    pub style: Option<String>,
    /// The column's own width in cells. The last column without one takes
    /// what is left.
    pub width: Option<u16>,
    pub align: PickerAlign,
}

/// How a column's text sits in its width.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PickerAlign {
    #[default]
    Left,
    Right,
    Center,
}

impl PickerAlign {
    fn parse(word: &str) -> Result<Self, String> {
        match word {
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "center" => Ok(Self::Center),
            other => Err(format!(
                "align must be left, right or center, got {other:?}"
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Center => "center",
        }
    }
}

#[derive(Clone, Debug)]
pub enum PickerItems {
    Fixed(Vec<PickerItem>),
    /// A function of the query, by callback id.
    Query(String),
}

#[derive(Clone, Debug)]
pub struct PickerSpec {
    pub id: String,
    pub title: String,
    pub items: PickerItems,
    pub on_select: String,
    /// Runs for the highlighted entry when Tab is pressed: a second action.
    pub on_tab: Option<String>,
    pub on_cancel: Option<String>,
    pub preview: Option<String>,
    /// Runs when the highlighted entry changes, after a short pause.
    pub on_highlight: Option<String>,
    /// Runs once per change of the query, with no pause: a fixed-list
    /// picker whose extra entries depend on the words typed asks for them
    /// here and answers with `rb.ui.picker.refresh`. The filtering itself
    /// stays native.
    pub on_query: Option<String>,
    pub placement: PickerPlacement,
    /// Cuts the box to at most this many rows.
    pub max_height: Option<u16>,
    /// The entry of a fixed list the highlight starts on, counted from 0.
    pub selected: Option<usize>,
    pub multi: bool,
    pub initial_query: String,
    /// Whether a paste lands in the query. A picker that must never hold
    /// pasted text (the provider picker, where a pasted key could show) sets
    /// it false and the paste is dropped.
    pub paste: bool,
    /// Backspace on an empty query cancels the picker (on_cancel's
    /// `ctx.reason` is `"backspace"`) instead of doing nothing: the file
    /// picker takes the `@` it was opened by back out of the input.
    pub cancel_on_empty_backspace: bool,
    pub fuzzy: bool,
    /// `match = "words"`: the query is split on whitespace and every word
    /// must be a case-insensitive substring of the label and detail, in
    /// any order.
    pub words: bool,
    /// Who paints the picker: its own box, or the `picker_query` and
    /// `picker_list` render nodes of the window that shows them.
    pub render: PickerRender,
    pub presentation: Option<PickerPresentation>,
    /// Keys the picker itself takes, in keymap notation (`<C-t>`), by
    /// callback id. They run instead of typing the key into the query, so a
    /// hosted picker can offer a key of its own while it holds the keyboard.
    pub keys: std::collections::BTreeMap<String, String>,
    /// The plugin, user or project that opened it, as `Owner::key` says.
    pub owner: String,
}

/// Who paints a picker.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PickerRender {
    /// The picker's own centered box.
    #[default]
    Native,
    /// No box of its own: render nodes paint its query line, list and
    /// preview inside a `rb.ui.win` window, and the picker takes its keys
    /// while that window has focus.
    Nodes,
}

/// Where a picker's box sits on the screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PickerPlacement {
    #[default]
    Center,
    /// Against the top edge, so the input and the status line stay in view.
    Top,
    /// Against the bottom edge.
    Bottom,
}

/// Presentation only: never changes a picker's items or selection.
#[derive(Clone, Debug)]
pub struct PickerPresentation {
    pub border: String,
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub top: Option<u16>,
    pub margin: u16,
    pub dim_backdrop: bool,
    pub padding: u16,
    pub title: String,
    pub query_prefix: Option<String>,
    pub query_border: String,
    pub show_help: bool,
    pub show_icons: bool,
    pub show_details: bool,
    pub styles: std::collections::BTreeMap<String, String>,
}

impl Default for PickerPresentation {
    fn default() -> Self {
        Self {
            border: "rounded".into(),
            width: None,
            height: None,
            top: None,
            margin: 0,
            dim_backdrop: false,
            padding: 1,
            title: "border".into(),
            query_prefix: None,
            query_border: "native".into(),
            show_help: true,
            show_icons: true,
            show_details: true,
            styles: Default::default(),
        }
    }
}

impl PickerPresentation {
    fn patch(&mut self, table: &Table) -> mlua::Result<()> {
        let who = "picker presentation";
        spec::only_keys(
            table,
            who,
            &[
                "border",
                "padding",
                "title",
                "styles",
                "query_prefix",
                "query_border",
                "show_help",
                "show_icons",
                "show_details",
                "width",
                "height",
                "top",
                "margin",
                "dim_backdrop",
            ],
        )?;
        for (key, target, min, max) in [
            ("width", &mut self.width, 1, 512),
            ("height", &mut self.height, 1, 512),
            ("top", &mut self.top, 0, 100),
        ] {
            if let Some(value) = spec::integer(table, who, key)? {
                if !(min..=max).contains(&value) {
                    return Err(spec::error(who, format!("{key} must be {min}..{max}")));
                }
                *target = Some(value as u16);
            }
        }
        if let Some(value) = spec::integer(table, who, "margin")? {
            if !(0..=16).contains(&value) {
                return Err(spec::error(who, "margin must be 0..16"));
            }
            self.margin = value as u16;
        }
        if let Some(value) = spec::boolean(table, who, "dim_backdrop")? {
            self.dim_backdrop = value;
        }
        if let Some(border) = spec::string(table, who, "query_border")? {
            if !["native", "none"].contains(&border.as_str()) {
                return Err(spec::error(who, "query_border must be native or none"));
            }
            self.query_border = border;
        }
        if let Some(prefix) = spec::string(table, who, "query_prefix")? {
            if prefix.len() > 32 || prefix.chars().any(char::is_control) {
                return Err(spec::error(
                    who,
                    "query_prefix must be at most 32 bytes without controls",
                ));
            }
            self.query_prefix = Some(prefix);
        }
        if let Some(value) = spec::boolean(table, who, "show_help")? {
            self.show_help = value;
        }
        if let Some(value) = spec::boolean(table, who, "show_icons")? {
            self.show_icons = value;
        }
        if let Some(value) = spec::boolean(table, who, "show_details")? {
            self.show_details = value;
        }
        if let Some(border) = spec::string(table, who, "border")? {
            if !["rounded", "plain", "double", "none"].contains(&border.as_str()) {
                return Err(spec::error(
                    who,
                    "border must be rounded, plain, double or none",
                ));
            }
            self.border = border;
        }
        if let Some(title) = spec::string(table, who, "title")? {
            if !["border", "row", "hidden"].contains(&title.as_str()) {
                return Err(spec::error(who, "title must be border, row or hidden"));
            }
            self.title = title;
        }
        if let Some(padding) = spec::integer(table, who, "padding")? {
            if !(0..=8).contains(&padding) {
                return Err(spec::error(who, "padding must be 0..8"));
            }
            self.padding = padding as u16;
        }
        if let Some(styles) = spec::table(table, who, "styles")? {
            spec::only_keys(
                &styles,
                who,
                &[
                    "border",
                    "title",
                    "item",
                    "dim",
                    "selected",
                    "matched",
                    "background",
                    "query",
                    "prompt",
                    "section",
                    "hint",
                    "current",
                ],
            )?;
            for entry in styles.pairs::<String, String>() {
                let (key, value) = entry?;
                if value.is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
                    return Err(spec::error(
                        who,
                        "styles must name theme styles (1..128 bytes)",
                    ));
                }
                self.styles.insert(key, value);
            }
        }
        Ok(())
    }
}

impl UiLuaHost {
    pub fn picker_presentation(&self) -> PickerPresentation {
        self.lua
            .app_data_ref::<PickerPresentation>()
            .map(|p| p.clone())
            .unwrap_or_default()
    }
}

/// Who is opening an overlay, as the diagnostics name them.
fn opener(lua: &Lua) -> String {
    rb_lua::attribution::effective(lua).owner.key()
}

fn callback_id(id: &str, name: &str) -> String {
    format!("overlay.{id}.{name}")
}

/// One entry of a picker, from the table a plugin wrote.
fn item_from_lua(value: Value, who: &str, at: usize) -> mlua::Result<PickerItem> {
    let Value::Table(item) = value else {
        return Err(spec::error(
            who,
            format!("item {at} must be a table, got {}", spec::describe(&value)),
        ));
    };
    let who_item = format!("{who}: item {at}");
    spec::only_keys(
        &item,
        &who_item,
        &[
            "label", "detail", "value", "icon", "hint", "section", "style", "columns",
        ],
    )?;
    let label = spec::string(&item, &who_item, "label")?
        .ok_or_else(|| spec::error(&who_item, "field 'label' is required"))?;
    let json = match item.get::<Value>("value")? {
        Value::Nil => serde_json::Value::Null,
        other => rb_lua::json::from_lua(&other)
            .map_err(|e| spec::error(&who_item, format!("field 'value': {e}")))?,
    };
    let style = spec::string(&item, &who_item, "style")?;
    if let Some(style) = &style
        && (style.is_empty() || style.len() > 128 || style.contains(char::is_control))
    {
        return Err(spec::error(
            &who_item,
            "field 'style' must name a highlight group (1..128 bytes)".to_string(),
        ));
    }
    let columns = item
        .get::<Option<Table>>("columns")?
        .map(|list| columns_from_lua(list, &who_item))
        .transpose()?;
    Ok(PickerItem {
        label,
        detail: spec::string(&item, &who_item, "detail")?,
        value: json,
        icon: spec::string(&item, &who_item, "icon")?,
        hint: spec::string(&item, &who_item, "hint")?,
        section: spec::string(&item, &who_item, "section")?,
        style,
        columns,
    })
}

/// The most columns a row holds. More than a handful cannot fit a line.
const MAX_COLUMNS: usize = 8;

/// The `columns` list of an item, read strictly like the item itself.
fn columns_from_lua(list: Table, who_item: &str) -> mlua::Result<Vec<PickerColumn>> {
    let who = format!("{who_item}: columns");
    let mut out = Vec::new();
    for (i, entry) in list.sequence_values::<Table>().enumerate() {
        if out.len() >= MAX_COLUMNS {
            return Err(spec::error(
                &who,
                format!("more than {MAX_COLUMNS} columns"),
            ));
        }
        let column = entry
            .map_err(|e| spec::error(&who, format!("column {} must be a table: {e}", i + 1)))?;
        let who_col = format!("{who}[{}]", i + 1);
        spec::only_keys(&column, &who_col, &["text", "style", "width", "align"])?;
        let text = spec::string(&column, &who_col, "text")?
            .ok_or_else(|| spec::error(&who_col, "field 'text' is required"))?;
        if text.contains('\n') {
            return Err(spec::error(&who_col, "field 'text' is one line"));
        }
        let style = spec::string(&column, &who_col, "style")?;
        if let Some(style) = &style
            && (style.is_empty() || style.len() > 128 || style.contains(char::is_control))
        {
            return Err(spec::error(
                &who_col,
                "field 'style' must name a highlight group (1..128 bytes)".to_string(),
            ));
        }
        let width = match spec::integer(&column, &who_col, "width")? {
            None => None,
            Some(cells) if (1..=64).contains(&cells) => Some(cells as u16),
            Some(_) => return Err(spec::error(&who_col, "field 'width' must be 1..64 cells")),
        };
        let align = match spec::string(&column, &who_col, "align")?.as_deref() {
            None => PickerAlign::Left,
            Some(word) => PickerAlign::parse(word).map_err(|e| spec::error(&who_col, e))?,
        };
        out.push(PickerColumn {
            text,
            style,
            width,
            align,
        });
    }
    Ok(out)
}

/// The entries a list or a function returned.
pub(in crate::lua) fn items_from_lua(value: Value, who: &str) -> mlua::Result<Vec<PickerItem>> {
    let list = match value {
        Value::Table(list) => list,
        Value::Nil => return Ok(Vec::new()),
        other => {
            return Err(spec::error(
                who,
                format!("items must be a list, got {}", spec::describe(&other)),
            ));
        }
    };
    let mut items = Vec::new();
    for (i, entry) in list.sequence_values::<Value>().enumerate() {
        if items.len() >= MAX_PICKER_ITEMS {
            return Err(spec::error(
                who,
                format!("more than {MAX_PICKER_ITEMS} items"),
            ));
        }
        items.push(item_from_lua(entry?, who, i + 1)?);
    }
    Ok(items)
}

fn picker_from_lua(
    lua: &Lua,
    registries: &UiRegistries,
    id: String,
    table: &Table,
) -> mlua::Result<PickerSpec> {
    let who = "rb.ui.picker.open";
    spec::only_keys(
        table,
        who,
        &[
            "id",
            "title",
            "items",
            "on_select",
            "on_tab",
            "on_cancel",
            "preview",
            "on_highlight",
            "on_query",
            "cancel_on_empty_backspace",
            "placement",
            "max_height",
            "selected",
            "multi",
            "initial_query",
            "paste",
            "fuzzy",
            "match",
            "render",
            "presentation",
            "keys",
        ],
    )?;
    let title = spec::string(table, who, "title")?
        .ok_or_else(|| spec::error(who, "field 'title' is required"))?;
    let on_select = spec::function(table, who, "on_select")?
        .ok_or_else(|| spec::error(who, "field 'on_select' is required"))?;
    let register = |name: &str, f: mlua::Function| -> mlua::Result<String> {
        let cb = callback_id(&id, name);
        registries
            .callbacks
            .lock()
            .map_err(lock_err)?
            .register(lua, cb.clone(), f)?;
        Ok(cb)
    };
    let items = match table.get::<Value>("items")? {
        Value::Nil => return Err(spec::error(who, "field 'items' is required")),
        Value::Function(f) => PickerItems::Query(register("items", f)?),
        other => PickerItems::Fixed(items_from_lua(other, who)?),
    };
    let on_select = register("on_select", on_select)?;
    let on_tab = spec::function(table, who, "on_tab")?
        .map(|f| register("on_tab", f))
        .transpose()?;
    let on_cancel = spec::function(table, who, "on_cancel")?
        .map(|f| register("on_cancel", f))
        .transpose()?;
    let preview = spec::function(table, who, "preview")?
        .map(|f| register("preview", f))
        .transpose()?;
    let on_highlight = spec::function(table, who, "on_highlight")?
        .map(|f| register("on_highlight", f))
        .transpose()?;
    let on_query = spec::function(table, who, "on_query")?
        .map(|f| register("on_query", f))
        .transpose()?;
    // Keys the picker takes itself, in Lua key notation. Stored by the
    // notation of the parsed chord, so what a key press resolves to finds
    // what the plugin wrote whatever case it used.
    let mut keys = std::collections::BTreeMap::new();
    if let Some(key_table) = spec::table(table, who, "keys")? {
        // The picker keeps these for choosing and editing the query; a
        // binding on one would never run. Written as `notation` spells them.
        const KEPT: &[&str] = &[
            "<Esc>",
            "<Enter>",
            "<Tab>",
            "<Up>",
            "<Down>",
            "<PageUp>",
            "<PageDown>",
            "<Home>",
            "<End>",
            "<Backspace>",
            "<C-c>",
            "<C-p>",
            "<C-k>",
            "<C-n>",
            "<C-j>",
            "<C-u>",
            "<C-w>",
        ];
        for pair in key_table.pairs::<String, mlua::Value>() {
            let (name, value) = pair?;
            let sequence = parse_lua_key(&name)
                .map_err(|e| spec::error(who, format!("keys['{name}']: {e}")))?;
            // One key at a time: the picker has no pending sequence.
            if sequence.0.len() != 1 {
                return Err(spec::error(
                    who,
                    format!("keys['{name}']: a picker key is one chord, not a sequence"),
                ));
            }
            let chord = &sequence.0[0];
            let f = match value {
                Value::Function(f) => f,
                other => {
                    return Err(spec::error(
                        who,
                        format!(
                            "keys['{name}'] must be a function, got {}",
                            spec::describe(&other)
                        ),
                    ));
                }
            };
            let notation = chord.notation();
            if KEPT.contains(&notation.as_str()) {
                return Err(spec::error(
                    who,
                    format!("keys['{name}']: the picker keeps '{notation}' for itself"),
                ));
            }
            let cb = register(&format!("key.{notation}"), f)?;
            keys.insert(notation, cb);
        }
    }
    let placement = match spec::string(table, who, "placement")?.as_deref() {
        None | Some("center") => PickerPlacement::Center,
        Some("top") => PickerPlacement::Top,
        Some("bottom") => PickerPlacement::Bottom,
        Some(_) => {
            return Err(spec::error(who, "placement must be center, top or bottom"));
        }
    };
    let max_height = match spec::integer(table, who, "max_height")? {
        None => None,
        Some(rows) if (5..=64).contains(&rows) => Some(rows as u16),
        Some(_) => return Err(spec::error(who, "max_height must be 5..64")),
    };
    let selected = match spec::integer(table, who, "selected")? {
        None => None,
        Some(n) if n >= 1 => Some(n as usize - 1),
        Some(_) => return Err(spec::error(who, "selected counts from 1")),
    };
    let render = match spec::string(table, who, "render")?.as_deref() {
        None | Some("native") => PickerRender::Native,
        Some("nodes") => PickerRender::Nodes,
        Some(_) => return Err(spec::error(who, "render must be native or nodes")),
    };
    let fuzzy = spec::boolean(table, who, "fuzzy")?;
    let words = match spec::string(table, who, "match")?.as_deref() {
        None | Some("fuzzy") => false,
        Some("words") => true,
        Some(other) => {
            return Err(spec::error(
                who,
                format!("field 'match' must be \"fuzzy\" or \"words\", not \"{other}\""),
            ));
        }
    };
    if words && fuzzy == Some(false) {
        return Err(spec::error(
            who,
            "fields 'match' and 'fuzzy = false' cannot be used together",
        ));
    }
    Ok(PickerSpec {
        title,
        items,
        on_select,
        on_tab,
        on_cancel,
        preview,
        on_highlight,
        on_query,
        placement,
        max_height,
        selected,
        multi: spec::boolean(table, who, "multi")?.unwrap_or(false),
        initial_query: spec::string(table, who, "initial_query")?.unwrap_or_default(),
        paste: spec::boolean(table, who, "paste")?.unwrap_or(true),
        cancel_on_empty_backspace: spec::boolean(table, who, "cancel_on_empty_backspace")?
            .unwrap_or(false),
        fuzzy: fuzzy.unwrap_or(true),
        words,
        render,
        presentation: spec::table(table, who, "presentation")?
            .map(|t| {
                let mut p = lua
                    .app_data_ref::<PickerPresentation>()
                    .map(|p| p.clone())
                    .unwrap_or_default();
                p.patch(&t)?;
                Ok::<_, mlua::Error>(p)
            })
            .transpose()?,
        owner: opener(lua),
        id,
        keys,
    })
}

pub(in crate::lua) fn register(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let picker = lua.create_table()?;
    bind(
        lua,
        &picker,
        ui_doc(
            "rb.ui.picker.configure",
            "fun(presentation: table)",
            "Set shared native and plugin picker presentation. Replaces the previous policy; {} restores defaults. Fields: width/height (optional cells 1..512), top (optional terminal-height percentage 0..100, default centered), margin (0..16 edge cells), dim_backdrop (boolean); all geometry clamps to the terminal. border (rounded/plain/double/none), padding (0..8 columns), title (border/row/hidden), query_prefix (at most 32 bytes, no controls; the default comes from rb.opt.ui.picker.prompt), query_border (native/none, default native; none removes the model query box and uses one row; other queries keep their native unboxed layout), show_help/show_icons/show_details (booleans, default true), styles (theme style names for border/title/item/dim/selected/matched/background/query/prompt/section/hint/current; query styles the full query row, or provider API-key prompt). Auxiliary details and icons may be hidden; provider authentication status and confirmation prompts remain visible. picker.open accepts a presentation override merged with the policy at opening. Filtering and selection stay native.",
        ),
        |lua, table: Table| {
            let mut policy = PickerPresentation::default();
            policy.patch(&table)?;
            lua.set_app_data(policy);
            Ok(())
        },
    )?;
    let regs = registries.clone();
    bind(
        lua,
        &picker,
        ui_doc(
            "rb.ui.picker.open",
            "fun(spec: { title: string, items: { label: string, detail: string?, value: any, icon: string?, hint: string?, section: string?, style: string? }[]|fun(query: string): table[], on_select: fun(item: table, ctx: table), on_tab: fun(item: table, ctx: table)?, on_cancel: fun(ctx: table)?, preview: fun(item: table): table, multi: boolean?, initial_query: string?, paste: boolean?, fuzzy: boolean?, match: \"fuzzy\"|\"words\"?, render: \"native\"|\"nodes\"?, presentation: table?, keys: table<string, fun(ctx: table)>? }): string",
            "Open a list the user filters by typing, and return its id. `items` is a list of `{ label, detail?, value?, icon?, hint?, section?, style? }` (`hint` is dim text at the right edge, such as a key; `section` heads the run of items that share it while the query is empty; `style` names a highlight group the label draws in, so a list can show each row as it paints) or a function of the query, run when the query changes. `on_select` gets the chosen item, or the list of marked ones when `multi` is set; it may return a command result (such as `ctx.ipc.request(...)` captured from a slash command) to run when the item is selected. `on_tab`, when given, runs in place of `on_select` when Tab is pressed on an entry: a second action. `preview` returns a node for the highlighted item. `fuzzy = false` filters by substring. `match = \"words\"` splits the query on whitespace and keeps an item when every word is a case-insensitive substring of its label and detail, in any order (cannot be combined with `fuzzy = false`). `render = \"nodes\"` (default `\"native\"`) draws no box of its own: the picker_query, picker_list and picker_preview render nodes paint it inside a `rb.ui.win` window, and while that window has focus the picker takes every key; closing the window cancels the picker. `keys` maps one key, in Lua key notation such as `<C-t>` or `<F2>`, to a function of the picker's ctx that runs instead of typing the key into the query: the way a hosted picker offers a key of its own while it holds the keyboard. The ctx also holds `item`, the entry the highlight rests on when the list shows one. A key the picker takes itself (enter, the arrows, ctrl-p and its kin) cannot be bound. The matching, the query and the selection stay native either way.",
        ),
        move |lua, table: Table| {
            let id = caller_picker_id(&regs, &table)?;
            let spec = match picker_from_lua(lua, &regs, id.clone(), &table) {
                Ok(spec) => spec,
                Err(e) => {
                    forget_callbacks(&regs, &id);
                    return Err(e);
                }
            };
            regs.effects.push(UiEffect::OpenPicker(Box::new(spec)));
            Ok(id)
        },
    )?;
    let effects = registries.effects.clone();
    bind(
        lua,
        &picker,
        ui_doc(
            "rb.ui.picker.close",
            "fun(id: string?)",
            "Close a picker by id, or the open one. `on_cancel` does not run.",
        ),
        move |_, id: Option<String>| {
            effects.push(UiEffect::ClosePicker { id });
            Ok(())
        },
    )?;
    let regs = registries.clone();
    bind(
        lua,
        &picker,
        ui_doc(
            "rb.ui.picker.refresh",
            "fun(id: string, items: { label: string, detail: string?, value: any, icon: string?, hint: string?, section: string?, style: string? }[], opts: { selected: integer?, group: string? }?)",
            "Replace the items of an open fixed-list picker without closing it: the query stays, and the highlight stays on the entry whose `value` is unchanged (JSON equality) or clamps. `opts.selected`, counted from 1, moves it where the caller says. The items are checked the way `rb.ui.picker.open` checks them. A closed id and a picker whose `items` is a function of the query are refused. `opts.group` replaces one named group of the list instead of all of it: the picker holds the groups in order — the list it opened with first, then each named group as it was first set — and the whole list is their join, so a picker whose extra entries depend on the query (the `@` picker's script entries) rebuilds only those and leaves the fixed part it opened with alone. A refresh without `group` replaces the whole list and dissolves the groups.",
        ),
        move |_, (id, items, opts): (String, Value, Option<Table>)| {
            let who = "rb.ui.picker.refresh";
            let mut selected = None;
            let mut group = None;
            if let Some(opts) = &opts {
                spec::only_keys(opts, who, &["selected", "group"])?;
                selected = match spec::integer(opts, who, "selected")? {
                    None => None,
                    Some(n) if n >= 1 => Some(n as usize - 1),
                    Some(_) => return Err(spec::error(who, "selected counts from 1")),
                };
                if let Some(name) = spec::string(opts, who, "group")? {
                    if !is_picker_word(&name) {
                        return Err(spec::error(
                            who,
                            "field 'group' is a name of lowercase words, digits and dashes",
                        ));
                    }
                    group = Some(name);
                }
            }
            let callbacks = regs.callbacks.lock().map_err(lock_err)?;
            let open = callbacks
                .ids()
                .any(|name| name.starts_with(&format!("overlay.{id}.")));
            if !open {
                return Err(spec::error(
                    who,
                    format!("no picker with id {id:?} is open"),
                ));
            }
            if callbacks
                .ids()
                .any(|name| name == format!("overlay.{id}.items"))
            {
                return Err(spec::error(
                    who,
                    format!(
                        "picker {id:?} builds its items from the query; refresh its source instead"
                    ),
                ));
            }
            drop(callbacks);
            let items = items_from_lua(items, who)?;
            regs.effects.push(UiEffect::RefreshPicker {
                id,
                items,
                selected,
                group,
            });
            Ok(())
        },
    )?;
    let regs = registries.clone();
    let pickers = lua.create_table()?;
    bind(
        lua,
        &pickers,
        ui_doc(
            "rb.ui.pickers.open",
            "fun(id: \"file\"|\"model\"|\"provider\"|\"session\", opts: table?)",
            "Open one of the UI's built-in pickers — the ones `/model`, `/providers` and `/resume` and the `@` file mention open — through the surface machinery. A replacement of `picker.<id>` takes it over: `rb.ui.replace(\"picker.model\", function(opts) ... end)` opens the replacement's own picker, and one that answers `false` opens nothing, leaving a notice that names the picker and the file the replacement came from. A `picker.<id>.open` hook runs after the replacement and may rewrite `opts` through `ctx.default`; the shipped opener is the built-in under the hooks. `opts` reaches the replacement untouched. The `@` picker's `opts.paths` is the tree walk the host did before the chain.",
        ),
        move |lua, (id, opts): (String, Option<Table>)| {
            let opts = match opts {
                Some(table) => table,
                None => lua.create_table()?,
            };
            open_builtin_picker(lua, &regs, &id, opts)?;
            Ok(())
        },
    )?;
    ui.set("picker", picker)?;
    ui.set("pickers", pickers)
}

/// Drop the functions of overlay `id`.
fn forget_callbacks(registries: &UiRegistries, id: &str) {
    if let Ok(mut table) = registries.callbacks.lock() {
        let prefix = format!("overlay.{id}.");
        let gone: Vec<String> = table
            .ids()
            .filter(|name| name.starts_with(&prefix))
            .map(str::to_string)
            .collect();
        for name in gone {
            table.remove(&name);
        }
    }
}

/// A name of lowercase words, digits and dashes, at most 64 bytes: what a
/// picker's `id` and an item group's name are made of.
fn is_picker_word(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// The id a picker opens under: the one its spec names, or the next
/// generated `picker-<n>`. A named id keeps its meaning across openings (a
/// `picker.row` hook keys on it), so it must be a word that cannot meet a
/// generated one and that no open overlay holds.
fn caller_picker_id(registries: &UiRegistries, table: &Table) -> mlua::Result<String> {
    let Some(id) = spec::string(table, "rb.ui.picker.open", "id")? else {
        return Ok(format!("picker-{}", registries.effects.next_id()));
    };
    let valid = is_picker_word(&id) && !id.starts_with("picker-");
    if !valid {
        return Err(spec::error(
            "rb.ui.picker.open",
            "field 'id' is a name of lowercase words, digits and dashes (not \"picker-…\")",
        ));
    }
    let parked = registries
        .callbacks
        .lock()
        .map_err(lock_err)?
        .ids()
        .any(|name| name.starts_with(&format!("overlay.{id}.")));
    if parked {
        return Err(spec::error(
            "rb.ui.picker.open",
            format!("a picker with id {id:?} is open"),
        ));
    }
    Ok(id)
}

/// The built-in pickers `rb.ui.pickers.open` names. Each has a replace
/// surface `picker.<id>` (defined by the UI's `rb.ui.pickers` module) whose
/// `open` hook opens it: the built-in, or a replacement's own picker.
pub const BUILTIN_PICKER_IDS: &[&str] = &["file", "model", "provider", "session"];

/// Open the built-in picker `id` through the surface machinery. `opts` is
/// what the caller handed over: the replacement of `picker.<id>` sees it as
/// its vm, and each built-in builds its own contents. A surface the UI
/// never defined — its module was replaced, or the host runs without the
/// bundle — reports one notice naming the picker and opens nothing: the
/// built-ins are Lua, and nothing native sits under them.
pub(in crate::lua) fn open_builtin_picker(
    lua: &Lua,
    registries: &UiRegistries,
    id: &str,
    opts: Table,
) -> mlua::Result<()> {
    if !BUILTIN_PICKER_IDS.contains(&id) {
        return Err(mlua::Error::RuntimeError(format!(
            "rb.ui.pickers.open: unknown picker {id:?}; the built-ins are {}",
            BUILTIN_PICKER_IDS.join(", ")
        )));
    }
    let hooked = registries
        .surfaces
        .lock()
        .map_err(lock_err)?
        .hook_decl(&format!("picker.{id}.open"))
        .is_some();
    if !hooked {
        registries
            .effects
            .push(UiEffect::Notify(no_picker_notice(id)));
        return Ok(());
    }
    // The bottom of the chain: the shipped opener, the `rb.ui.pickers.shipped` module's `[id]`.
    // It is the chain's built-in, not a replacement, so a user's or plugin's
    // replacement runs above the `picker.<id>.open` hooks and the hooks run
    // above it. An opener that fails, or answers nothing, leaves one notice
    // and opens nothing, so a broken takeover never leaves the user with a
    // picker that does nothing.
    let effects = registries.effects.clone();
    let own = id.to_string();
    let builtin = lua.create_function(move |lua, (vm, ctx): (Value, Value)| {
        let shipped = lua
            .globals()
            .get::<mlua::Function>("require")
            .ok()
            .and_then(|require| require.call::<Table>("rb.ui.pickers.shipped").ok())
            .and_then(|table| table.get::<mlua::Function>(own.as_str()).ok());
        let Some(shipped) = shipped else {
            effects.push(UiEffect::Notify(no_picker_notice(&own)));
            return Ok(());
        };
        match shipped.call::<Value>((vm, ctx)) {
            Ok(Value::Nil | Value::Boolean(false)) => {
                effects.push(UiEffect::Notify(no_picker_notice(&own)));
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(error) => {
                effects.push(UiEffect::Notify(no_picker_notice(&own)));
                Err(error)
            }
        }
    })?;
    // The file picker's mention needs its `@`: the key that opens it types
    // one, a caller of `rb.ui.pickers.open` did not. A caller that names
    // its own `trigger` owns the input state, and no byte is typed for it.
    // Either way the `input` opts come from the input mirror, the freshest
    // there is — never from a copy the runtime published per keystroke.
    if id == "file" {
        let mut mirror = registries.input.lock().map_err(lock_err)?;
        let mut at = mirror.cursor.min(mirror.text.len());
        while at > 0 && !mirror.text.is_char_boundary(at) {
            at -= 1;
        }
        let names_trigger = opts.contains_key("trigger")?;
        if !names_trigger
            && !mirror
                .text
                .get(..at)
                .is_some_and(|before| before.ends_with('@'))
        {
            mirror.text.insert(at, '@');
            mirror.cursor = at + 1;
            mirror.selection = None;
            registries
                .effects
                .push(UiEffect::InputInsert("@".to_string()));
        }
        let (text, cursor) = (mirror.text.clone(), mirror.cursor);
        drop(mirror);
        if !names_trigger {
            opts.set("trigger", cursor.saturating_sub(1))?;
        }
        if !opts.contains_key("input")? {
            let input = lua.create_table()?;
            input.set("text", text)?;
            input.set("cursor", cursor)?;
            opts.set("input", input)?;
        }
    }
    // Fill the context the runtime keeps, before the chain runs: the
    // session on screen and the picker's own fields. A key the caller
    // passed wins over the filled one, so a caller (or a test) names its
    // own session or list.
    fill_picker_opts(lua, registries, id, &opts)?;
    // The file picker's tree walk runs here, in Rust, before the chain: the
    // Lua deadline never pays for it. A caller's own `paths` wins, and an
    // opener reached without them walks the tree itself.
    if id == "file" && !opts.contains_key("paths")? {
        let root = opts
            .get::<Option<String>>("working_dir")?
            .unwrap_or_default();
        if !root.is_empty() {
            let paths = crate::file_picker::scan_files(std::path::Path::new(&root));
            opts.set("paths", lua.create_sequence_from(paths)?)?;
        }
    }
    let width = registries.windows.lock().map_err(lock_err)?.screen.0;
    let answered = crate::surface::call_hook(
        lua,
        registries,
        &format!("picker.{id}.open"),
        id,
        Value::Table(opts),
        Some(builtin),
        width,
    );
    // A replacement that answers `false` declines to open, and stops the
    // chain: nothing opens, which is its right — but silently is not, so one
    // notice names the picker and the file the replacement came from.
    if matches!(&answered, Ok(Value::Boolean(false))) {
        let from = registries
            .surfaces
            .lock()
            .map_err(lock_err)?
            .replacement(&format!("picker.{id}"))
            .map_or_else(|| "an unknown file".to_string(), |held| held.source.clone());
        registries
            .effects
            .push(UiEffect::Notify(declined_notice(id, &from)));
    }
    answered.map(|_| ())
}

/// The one notice a picker that never opened leaves: the bottom of its
/// chain of openers.
fn no_picker_notice(id: &str) -> crate::lua::Toast {
    crate::lua::Toast {
        text: format!("the {id} picker has no opener: nothing opened"),
        level: crate::lua::ToastLevel::Warn,
        timeout_ms: crate::lua::DEFAULT_TOAST_MS,
        desktop: false,
        source: "ui.hook".to_string(),
    }
}

/// The one notice a replacement's `false` leaves: it declined to open, and
/// the file it came from says whose choice that was.
fn declined_notice(id: &str, source: &str) -> crate::lua::Toast {
    crate::lua::Toast {
        text: format!("the {id} picker opened nothing: its replacement in {source} returned false"),
        level: crate::lua::ToastLevel::Warn,
        timeout_ms: crate::lua::DEFAULT_TOAST_MS,
        desktop: false,
        source: "ui.hook".to_string(),
    }
}

/// Fill an `opts` table of `rb.ui.pickers.open` from
/// [`UiRegistries::picker_ctx`]: the top-level `session_id` and
/// `working_dir`, and the fields of the picker's own part under its id.
/// Only absent keys are filled.
fn fill_picker_opts(
    lua: &Lua,
    registries: &UiRegistries,
    id: &str,
    opts: &Table,
) -> mlua::Result<()> {
    let fill = |key: &str, value: &serde_json::Value| -> mlua::Result<()> {
        if !opts.contains_key(key)? {
            opts.set(key, crate::lua::json::json_to_lua_value(lua, value)?)?;
        }
        Ok(())
    };
    let guard = match registries.picker_ctx.lock() {
        Ok(ctx) => ctx,
        Err(_) => return Ok(()),
    };
    for (key, value) in [
        ("session_id", &guard.session_id),
        ("working_dir", &guard.working_dir),
    ] {
        if let Some(value) = value.as_deref().map(serde_json::Value::from) {
            fill(key, &value)?;
        }
    }
    if let Some(own) = guard.own(id).filter(|own| own.is_object()) {
        for (key, value) in own.as_object().expect("checked object") {
            fill(key, value)?;
        }
    }
    Ok(())
}

/// What the runtime calls into an overlay's functions with.
impl UiLuaHost {
    /// Forget the functions of a closed overlay.
    pub fn forget_overlay(&self, id: &str) {
        forget_callbacks(&self.registries, id);
    }

    /// Evaluate the function-valued `rb.opt.ui.picker` options the runtime
    /// paints (`prompt`, `prompts`, `scrollbar`, `columns`) for picker `id`,
    /// once, as it opens: each through `rb.ui.surface.opt`, with
    /// `{ id = id }` as the vm. A function answers for this picker (a
    /// prefix string, a boolean, a list of column names) or returns the same
    /// map the option takes. One that raises falls back to the default,
    /// reported by the hook wrapper; one that answers the wrong type falls
    /// back and raises one notice. The options only the Lua pickers read
    /// (`titles`, `hints`, `preset`, `text`, `glyphs`) are evaluated there,
    /// through the same `rb.ui.surface.opt`.
    pub fn resolve_picker_options(&self, id: &str) {
        let Some(live) = rb_lua::config::LiveOptions::of(&self.lua) else {
            return;
        };
        for key in ["prompt", "prompts", "scrollbar", "columns"] {
            let raw = live.option_key("ui.picker", key);
            if !raw.as_ref().is_some_and(rb_lua::config::is_function_marker) {
                continue;
            }
            let Ok(vm) = self.lua.create_table() else {
                return;
            };
            let _ = vm.set("id", id);
            let answer = crate::surface::surface_opt(
                &self.lua,
                &self.registries,
                "picker",
                key,
                Value::Table(vm),
            );
            let Ok(answer) = answer else { continue };
            let Ok(mut options) = self.registries.options.lock() else {
                return;
            };
            let picker = &mut options.picker;
            let fits = match (key, &answer) {
                (_, Value::Nil) => true,
                ("prompt", Value::String(s)) => {
                    let prompt: String = s.to_string_lossy().chars().take(8).collect();
                    if !prompt.is_empty() {
                        picker.prompt = prompt;
                    }
                    true
                }
                ("prompts", Value::String(s)) => {
                    let prompt: String = s.to_string_lossy().chars().take(8).collect();
                    if !prompt.is_empty() {
                        picker.prompts.insert(id.to_string(), prompt);
                    }
                    true
                }
                ("prompts", Value::Table(map)) => {
                    if let Ok(Some(s)) = map.get::<Option<String>>(id)
                        && !s.is_empty()
                    {
                        let prompt: String = s.chars().take(8).collect();
                        if !prompt.is_empty() {
                            picker.prompts.insert(id.to_string(), prompt);
                        }
                    }
                    true
                }
                ("scrollbar", Value::Boolean(b)) => {
                    picker.scrollbar = *b;
                    true
                }
                ("columns", Value::Table(list)) => {
                    let names = list
                        .clone()
                        .sequence_values::<String>()
                        .flatten()
                        .collect::<Vec<_>>();
                    if !names.is_empty() {
                        picker.columns.insert(id.to_string(), names);
                    } else if let Ok(Some(named)) = list.get::<Option<Vec<String>>>(id) {
                        picker.columns.insert(id.to_string(), named);
                    }
                    true
                }
                _ => false,
            };
            drop(options);
            if !fits {
                self.registries
                    .effects
                    .push(UiEffect::Notify(crate::lua::Toast {
                        text: format!(
                            "rb.opt.ui.picker.{key} returned a {} for picker {id}: the default stands",
                            answer.type_name()
                        ),
                        level: crate::lua::ToastLevel::Warn,
                        timeout_ms: crate::lua::DEFAULT_TOAST_MS,
                        desktop: false,
                        source: "ui.hook".to_string(),
                    }));
            }
        }
    }

    /// Open a built-in picker by id, from the runtime's own call sites (the
    /// `@` file mention). See [`open_builtin_picker`].
    pub fn open_builtin_picker(&self, id: &str) -> Result<()> {
        let opts = self.lua.create_table().map_err(lua_err)?;
        open_builtin_picker(&self.lua, &self.registries, id, opts).map_err(lua_err)
    }

    /// Run the `picker.row` hook over the items of picker `id`, once per
    /// item, when the items load. The item's own table is the vm and its
    /// `columns` the built-in answer: a hook that answers nothing leaves the
    /// row as it is, one that raises falls back to it, and `false` takes the
    /// columns off. Per load, never per keystroke: a query picker's items
    /// come back on every keystroke, so each item's answer is kept in
    /// `cache` by the item's identity and asked for once (the cache drops
    /// itself when the hooks change). One budget covers the whole load: past
    /// it the remaining rows draw built-in and one warning says so.
    pub fn decorate_picker_rows(&self, id: &str, items: &mut [PickerItem], cache: &mut RowCache) {
        let (hooked, generation) = match self.registries.surfaces.lock() {
            Ok(surfaces) => (
                surfaces.any_hooked("picker.row") || surfaces.replacement("picker").is_some(),
                surfaces.generation(),
            ),
            Err(_) => return,
        };
        if !hooked {
            return;
        }
        if cache.generation != generation {
            cache.answers.clear();
            cache.generation = generation;
        }
        // The built-in at the bottom of the chain: the item's own columns.
        let builtin = self.lua.create_function(|_, (vm, _ctx): (Value, Value)| {
            Ok(match vm {
                Value::Table(table) => table.get::<Value>("columns")?,
                _ => Value::Nil,
            })
        });
        let Ok(builtin) = builtin else {
            return;
        };
        let width = self
            .registries
            .windows
            .lock()
            .map_or(0, |windows| windows.screen.0);
        let start = Instant::now();
        let mut over_budget = false;
        for (at, item) in items.iter_mut().enumerate() {
            let identity = format!("{}\u{0}{}", item.label, item.value);
            if let Some(answer) = cache.answers.get(&identity) {
                match answer {
                    RowAnswer::Keep => {}
                    RowAnswer::Columns(columns) => item.columns = columns.clone(),
                }
                continue;
            }
            if start.elapsed() > PICKER_ROW_LOAD_BUDGET {
                over_budget = true;
                break;
            }
            let Ok(table) = self.item_table(item) else {
                continue;
            };
            let answer = crate::surface::call_hook(
                &self.lua,
                &self.registries,
                "picker.row",
                id,
                Value::Table(table),
                Some(builtin.clone()),
                width,
            );
            let decided = match answer {
                Ok(Value::Table(list)) => {
                    match columns_from_lua(list, &format!("picker {id} row {}", at + 1)) {
                        Ok(columns) => {
                            item.columns = Some(columns.clone());
                            RowAnswer::Columns(Some(columns))
                        }
                        Err(e) => {
                            tracing::debug!("picker.row of {id} row {}: {e}", at + 1);
                            RowAnswer::Keep
                        }
                    }
                }
                Ok(Value::Boolean(false)) => {
                    item.columns = None;
                    RowAnswer::Columns(None)
                }
                _ => RowAnswer::Keep,
            };
            cache.answers.insert(identity, decided);
        }
        if over_budget {
            self.registries
                .effects
                .push(UiEffect::Notify(crate::lua::Toast {
                    text: format!(
                        "picker.row for picker {id} took over {} ms in all: the rows left draw their built-in columns",
                        PICKER_ROW_LOAD_BUDGET.as_millis()
                    ),
                    level: crate::lua::ToastLevel::Warn,
                    timeout_ms: crate::lua::DEFAULT_TOAST_MS,
                    desktop: false,
                    source: "ui.hook".to_string(),
                }));
        }
    }

    fn overlay_function(&self, callback: &str) -> Result<mlua::Function> {
        let found = self
            .registries
            .callbacks
            .lock()
            .map_err(|e| anyhow!("callback table poisoned: {e}"))?
            .function(&self.lua, callback)
            .map_err(lua_err)?;
        found.ok_or_else(|| anyhow!("callback '{callback}' not found"))
    }

    /// The table a callback of overlay `id` gets: its id, a `close` function,
    /// and `extra`.
    fn overlay_ctx(
        &self,
        id: &str,
        session_id: Option<&str>,
        extra: &[(&str, serde_json::Value)],
    ) -> Result<Table> {
        let ctx = self.lua.create_table().map_err(lua_err)?;
        ctx.set("id", id).map_err(lua_err)?;
        ctx.set(
            "ipc",
            super::super::json::build_ipc_table(&self.lua).map_err(lua_err)?,
        )
        .map_err(lua_err)?;
        if let Some(session_id) = session_id {
            ctx.set("session_id", session_id).map_err(lua_err)?;
        }
        for (key, value) in extra {
            ctx.set(*key, json_to_lua_value(&self.lua, value).map_err(lua_err)?)
                .map_err(lua_err)?;
        }
        let effects = self.registries.effects.clone();
        let own = id.to_string();
        let close = self
            .lua
            .create_function(move |_, ()| {
                effects.push(UiEffect::ClosePicker {
                    id: Some(own.clone()),
                });
                Ok(())
            })
            .map_err(lua_err)?;
        ctx.set("close", close).map_err(lua_err)?;
        Ok(ctx)
    }

    fn within<T>(
        &self,
        what: &str,
        callback: &str,
        millis: u64,
        call: impl FnOnce() -> mlua::Result<T>,
    ) -> Result<T> {
        let deadline = Instant::now() + std::time::Duration::from_millis(millis);
        with_deadline(&self.lua, deadline, call).map_err(|e| anyhow!("{what} '{callback}': {e}"))
    }

    fn checked_node(&self, raw: Value, callback: &str) -> Result<RenderNode> {
        let node = render_node_from_lua_value(raw)?;
        let budget = RenderBudget {
            max_text_bytes: self.budget.max_render_bytes,
            ..Default::default()
        };
        validate_render_tree(&node, &budget).map_err(|e| anyhow!("'{callback}' output: {e}"))?;
        Ok(node)
    }

    /// Run a picker's `on_cancel`. What it returns is a command result, as
    /// for an `on_select`.
    pub fn call_overlay_callback(
        &self,
        id: &str,
        callback: &str,
        session_id: Option<&str>,
        extra: &[(&str, serde_json::Value)],
    ) -> Result<crate::lua::CommandResult> {
        let func = self.overlay_function(callback)?;
        let ctx = self.overlay_ctx(id, session_id, extra)?;
        let raw = self.within(
            "overlay callback",
            callback,
            self.budget.command_callback_ms,
            || func.call::<Value>(ctx),
        )?;
        super::super::render_node::command_result_from_lua_value(raw)
    }

    /// Run a key a picker claimed (its `keys`). The function gets the
    /// picker's ctx with the query and `item`, the entry the highlight rests
    /// on when the list shows one, so a key acts on what the user sees and
    /// not on what `on_highlight` last heard of.
    pub fn call_picker_key(
        &self,
        id: &str,
        callback: &str,
        session_id: Option<&str>,
        query: &str,
        item: Option<&PickerItem>,
    ) -> Result<crate::lua::CommandResult> {
        let func = self.overlay_function(callback)?;
        let ctx = self.overlay_ctx(
            id,
            session_id,
            &[("query", serde_json::Value::String(query.to_string()))],
        )?;
        if let Some(item) = item {
            ctx.set("item", self.item_table(item)?).map_err(lua_err)?;
        }
        let raw = self.within(
            "overlay callback",
            callback,
            self.budget.command_callback_ms,
            || func.call::<Value>(ctx),
        )?;
        super::super::render_node::command_result_from_lua_value(raw)
    }

    /// Run a picker's `on_query`, once per change of its query. The answer
    /// is ignored: what the function asks for (usually
    /// `rb.ui.picker.refresh`) takes its own path.
    pub fn call_picker_query(
        &self,
        id: &str,
        callback: &str,
        session_id: Option<&str>,
        query: &str,
    ) -> Result<()> {
        let func = self.overlay_function(callback)?;
        let ctx = self.overlay_ctx(id, session_id, &[])?;
        self.within(
            "overlay callback",
            callback,
            self.budget.command_callback_ms,
            || func.call::<Value>((query.to_string(), Value::Table(ctx))),
        )?;
        Ok(())
    }

    /// The entries a picker's `items` function gives for `query`.
    pub fn call_picker_items(&self, spec: &PickerSpec, query: &str) -> Result<Vec<PickerItem>> {
        let PickerItems::Query(callback) = &spec.items else {
            return Err(anyhow!("picker '{}' has a fixed list", spec.id));
        };
        let func = self.overlay_function(callback)?;
        let raw: Value = self.within(
            "picker items",
            callback,
            self.budget.command_callback_ms,
            || func.call::<Value>(query.to_string()),
        )?;
        items_from_lua(raw, &format!("picker items '{callback}'")).map_err(lua_err)
    }

    /// The node a picker's `preview` draws for `item`.
    pub fn call_picker_preview(&self, spec: &PickerSpec, item: &PickerItem) -> Result<RenderNode> {
        let callback = spec
            .preview
            .as_deref()
            .ok_or_else(|| anyhow!("picker '{}' has no preview", spec.id))?;
        let func = self.overlay_function(callback)?;
        let arg = self.item_table(item)?;
        let raw: Value = self.within(
            "picker preview",
            callback,
            self.budget.panel_render_ms,
            || func.call::<Value>(arg),
        )?;
        self.checked_node(raw, callback)
    }

    fn item_table(&self, item: &PickerItem) -> Result<Table> {
        let table = self.lua.create_table().map_err(lua_err)?;
        table.set("label", item.label.as_str()).map_err(lua_err)?;
        if let Some(detail) = &item.detail {
            table.set("detail", detail.as_str()).map_err(lua_err)?;
        }
        if let Some(icon) = &item.icon {
            table.set("icon", icon.as_str()).map_err(lua_err)?;
        }
        if let Some(hint) = &item.hint {
            table.set("hint", hint.as_str()).map_err(lua_err)?;
        }
        if let Some(section) = &item.section {
            table.set("section", section.as_str()).map_err(lua_err)?;
        }
        if let Some(style) = &item.style {
            table.set("style", style.as_str()).map_err(lua_err)?;
        }
        if let Some(columns) = &item.columns {
            let list = self.lua.create_table().map_err(lua_err)?;
            for (i, column) in columns.iter().enumerate() {
                let col = self.lua.create_table().map_err(lua_err)?;
                col.set("text", column.text.as_str()).map_err(lua_err)?;
                if let Some(style) = &column.style {
                    col.set("style", style.as_str()).map_err(lua_err)?;
                }
                if let Some(width) = column.width {
                    col.set("width", width).map_err(lua_err)?;
                }
                col.set("align", column.align.as_str()).map_err(lua_err)?;
                list.set(i + 1, col).map_err(lua_err)?;
            }
            table.set("columns", list).map_err(lua_err)?;
        }
        if !item.value.is_null() {
            table
                .set(
                    "value",
                    json_to_lua_value(&self.lua, &item.value).map_err(lua_err)?,
                )
                .map_err(lua_err)?;
        }
        Ok(table)
    }

    /// Tell `on_highlight` which entry the highlight is on now. Its result is
    /// ignored: the function acts through the UI API.
    pub fn call_picker_highlight(
        &self,
        spec: &PickerSpec,
        item: &PickerItem,
        query: &str,
        session_id: Option<&str>,
    ) -> Result<()> {
        let callback = spec
            .on_highlight
            .as_deref()
            .ok_or_else(|| anyhow!("picker '{}' has no on_highlight", spec.id))?;
        let func = self.overlay_function(callback)?;
        let arg = self.item_table(item)?;
        let ctx = self.overlay_ctx(
            &spec.id,
            session_id,
            &[("query", serde_json::Value::String(query.to_string()))],
        )?;
        self.within(
            "picker on_highlight",
            callback,
            self.budget.command_callback_ms,
            || func.call::<Value>((arg, ctx)),
        )?;
        Ok(())
    }

    /// Hand the choice to `on_select`: the item, or the list of items of a
    /// multi picker.
    pub fn call_picker_select(
        &self,
        spec: &PickerSpec,
        chosen: &[PickerItem],
        query: &str,
        session_id: Option<&str>,
        tab: bool,
    ) -> Result<crate::lua::CommandResult> {
        let callback = match (&spec.on_tab, tab) {
            (Some(on_tab), true) => on_tab,
            _ => &spec.on_select,
        };
        let func = self.overlay_function(callback)?;
        let selection: Value = if spec.multi {
            let list = self.lua.create_table().map_err(lua_err)?;
            for (i, item) in chosen.iter().enumerate() {
                list.set(i + 1, self.item_table(item)?).map_err(lua_err)?;
            }
            Value::Table(list)
        } else {
            let item = chosen
                .first()
                .ok_or_else(|| anyhow!("nothing was chosen"))?;
            Value::Table(self.item_table(item)?)
        };
        let ctx = self.overlay_ctx(
            &spec.id,
            session_id,
            &[("query", serde_json::Value::String(query.to_string()))],
        )?;
        let raw = self.within(
            if tab {
                "picker on_tab"
            } else {
                "picker on_select"
            },
            callback,
            self.budget.command_callback_ms,
            || func.call::<Value>((selection, ctx)),
        )?;
        super::super::render_node::command_result_from_lua_value(raw)
    }
}
