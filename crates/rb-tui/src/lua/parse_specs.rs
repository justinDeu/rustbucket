//! Lua tables to layout, panel, statusline, renderer, command and theme
//! specs.

use super::*;
use crate::theme::{HlColor, HlEntry, HlSpec};

pub(super) fn lua_table_to_layout_spec(
    lua: &Lua,
    id: &str,
    tbl: &Table,
    cbs: &Arc<Mutex<CallbackTable>>,
) -> Result<LayoutSpec> {
    let root_val: Value = tbl.get("root").map_err(map_lua)?;
    let root = match root_val {
        Value::Table(t) => lua_table_to_layout_node(lua, id, &Value::Table(t), cbs, "root")?,
        other => {
            return Err(anyhow!(
                "layout '{}' root must be a table, got {:?}",
                id,
                other.type_name()
            ));
        }
    };
    Ok(LayoutSpec {
        id: id.to_string(),
        root,
        source: rb_lua::attribution::effective(lua).owner.key(),
    })
}

fn lua_table_to_layout_node(
    lua: &Lua,
    layout_id: &str,
    value: &Value,
    cbs: &Arc<Mutex<CallbackTable>>,
    path: &str,
) -> Result<LayoutNode> {
    let tbl = match value {
        Value::Table(t) => t,
        other => {
            return Err(anyhow!(
                "layout node must be a table, got {:?}",
                other.type_name()
            ));
        }
    };

    // Containers own visibility independently of the panels inside them.
    if let Value::Table(child) = tbl.get::<Value>("container")? {
        use crate::layout::{ContainerAlignment, ContainerNode};
        let alignment = |field| -> Result<ContainerAlignment> {
            match tbl
                .get::<Option<String>>(field)?
                .as_deref()
                .unwrap_or("start")
            {
                "start" => Ok(ContainerAlignment::Start),
                "center" => Ok(ContainerAlignment::Center),
                "end" => Ok(ContainerAlignment::End),
                _ => Err(anyhow!("layout {field} must be start, center or end")),
            }
        };
        let when_callback = match tbl.get::<Value>("when")? {
            Value::Nil => None,
            Value::Function(func) => {
                let id = format!("layout.{layout_id}.node.{path}.when");
                cbs.lock()
                    .unwrap()
                    .insert(id.clone(), lua.create_registry_value(func)?);
                Some(id)
            }
            _ => return Err(anyhow!("layout when must be a function")),
        };
        return Ok(LayoutNode::Container(ContainerNode {
            child: Box::new(lua_table_to_layout_node(
                lua,
                layout_id,
                &Value::Table(child),
                cbs,
                &format!("{path}.container"),
            )?),
            constraint: parse_panel_constraint(tbl)?,
            max_width: tbl.get("max_width")?,
            max_height: tbl.get("max_height")?,
            align_x: alignment("align_x")?,
            align_y: alignment("align_y")?,
            padding: tbl.get::<Option<u16>>("padding")?.unwrap_or(0),
            when_callback,
        }));
    }

    // Detect a panel node: has a `panel` key.
    if let Ok(Value::String(panel_id_s)) = tbl.get::<Value>("panel") {
        let panel_id = panel_id_s.to_str().map_err(map_lua)?.to_string();

        let constraint = parse_panel_constraint(tbl)?;
        let min_width: u16 = tbl
            .get::<Option<u64>>("min_width")
            .ok()
            .flatten()
            .unwrap_or(0) as u16;
        let min_height: u16 = tbl
            .get::<Option<u64>>("min_height")
            .ok()
            .flatten()
            .unwrap_or(0) as u16;

        // Handle `when` predicate.
        let when_callback = match tbl.get::<Value>("when").ok() {
            Some(Value::Function(func)) => {
                let cb_id = format!("layout.{layout_id}.node.{path}.when");
                let key = lua.create_registry_value(func)?;
                cbs.lock().unwrap().insert(cb_id.clone(), key);
                Some(cb_id)
            }
            _ => None,
        };

        return Ok(LayoutNode::Panel(PanelNode {
            panel_id,
            constraint,
            min_width,
            min_height,
            when_callback,
            fit_content: tbl.get::<Option<bool>>("fit_content")?.unwrap_or(false),
            optional: tbl.get::<Option<bool>>("optional")?.unwrap_or(false),
            measure: match tbl.get::<Value>("measure")? {
                Value::Nil => None,
                Value::String(source) if source.as_bytes().len() <= 16 * 1024 => {
                    let source = source.to_str()?.to_string();
                    lua.load(format!("return {source}")).into_function()?;
                    Some(source)
                }
                _ => {
                    return Err(anyhow!(
                        "layout measure must be Lua function source (at most 16 KiB)"
                    ));
                }
            },
        }));
    }

    // Split node: has a `direction` and `children`.
    let direction_s: String = tbl
        .get::<Option<String>>("direction")
        .ok()
        .flatten()
        .unwrap_or_else(|| "vertical".to_string());
    let direction = match direction_s.to_lowercase().as_str() {
        "vertical" => SplitDirection::Vertical,
        "horizontal" => SplitDirection::Horizontal,
        other => {
            return Err(anyhow!(
                "layout direction must be 'vertical' or 'horizontal', got {:?}",
                other
            ));
        }
    };

    let children_val: Value = tbl.get("children").map_err(map_lua)?;
    let children_tbl = match children_val {
        Value::Table(t) => t,
        other => {
            return Err(anyhow!(
                "layout split.children must be a table, got {:?}",
                other.type_name()
            ));
        }
    };

    let mut children = Vec::new();
    for pair in children_tbl.sequence_values::<Value>() {
        let child_val = pair.map_err(map_lua)?;
        children.push(lua_table_to_layout_node(
            lua,
            layout_id,
            &child_val,
            cbs,
            &format!("{path}.{}", children.len()),
        )?);
    }

    Ok(LayoutNode::Split(SplitNode {
        direction,
        children,
        constraint: parse_panel_constraint(tbl)?,
    }))
}

fn parse_panel_constraint(tbl: &Table) -> Result<PanelConstraint> {
    // Accepts: grow=N, height=N, percent=N, width=N (fixed).
    if let Ok(Some(v)) = tbl.get::<Option<u64>>("grow") {
        return Ok(PanelConstraint::Grow(v as u16));
    }
    if let Ok(Some(v)) = tbl.get::<Option<u64>>("height") {
        return Ok(PanelConstraint::Fixed(v as u16));
    }
    if let Ok(Some(v)) = tbl.get::<Option<u64>>("width") {
        return Ok(PanelConstraint::Fixed(v as u16));
    }
    if let Ok(Some(v)) = tbl.get::<Option<u64>>("percent") {
        return Ok(PanelConstraint::Percent(v as u16));
    }
    Ok(PanelConstraint::Grow(1))
}

pub(super) fn lua_table_to_panel_spec(
    lua: &Lua,
    id: &str,
    tbl: &Table,
    cbs: &Arc<Mutex<CallbackTable>>,
) -> Result<PanelSpec> {
    let label: String = tbl
        .get::<Option<String>>("label")
        .ok()
        .flatten()
        .unwrap_or_else(|| id.to_string());
    let description: Option<String> = tbl.get::<Option<String>>("description").ok().flatten();
    let input_context: Option<String> = tbl.get::<Option<String>>("input_context").ok().flatten();
    let min_width: u16 = tbl
        .get::<Option<u64>>("min_width")
        .ok()
        .flatten()
        .unwrap_or(0) as u16;
    let min_height: u16 = tbl
        .get::<Option<u64>>("min_height")
        .ok()
        .flatten()
        .unwrap_or(0) as u16;
    let focusable: bool = tbl
        .get::<Option<bool>>("focusable")
        .ok()
        .flatten()
        .unwrap_or(true);
    let captures_keys: bool = tbl
        .get::<Option<bool>>("captures_keys")
        .ok()
        .flatten()
        .unwrap_or(false);
    let group: Option<String> = tbl.get::<Option<String>>("group").ok().flatten();

    let renderer_id: Option<String> = match tbl.get::<Value>("render").ok() {
        Some(Value::Function(func)) => {
            let cb_id = format!("panel.{id}.render");
            let key = lua.create_registry_value(func)?;
            cbs.lock().unwrap().insert(cb_id.clone(), key);
            Some(cb_id)
        }
        Some(Value::String(s)) => Some(s.to_str().map_err(map_lua)?.to_string()),
        _ => None,
    };

    Ok(PanelSpec {
        id: id.to_string(),
        label,
        description,
        input_context,
        min_width,
        min_height,
        focusable,
        captures_keys,
        group,
        renderer_id,
        prepare_id: match tbl.get::<Value>("prepare")? {
            Value::Nil => None,
            Value::Function(func) => {
                let cb_id = format!("panel.{id}.prepare");
                let key = lua.create_registry_value(func)?;
                cbs.lock().unwrap().insert(cb_id.clone(), key);
                Some(cb_id)
            }
            _ => return Err(anyhow!("panel prepare must be a function")),
        },
        on_input_id: match tbl.get::<Value>("on_input")? {
            Value::Nil => None,
            Value::Function(func) => {
                let cb_id = format!("panel.{id}.on_input");
                let key = lua.create_registry_value(func)?;
                cbs.lock().unwrap().insert(cb_id.clone(), key);
                Some(cb_id)
            }
            _ => return Err(anyhow!("panel on_input must be a function")),
        },
        source: rb_lua::attribution::effective(lua).owner.key(),
        enabled: true,
    })
}

pub(super) fn lua_table_to_statusline_spec(tbl: &Table) -> Result<StatuslineSpec> {
    lua_table_to_statusline_spec_or(tbl, "  ·  ")
}

/// Missing fields are distinguished from explicit empty values by the caller.
pub(super) fn lua_table_to_statusline_patch(tbl: &Table) -> Result<StatuslineSpec> {
    lua_table_to_statusline_spec_or(tbl, "")
}

pub(super) fn lua_table_to_statusline_spec_or(
    tbl: &Table,
    default_separator: &str,
) -> Result<StatuslineSpec> {
    let left = string_array_from_table(tbl, "left")?;
    let center = string_array_from_table(tbl, "center")?;
    let right = string_array_from_table(tbl, "right")?;
    let separator: String = tbl
        .get::<Option<String>>("separator")
        .ok()
        .flatten()
        .unwrap_or_else(|| default_separator.to_string());
    Ok(StatuslineSpec {
        left,
        center,
        right,
        separator,
    })
}

fn string_array_from_table(tbl: &Table, key: &str) -> Result<Vec<String>> {
    match tbl.get::<Value>(key).map_err(map_lua)? {
        Value::Nil => Ok(Vec::new()),
        Value::Table(arr) => {
            let mut v = Vec::new();
            for entry in arr.sequence_values::<String>() {
                v.push(entry.map_err(map_lua)?);
            }
            Ok(v)
        }
        other => Err(anyhow!(
            "statusline.{key} must be an array, got {:?}",
            other.type_name()
        )),
    }
}

pub(super) fn lua_table_to_renderer_spec(
    lua: &Lua,
    id: &str,
    tbl: &Table,
    cbs: &Arc<Mutex<CallbackTable>>,
) -> Result<RendererSpec> {
    let label: String = tbl
        .get::<Option<String>>("label")
        .ok()
        .flatten()
        .unwrap_or_else(|| id.to_string());

    let callback_id: Option<String> = match tbl.get::<Value>("render").map_err(map_lua)? {
        Value::Function(func) => {
            let cb_id = format!("renderer.{id}.render");
            let key = lua.create_registry_value(func)?;
            cbs.lock().unwrap().insert(cb_id.clone(), key);
            Some(cb_id)
        }
        Value::Nil => None,
        other => {
            return Err(anyhow!(
                "renderer '{}' render must be a function, got {:?}",
                id,
                other.type_name()
            ));
        }
    };

    Ok(RendererSpec {
        id: id.to_string(),
        label,
        callback_id,
        builtin: BuiltinRenderer::TranscriptText,
        source: "lua".to_string(),
        enabled: true,
    })
}

pub(super) fn lua_table_to_command_spec(
    lua: &Lua,
    name: &str,
    tbl: &Table,
    cbs: &Arc<Mutex<CallbackTable>>,
) -> Result<CommandSpec> {
    let description: String = tbl
        .get::<Option<String>>("description")
        .ok()
        .flatten()
        .unwrap_or_default();

    let aliases: Vec<String> = match tbl.get::<Value>("aliases").map_err(map_lua)? {
        Value::Table(arr) => {
            let mut v = Vec::new();
            for entry in arr.sequence_values::<String>() {
                v.push(entry.map_err(map_lua)?);
            }
            v
        }
        Value::Nil => Vec::new(),
        other => {
            return Err(anyhow!(
                "command '{}' aliases must be an array, got {:?}",
                name,
                other.type_name()
            ));
        }
    };

    let palette: bool = tbl
        .get::<Option<bool>>("palette")
        .ok()
        .flatten()
        .unwrap_or(false);

    // Optional freeform argument hint, e.g. `arg_hint = "[name] [count]"`.
    let arg_hint: Option<String> = tbl
        .get::<Option<String>>("arg_hint")
        .ok()
        .flatten()
        .filter(|s| !s.is_empty());

    // `during_turn = "run"` lets the command run while a turn is in flight.
    // A function decides from the typed arguments. Without it the command
    // waits for the turn to end.
    let during_turn = match tbl.get::<Value>("during_turn").map_err(map_lua)? {
        Value::Nil => DuringTurn::default(),
        Value::String(text) => match &*text.to_str().map_err(map_lua)? {
            "run" => DuringTurn::Run,
            "queue" => DuringTurn::Queue,
            other => {
                return Err(anyhow!(
                    "command '{name}' during_turn must be \"run\" or \"queue\", got {other:?}"
                ));
            }
        },
        Value::Function(func) => {
            let cb_id = format!("cmd.{name}.during_turn");
            let key = lua.create_registry_value(func)?;
            cbs.lock().unwrap().insert(cb_id.clone(), key);
            DuringTurn::Decide(cb_id)
        }
        other => {
            return Err(anyhow!(
                "command '{}' during_turn must be \"run\", \"queue\" or a function, got {:?}",
                name,
                other.type_name()
            ));
        }
    };

    let args = parse_command_args(name, tbl)?;

    // Store run callback.
    let action_id: Option<String> = match tbl.get::<Value>("run").map_err(map_lua)? {
        Value::Function(func) => {
            let cb_id = format!("command.{name}.run");
            let runtime_cb_id = format!("cmd.{name}");
            let key = lua.create_registry_value(func.clone())?;
            let runtime_key = lua.create_registry_value(func)?;
            let mut callbacks = cbs.lock().unwrap();
            callbacks.insert(cb_id.clone(), key);
            callbacks.insert(runtime_cb_id, runtime_key);
            Some(cb_id)
        }
        Value::Nil => None,
        other => {
            return Err(anyhow!(
                "command '{}' run must be a function, got {:?}",
                name,
                other.type_name()
            ));
        }
    };

    Ok(CommandSpec {
        name: name.to_string(),
        aliases,
        description,
        args,
        arg_hint,
        palette,
        source: action_id.unwrap_or_else(|| "lua".to_string()),
        enabled: true,
        during_turn,
        group: tbl
            .get::<Option<String>>("group")
            .ok()
            .flatten()
            .filter(|s| !s.is_empty()),
        offline_only: tbl
            .get::<Option<bool>>("offline_only")
            .ok()
            .flatten()
            .unwrap_or(false),
        session: tbl
            .get::<Option<bool>>("session")
            .ok()
            .flatten()
            .unwrap_or(false),
    })
}

fn parse_command_args(name: &str, tbl: &Table) -> Result<Vec<CommandArgSpec>> {
    match tbl.get::<Value>("args").map_err(map_lua)? {
        Value::Nil => Ok(Vec::new()),
        Value::Table(arr) => {
            let mut specs = Vec::new();
            for entry in arr.sequence_values::<Table>() {
                let arg_tbl = entry.map_err(map_lua)?;
                let arg_name: String = arg_tbl
                    .get::<Option<String>>("name")
                    .ok()
                    .flatten()
                    .ok_or_else(|| anyhow!("command '{}' arg.name is required", name))?;
                let kind = match arg_tbl
                    .get::<Option<String>>("type")
                    .ok()
                    .flatten()
                    .as_deref()
                {
                    None | Some("string") => CommandArgKind::String,
                    Some("integer") | Some("int") => CommandArgKind::Integer,
                    Some("boolean") | Some("bool") => CommandArgKind::Boolean,
                    Some(other) => {
                        return Err(anyhow!(
                            "command '{}' arg '{}' unknown type {:?}",
                            name,
                            arg_name,
                            other
                        ));
                    }
                };
                let required: bool = arg_tbl
                    .get::<Option<bool>>("required")
                    .ok()
                    .flatten()
                    .unwrap_or(false);
                let description: Option<String> =
                    arg_tbl.get::<Option<String>>("description").ok().flatten();
                let complete = match arg_tbl.get::<Value>("complete").map_err(map_lua)? {
                    Value::Nil => None,
                    Value::String(s) => Some(ArgComplete::Source(s.to_str()?.to_string())),
                    Value::Table(t) => {
                        let vals: Vec<String> = t
                            .sequence_values::<String>()
                            .filter_map(|v| v.ok())
                            .collect();
                        Some(ArgComplete::Values(vals))
                    }
                    other => {
                        return Err(anyhow!(
                            "command '{}' arg '{}' complete must be a string or array, got {:?}",
                            name,
                            arg_name,
                            other.type_name()
                        ));
                    }
                };
                specs.push(CommandArgSpec {
                    name: arg_name,
                    kind,
                    required,
                    description,
                    complete,
                });
            }
            Ok(specs)
        }
        other => Err(anyhow!(
            "command '{}' args must be an array, got {:?}",
            name,
            other.type_name()
        )),
    }
}

pub(super) fn lua_table_to_theme(id: &str, tbl: &Table) -> Result<UiTheme> {
    let styles = match tbl.get::<Value>("styles").map_err(map_lua)? {
        Value::Table(t) => lua_table_to_styles(&t)?,
        Value::Nil => BTreeMap::new(),
        other => {
            return Err(anyhow!(
                "theme '{}' styles must be a table, got {:?}",
                id,
                other.type_name()
            ));
        }
    };

    let palette = match tbl.get::<Value>("palette").map_err(map_lua)? {
        Value::Table(t) => {
            let mut map = BTreeMap::new();
            for pair in t.pairs::<String, Value>() {
                let (k, v) = pair.map_err(map_lua)?;
                let color = lua_value_to_color(&k, v)?;
                map.insert(k, color);
            }
            map
        }
        Value::Nil => BTreeMap::new(),
        other => {
            return Err(anyhow!(
                "theme '{}' palette must be a table, got {:?}",
                id,
                other.type_name()
            ));
        }
    };

    if !matches!(tbl.get::<Value>("base").map_err(map_lua)?, Value::Nil) {
        return Err(anyhow!(
            "theme '{id}': `base` was removed; move its keys into `palette`"
        ));
    }

    let links = match tbl.get::<Value>("links").map_err(map_lua)? {
        Value::Table(t) => {
            let mut map = BTreeMap::new();
            for pair in t.pairs::<Value, Value>() {
                let (k, v) = pair.map_err(map_lua)?;
                match (k, v) {
                    (Value::String(k), Value::String(v)) => {
                        let (name, target) = (
                            k.to_str().map_err(map_lua)?.to_string(),
                            v.to_str().map_err(map_lua)?.to_string(),
                        );
                        // Names are checked here; a chain that closes a
                        // cycle is allowed and stops at resolution.
                        crate::theme::check_link_names(&name, Some(&target))
                            .map_err(|e| anyhow!("theme '{id}': {e}"))?;
                        map.insert(name, target);
                    }
                    (k, v) => {
                        return Err(anyhow!(
                            "theme '{}' links map style names to style names, got {} = {}",
                            id,
                            k.type_name(),
                            v.type_name()
                        ));
                    }
                }
            }
            map
        }
        Value::Nil => BTreeMap::new(),
        other => {
            return Err(anyhow!(
                "theme '{}' links must be a table, got {:?}",
                id,
                other.type_name()
            ));
        }
    };

    Ok(UiTheme {
        id: id.to_string(),
        palette,
        styles,
        links,
        source: "lua".to_string(),
        raw_palette: BTreeMap::new(),
    })
}

pub(super) fn lua_table_to_styles(tbl: &Table) -> Result<BTreeMap<String, UiStyle>> {
    let mut map = BTreeMap::new();
    for pair in tbl.pairs::<String, Value>() {
        let (k, v) = pair.map_err(map_lua)?;
        let style = match v {
            Value::Table(style_tbl) => lua_table_to_style(&style_tbl)?,
            other => {
                return Err(anyhow!(
                    "style '{}' must be a table, got {:?}",
                    k,
                    other.type_name()
                ));
            }
        };
        map.insert(k, style);
    }
    Ok(map)
}

/// The spec of one `rb.ui.hl.set` call: the entry it makes (`None` when the
/// table names nothing but `default`, which clears the user entry) and
/// whether it says `default`. A spec with `link` names no other key.
pub(super) fn lua_table_to_hl(who: &str, tbl: &Table) -> Result<(Option<HlEntry>, bool)> {
    let mut spec = HlSpec::default();
    let mut link: Option<String> = None;
    let mut named = false;
    let mut unknown = None;
    for pair in tbl.pairs::<String, Value>() {
        let (key, value) = pair.map_err(map_lua)?;
        match key.as_str() {
            "default" => continue, // read below; not part of the entry
            "link" => {
                link = match value {
                    Value::String(s) => Some(s.to_str().map_err(map_lua)?.to_string()),
                    other => {
                        return Err(anyhow!(
                            "{who}: link must be a group name, got {:?}",
                            other.type_name()
                        ));
                    }
                };
                named = true;
            }
            "fg" | "bg" | "sp" => {
                let color = hl_color(who, &key, value)?;
                match key.as_str() {
                    "fg" => spec.fg = Some(color),
                    "bg" => spec.bg = Some(color),
                    _ => spec.sp = Some(color),
                }
                named = true;
            }
            "bold" | "italic" | "underline" | "undercurl" | "strikethrough" | "reverse" | "dim" => {
                let on = match value {
                    Value::Boolean(on) => on,
                    other => {
                        return Err(anyhow!(
                            "{who}: {} must be true or false, got {:?}",
                            key,
                            other.type_name()
                        ));
                    }
                };
                match key.as_str() {
                    "bold" => spec.bold = Some(on),
                    "italic" => spec.italic = Some(on),
                    "underline" => spec.underline = Some(on),
                    "undercurl" => spec.undercurl = Some(on),
                    "strikethrough" => spec.strikethrough = Some(on),
                    "reverse" => spec.reverse = Some(on),
                    _ => spec.dim = Some(on),
                }
                named = true;
            }
            other => unknown = Some(other.to_string()),
        }
    }
    if let Some(key) = unknown {
        return Err(anyhow!(
            "{who}: unknown key {key:?} (fg, bg, sp, bold, italic, underline, undercurl, \
             strikethrough, reverse, dim, link, default)"
        ));
    }
    let default: bool = tbl.get("default").map_err(map_lua)?;
    if link.is_some() && (spec != HlSpec::default()) {
        return Err(anyhow!("{who}: a spec with `link` names no other key"));
    }
    if !named && default {
        return Err(anyhow!(
            "{who}: a default entry names `link` or an attribute"
        ));
    }
    let entry = link
        .map(HlEntry::Link)
        .or_else(|| named.then_some(HlEntry::Spec(spec)));
    Ok((entry, default))
}

/// A color of a highlight spec: `NONE` clears, anything else parses as a
/// theme color.
fn hl_color(who: &str, key: &str, value: Value) -> Result<HlColor> {
    match value {
        Value::String(s) => {
            let s = s.to_str().map_err(map_lua)?.to_string();
            if s == "NONE" {
                Ok(HlColor::Clear)
            } else {
                Ok(HlColor::Set(
                    parse_color_string(&s).map_err(|e| anyhow!("{who}: {key}: {e}"))?,
                ))
            }
        }
        other => Err(anyhow!(
            "{who}: {key} must be a color or NONE, got {:?}",
            other.type_name()
        )),
    }
}

/// The spec as the table `rb.ui.hl.get` hands back: the colors as strings
/// (`NONE` for a cleared one) and only the attributes it names.
/// One attribute of a spec as `rb.ui.hl.get` hands it back: a color's
/// string (`NONE` for a cleared one) or a flag as a boolean.
pub(crate) enum HlPair {
    Color(String),
    Flag(bool),
}

pub(crate) fn hl_spec_pairs(spec: &HlSpec) -> Vec<(String, HlPair)> {
    let color = |c: &Option<HlColor>, key: &str| {
        c.as_ref().map(|c| {
            (
                key.to_string(),
                HlPair::Color(match c {
                    HlColor::Clear => "NONE".to_string(),
                    HlColor::Set(UiColor::Name(word) | UiColor::Hex(word)) => word.clone(),
                    HlColor::Set(UiColor::Indexed(index)) => format!("ansi:{index}"),
                }),
            )
        })
    };
    let flag = |on: &Option<bool>, key: &str| on.map(|on| (key.to_string(), HlPair::Flag(on)));
    let mut pairs = Vec::new();
    pairs.extend(color(&spec.fg, "fg"));
    pairs.extend(color(&spec.bg, "bg"));
    pairs.extend(color(&spec.sp, "sp"));
    pairs.extend(flag(&spec.bold, "bold"));
    pairs.extend(flag(&spec.italic, "italic"));
    pairs.extend(flag(&spec.underline, "underline"));
    pairs.extend(flag(&spec.undercurl, "undercurl"));
    pairs.extend(flag(&spec.strikethrough, "strikethrough"));
    pairs.extend(flag(&spec.reverse, "reverse"));
    pairs.extend(flag(&spec.dim, "dim"));
    pairs
}

fn lua_table_to_style(tbl: &Table) -> Result<UiStyle> {
    let fg: Option<UiColor> = match tbl.get::<Value>("fg").map_err(map_lua)? {
        Value::Nil => None,
        Value::String(s) => {
            let s = s.to_str().map_err(map_lua)?.to_string();
            Some(parse_color_string(&s)?)
        }
        other => {
            return Err(anyhow!(
                "style.fg must be a string, got {:?}",
                other.type_name()
            ));
        }
    };
    let bg: Option<UiColor> = match tbl.get::<Value>("bg").map_err(map_lua)? {
        Value::Nil => None,
        Value::String(s) => {
            let s = s.to_str().map_err(map_lua)?.to_string();
            Some(parse_color_string(&s)?)
        }
        other => {
            return Err(anyhow!(
                "style.bg must be a string, got {:?}",
                other.type_name()
            ));
        }
    };
    let sp: Option<UiColor> = match tbl.get::<Value>("sp").map_err(map_lua)? {
        Value::Nil => None,
        Value::String(s) => {
            let s = s.to_str().map_err(map_lua)?.to_string();
            Some(parse_color_string(&s)?)
        }
        other => {
            return Err(anyhow!(
                "style.sp must be a string, got {:?}",
                other.type_name()
            ));
        }
    };
    let bold = tbl
        .get::<Option<bool>>("bold")
        .ok()
        .flatten()
        .unwrap_or(false);
    let italic = tbl
        .get::<Option<bool>>("italic")
        .ok()
        .flatten()
        .unwrap_or(false);
    let underline = tbl
        .get::<Option<bool>>("underline")
        .ok()
        .flatten()
        .unwrap_or(false);
    let dim = tbl
        .get::<Option<bool>>("dim")
        .ok()
        .flatten()
        .unwrap_or(false);
    let reverse = tbl
        .get::<Option<bool>>("reverse")
        .ok()
        .flatten()
        .unwrap_or(false);
    let blink = tbl
        .get::<Option<bool>>("blink")
        .ok()
        .flatten()
        .unwrap_or(false);
    let strike = tbl
        .get::<Option<bool>>("strike")
        .ok()
        .flatten()
        .unwrap_or(false);
    Ok(UiStyle {
        fg,
        bg,
        sp,
        bold,
        italic,
        underline,
        dim,
        reverse,
        blink,
        strike,
    })
}

pub(crate) fn parse_color_string(s: &str) -> Result<UiColor> {
    if let Some(index) = s.strip_prefix("ansi:") {
        if !index.is_empty()
            && index.bytes().all(|b| b.is_ascii_digit())
            && let Ok(index) = index.parse::<u8>()
        {
            return Ok(UiColor::Indexed(index));
        }
        return Err(anyhow!(
            "invalid indexed color '{s}': expected ansi:N with N in 0..255"
        ));
    }
    Ok(if s.starts_with('#') {
        UiColor::Hex(s.to_string())
    } else {
        UiColor::Name(s.to_string())
    })
}

fn lua_value_to_color(_key: &str, v: Value) -> Result<UiColor> {
    match v {
        Value::String(s) => {
            let s = s.to_str().map_err(map_lua)?.to_string();
            parse_color_string(&s)
        }
        other => Err(anyhow!(
            "palette color must be a string, got {:?}",
            other.type_name()
        )),
    }
}

#[cfg(test)]
mod indexed_color_tests {
    use super::*;

    #[test]
    fn indexed_colors_parse_and_render_exactly() {
        let lua = mlua::Lua::new();
        let registry = crate::theme::ThemeRegistry::default();
        for index in 0..=255u8 {
            let value = format!("ansi:{index}");
            let table = lua.create_table().unwrap();
            table.set("fg", value.clone()).unwrap();
            table.set("bg", value.clone()).unwrap();
            let style = lua_table_to_style(&table).unwrap();
            let palette =
                lua_value_to_color("accent", Value::String(lua.create_string(&value).unwrap()))
                    .unwrap();
            assert_eq!(palette, UiColor::Indexed(index));
            assert_eq!(style.fg, Some(palette));
            let rendered = registry.ui_style_to_ratatui(&style, "test");
            assert_eq!(rendered.fg, Some(ratatui::style::Color::Indexed(index)));
            assert_eq!(rendered.bg, rendered.fg);
        }
        assert_eq!(
            parse_color_string("red").unwrap(),
            UiColor::Name("red".into())
        );
        assert_eq!(
            parse_color_string("#123456").unwrap(),
            UiColor::Hex("#123456".into())
        );
    }

    #[test]
    fn invalid_indexed_colors_rejected_in_styles_and_palette() {
        let lua = mlua::Lua::new();
        for value in [
            "ansi:",
            "ansi:256",
            "ansi:999999999999",
            "ansi:-1",
            "ansi:+1",
            "ansi: 1",
            "ansi:1 ",
            "ansi:1.5",
            "ansi:red",
            "ansi:１２",
        ] {
            for field in ["fg", "bg"] {
                let table = lua.create_table().unwrap();
                table.set(field, value).unwrap();
                assert!(
                    lua_table_to_style(&table)
                        .unwrap_err()
                        .to_string()
                        .contains("expected ansi:N")
                );
            }
            assert!(
                lua_value_to_color("accent", Value::String(lua.create_string(value).unwrap()))
                    .is_err()
            );
        }
    }
}
