//! Render nodes, segment renders and command results built from Lua
//! values.

use super::*;

pub fn render_node_from_lua_value(v: Value) -> Result<RenderNode> {
    match v {
        Value::Table(tbl) => render_node_from_table(tbl),
        Value::String(s) => {
            let text = s.to_str().map_err(map_lua)?.to_string();
            Ok(RenderNode::Text(crate::render_tree::TextNode {
                fg: None,
                bg: None,
                id: None,
                text,
                style: None,
                min_width: None,
                caret: false,
            }))
        }
        other => Err(anyhow!(
            "render node must be a table or string, got {:?}",
            other.type_name()
        )),
    }
}

fn render_node_from_table(tbl: Table) -> Result<RenderNode> {
    let id = node_id(&tbl)?;
    let src = node_src(&tbl)?;
    let mut node = render_node_of_kind(tbl)?;
    *node.id_mut() = id;
    if let Some(src) = src {
        node = RenderNode::Tagged(crate::render_tree::TaggedNode {
            src,
            child: Box::new(node),
        });
    }
    Ok(node)
}

/// A node's `src` tag: the identity of the hook or replacement whose answer
/// this node is, set by the surface hook wrapper. No field of any node kind;
/// the wrapper's own tag, kept for the painter's inspection grid. The tag is
/// only a label, so it never errors: control characters go, a long one is cut
/// on a character boundary, and a `src` that is no string or is empty is
/// ignored.
fn node_src(tbl: &Table) -> Result<Option<String>> {
    match tbl.raw_get::<Value>("src").map_err(map_lua)? {
        Value::String(s) => {
            let text = s.to_string_lossy();
            let mut src: String = text.chars().filter(|c| !c.is_control()).collect();
            if src.len() > MAX_NODE_SRC {
                let mut end = MAX_NODE_SRC;
                while !src.is_char_boundary(end) {
                    end -= 1;
                }
                src.truncate(end);
            }
            Ok((!src.is_empty()).then_some(src))
        }
        _ => Ok(None),
    }
}

/// Longest node `src` tag, in bytes.
const MAX_NODE_SRC: usize = 128;

/// Longest node `id`, in bytes.
const MAX_NODE_ID: usize = 64;

/// A node's `id`: a string of 1 to 64 bytes without control characters.
fn node_id(tbl: &Table) -> Result<Option<String>> {
    match tbl.raw_get::<Value>("id").map_err(map_lua)? {
        Value::Nil => Ok(None),
        Value::String(s) => {
            let id = s.to_str().map_err(map_lua)?.to_string();
            if id.is_empty() || id.len() > MAX_NODE_ID || id.contains(char::is_control) {
                return Err(anyhow!(
                    "render node `id` must be 1 to {MAX_NODE_ID} bytes without control characters, got {id:?}"
                ));
            }
            Ok(Some(id))
        }
        other => Err(anyhow!(
            "render node `id` must be a string, got {:?}",
            other.type_name()
        )),
    }
}

/// `align`, `title_pos` or `footer_pos`: left, center or right.
fn line_align(tbl: &Table, key: &str) -> Result<crate::render_tree::LineAlign> {
    match tbl.raw_get::<Value>(key).map_err(map_lua)? {
        Value::Nil => Ok(Default::default()),
        Value::String(s) => s
            .to_str()
            .map_err(map_lua)?
            .parse()
            .map_err(|e: String| anyhow!("`{key}`: {e}")),
        other => Err(anyhow!(
            "`{key}` must be left, center or right, got {:?}",
            other.type_name()
        )),
    }
}

/// Most blank cells padding may put on one side.
pub(crate) const MAX_PADDING: u16 = 8;

/// `padding`: `n` for every side, `{ v, h }`, or `{ top, right, bottom, left }`,
/// each 0 to 8.
pub(crate) fn padding_from_lua(value: Value, who: &str) -> Result<crate::render_tree::Padding> {
    use crate::render_tree::Padding;
    let side = |v: Value| -> Result<u16> {
        match v {
            Value::Integer(n) if (0..=i64::from(MAX_PADDING)).contains(&n) => Ok(n as u16),
            Value::Number(n) if n.fract() == 0.0 && (0.0..=f64::from(MAX_PADDING)).contains(&n) => {
                Ok(n as u16)
            }
            other => Err(anyhow!(
                "{who} `padding` sides must be integers 0 to {MAX_PADDING}, got {}",
                match other {
                    Value::Integer(n) => n.to_string(),
                    Value::Number(n) => n.to_string(),
                    other => other.type_name().to_string(),
                }
            )),
        }
    };
    match value {
        Value::Nil => Ok(Padding::default()),
        Value::Table(list) => {
            let sides: Vec<Value> = list
                .sequence_values::<Value>()
                .collect::<mlua::Result<_>>()
                .map_err(map_lua)?;
            if list.pairs::<Value, Value>().count() != sides.len() {
                return Err(anyhow!("{who} `padding` must be a list of 2 or 4 integers"));
            }
            match sides.len() {
                2 => {
                    let mut it = sides.into_iter();
                    let v = side(it.next().unwrap())?;
                    let h = side(it.next().unwrap())?;
                    Ok(Padding {
                        top: v,
                        right: h,
                        bottom: v,
                        left: h,
                    })
                }
                4 => {
                    let mut it = sides.into_iter();
                    Ok(Padding {
                        top: side(it.next().unwrap())?,
                        right: side(it.next().unwrap())?,
                        bottom: side(it.next().unwrap())?,
                        left: side(it.next().unwrap())?,
                    })
                }
                n => Err(anyhow!(
                    "{who} `padding` takes 1, 2 or 4 sides, got a list of {n}"
                )),
            }
        }
        other => {
            let n = side(other)?;
            Ok(Padding {
                top: n,
                right: n,
                bottom: n,
                left: n,
            })
        }
    }
}

/// A line's `fill`: one character one cell wide.
fn line_fill(tbl: &Table) -> Result<Option<String>> {
    match tbl.raw_get::<Value>("fill").map_err(map_lua)? {
        Value::Nil => Ok(None),
        Value::String(s) => {
            let fill = s.to_str().map_err(map_lua)?.to_string();
            let mut chars = fill.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None)
                    if !c.is_control() && unicode_width::UnicodeWidthChar::width(c) == Some(1) =>
                {
                    Ok(Some(fill))
                }
                _ => Err(anyhow!(
                    "line `fill` must be one character one cell wide, got {fill:?}"
                )),
            }
        }
        other => Err(anyhow!(
            "line `fill` must be a string, got {:?}",
            other.type_name()
        )),
    }
}

fn render_node_of_kind(tbl: Table) -> Result<RenderNode> {
    use crate::render_tree::*;

    let kind: String = match tbl.raw_get::<Value>("kind").map_err(map_lua)? {
        Value::String(s) => s.to_str().map_err(map_lua)?.to_string(),
        Value::Nil => "text".to_string(),
        other => {
            return Err(anyhow!(
                "render node kind must be a string, got {:?}",
                other.type_name()
            ));
        }
    };

    match kind.as_str() {
        "text" => {
            let text: String = tbl
                .raw_get::<Option<String>>("text")
                .ok()
                .flatten()
                .unwrap_or_default();
            let style: Option<String> = tbl.raw_get::<Option<String>>("style").ok().flatten();
            let min_width: Option<u16> = tbl
                .raw_get::<Option<u64>>("min_width")
                .ok()
                .flatten()
                .map(|v| v as u16);
            let (fg, bg) = span_colors(&tbl)?;
            Ok(RenderNode::Text(TextNode {
                id: None,
                text,
                style,
                fg,
                bg,
                min_width,
                caret: false,
            }))
        }
        "line" => {
            let spans_val: Value = tbl.raw_get("spans").map_err(map_lua)?;
            let spans = lua_value_to_text_nodes(spans_val)?;
            let style: Option<String> = tbl.raw_get::<Option<String>>("style").ok().flatten();
            let align = match tbl.raw_get::<Option<String>>("align").map_err(map_lua)? {
                Some(word) => word.parse().map_err(|e: String| anyhow!(e))?,
                None => LineAlign::Left,
            };
            Ok(RenderNode::Line(LineNode {
                id: None,
                fill: line_fill(&tbl)?,
                spans,
                style,
                align,
            }))
        }
        "vstack" => {
            let children = lua_value_to_render_children(tbl.raw_get("children").ok())?;
            let gap: u16 = tbl
                .raw_get::<Option<u64>>("gap")
                .ok()
                .flatten()
                .unwrap_or(0) as u16;
            let constraints = lua_value_to_stack_constraints(tbl.raw_get("constraints").ok())?;
            Ok(RenderNode::VStack(StackNode {
                id: None,
                children,
                gap,
                constraints,
            }))
        }
        "hstack" => {
            let children = lua_value_to_render_children(tbl.raw_get("children").ok())?;
            let gap: u16 = tbl
                .raw_get::<Option<u64>>("gap")
                .ok()
                .flatten()
                .unwrap_or(0) as u16;
            let constraints = lua_value_to_stack_constraints(tbl.raw_get("constraints").ok())?;
            Ok(RenderNode::HStack(StackNode {
                id: None,
                children,
                gap,
                constraints,
            }))
        }
        "card" => {
            let title: Option<String> = tbl.raw_get::<Option<String>>("title").ok().flatten();
            let footer: Option<String> = tbl.raw_get::<Option<String>>("footer").ok().flatten();
            let style: Option<String> = tbl.raw_get::<Option<String>>("style").ok().flatten();
            let border: Option<CardBorder> = tbl
                .raw_get::<Option<String>>("border")
                .ok()
                .flatten()
                .map(|s| CardBorder::from_str_lossy(&s));
            let title_style: Option<String> =
                tbl.raw_get::<Option<String>>("title_style").ok().flatten();
            let children = lua_value_to_render_children(tbl.raw_get("children").ok())?;
            Ok(RenderNode::Card(CardNode {
                id: None,
                title_pos: line_align(&tbl, "title_pos")?,
                footer_pos: line_align(&tbl, "footer_pos")?,
                padding: padding_from_lua(tbl.raw_get("padding").map_err(map_lua)?, "card")?,
                title,
                footer,
                footer_style: tbl.raw_get::<Option<String>>("footer_style").ok().flatten(),
                style,
                border,
                title_style,
                children,
            }))
        }
        "gauge" => {
            let ratio: f32 = match tbl.raw_get::<Value>("ratio").map_err(map_lua)? {
                Value::Number(n) => n as f32,
                Value::Integer(i) => i as f32,
                // Also handle `value`/`max` alternative form.
                Value::Nil => {
                    let value = match tbl.raw_get::<Value>("value").map_err(map_lua)? {
                        Value::Number(n) => n as f32,
                        Value::Integer(i) => i as f32,
                        _ => 0.0,
                    };
                    let max = match tbl.raw_get::<Value>("max").map_err(map_lua)? {
                        Value::Number(n) => n as f32,
                        Value::Integer(i) => i as f32,
                        _ => 1.0,
                    };
                    if max == 0.0 { 0.0 } else { value / max }
                }
                _ => 0.0,
            };
            let label: String = tbl
                .raw_get::<Option<String>>("label")
                .ok()
                .flatten()
                .unwrap_or_default();
            let style: Option<String> = tbl.raw_get::<Option<String>>("style").ok().flatten();
            Ok(RenderNode::Gauge(GaugeNode {
                id: None,
                ratio,
                label,
                style,
            }))
        }
        "spacer" => {
            let height: u16 = tbl
                .raw_get::<Option<u64>>("height")
                .ok()
                .flatten()
                .unwrap_or(1) as u16;
            Ok(RenderNode::Spacer(SpacerNode { id: None, height }))
        }
        "list" => {
            let items = lua_value_to_render_children(tbl.raw_get("items").ok())?;
            let style: Option<String> = tbl.raw_get::<Option<String>>("style").ok().flatten();
            Ok(RenderNode::List(ListNode {
                id: None,
                items,
                style,
            }))
        }
        "json" => {
            let value_val: Value = tbl.raw_get("value").map_err(map_lua)?;
            let json_val = lua_value_to_json_serde(value_val)?;
            let style: Option<String> = tbl.raw_get::<Option<String>>("style").ok().flatten();
            Ok(RenderNode::Json(JsonNode {
                id: None,
                value: json_val,
                style,
            }))
        }
        "table" => {
            use crate::render_tree::TableNode;
            let headers_val: Value = tbl.raw_get("headers").unwrap_or(Value::Nil);
            let headers = lua_value_to_text_nodes(headers_val)?;
            let rows_val: Value = tbl.raw_get("rows").unwrap_or(Value::Nil);
            let rows = match rows_val {
                Value::Table(rows_tbl) => {
                    let mut rows = Vec::new();
                    for row_entry in rows_tbl.sequence_values::<Value>() {
                        let row_val = row_entry.map_err(map_lua)?;
                        rows.push(lua_value_to_text_nodes(row_val)?);
                    }
                    rows
                }
                _ => Vec::new(),
            };
            let style: Option<String> = tbl.raw_get::<Option<String>>("style").ok().flatten();
            let widths = lua_value_to_stack_constraints(tbl.raw_get("widths").ok())?;
            Ok(RenderNode::Table(TableNode {
                id: None,
                headers,
                rows,
                style,
                widths,
            }))
        }
        "link" => {
            let text = match tbl.raw_get::<Value>("text").map_err(map_lua)? {
                Value::String(s) => s.to_str().map_err(map_lua)?.to_string(),
                other => {
                    return Err(anyhow!(
                        "link render node needs a string `text`, got {:?}",
                        other.type_name()
                    ));
                }
            };
            let url = match tbl.raw_get::<Value>("url").map_err(map_lua)? {
                Value::String(s) => s.to_str().map_err(map_lua)?.to_string(),
                other => {
                    return Err(anyhow!(
                        "link render node needs a string `url`, got {:?}",
                        other.type_name()
                    ));
                }
            };
            let style: Option<String> = tbl.raw_get::<Option<String>>("style").ok().flatten();
            Ok(RenderNode::Link(LinkNode {
                id: None,
                text,
                url,
                style,
            }))
        }
        "tree" => Ok(RenderNode::Tree(tree_node_from_table(&tbl, 0)?)),
        "input" => input_node_from_table(&tbl).map(RenderNode::Input),
        "scroll" => scroll_node_from_table(&tbl).map(RenderNode::Scroll),
        "picker_query" => picker_node_from_table(&tbl).map(RenderNode::PickerQuery),
        "picker_list" => picker_node_from_table(&tbl).map(RenderNode::PickerList),
        "picker_preview" => picker_node_from_table(&tbl).map(RenderNode::PickerPreview),
        "float" => {
            use crate::render_tree::{FloatAnchor, FloatNode};
            let anchor = tbl
                .raw_get::<Option<String>>("anchor")
                .ok()
                .flatten()
                .map(|s| FloatAnchor::from_str_lossy(&s))
                .unwrap_or_default();
            let x = tbl.raw_get::<Option<i64>>("x").ok().flatten().unwrap_or(0) as i16;
            let y = tbl.raw_get::<Option<i64>>("y").ok().flatten().unwrap_or(0) as i16;
            let width = float_dim_from_lua(&tbl, "width")?;
            let height = float_dim_from_lua(&tbl, "height")?;
            let z = tbl.raw_get::<Option<i64>>("z").ok().flatten().unwrap_or(0) as i16;
            let clear = tbl
                .raw_get::<Option<bool>>("clear")
                .ok()
                .flatten()
                .unwrap_or(true);
            let style: Option<String> = tbl.raw_get::<Option<String>>("style").ok().flatten();
            let child_val: Value = tbl.raw_get("child").map_err(map_lua)?;
            if matches!(child_val, Value::Nil) {
                return Err(anyhow!("float render node requires a `child`"));
            }
            let child = Box::new(render_node_from_lua_value(child_val)?);
            Ok(RenderNode::Float(FloatNode {
                id: None,
                anchor,
                x,
                y,
                width,
                height,
                z,
                clear,
                child,
                style,
            }))
        }
        other => Err(anyhow!("unknown render node kind: {:?}", other)),
    }
}

/// The fields an `input` node takes.
const INPUT_KEYS: &[&str] = &[
    "kind",
    "id",
    "default",
    "prompt",
    "placeholder",
    "multiline",
    "min_height",
    "max_height",
    "focus",
    "history",
    "secret",
    "max_bytes",
    "style",
    "prompt_style",
    "placeholder_style",
];

/// An `input` node (design 5.3.1). Strict: an unknown field or a wrong type
/// is an error naming it.
fn input_node_from_table(tbl: &Table) -> Result<crate::render_tree::InputNode> {
    use crate::render_tree::{
        InputNode, default_input_max_bytes, default_input_max_height, default_input_min_height,
    };
    for pair in tbl.pairs::<Value, Value>() {
        let (key, _) = pair.map_err(map_lua)?;
        let known = match &key {
            Value::String(k) => {
                let k = k.to_str().map_err(map_lua)?;
                let k: &str = &k;
                // `src` is the tag the surface hook wrapper sets on a node
                // it drew, for a later /inspect. No field of the node.
                k == "src" || INPUT_KEYS.contains(&k)
            }
            _ => false,
        };
        if !known {
            return Err(anyhow!(
                "input render node: unknown field {} (fields: {})",
                match key {
                    Value::String(k) => format!("{:?}", k.to_string_lossy()),
                    other => other.type_name().to_string(),
                },
                INPUT_KEYS[1..].join(", ")
            ));
        }
    }
    let string = |key: &str| -> Result<Option<String>> {
        match tbl.raw_get::<Value>(key).map_err(map_lua)? {
            Value::Nil => Ok(None),
            Value::String(s) => Ok(Some(s.to_str().map_err(map_lua)?.to_string())),
            other => Err(anyhow!(
                "input render node: `{key}` must be a string, got {}",
                other.type_name()
            )),
        }
    };
    let flag = |key: &str| -> Result<bool> {
        match tbl.raw_get::<Value>(key).map_err(map_lua)? {
            Value::Nil => Ok(false),
            Value::Boolean(b) => Ok(b),
            other => Err(anyhow!(
                "input render node: `{key}` must be a boolean, got {}",
                other.type_name()
            )),
        }
    };
    let int = |key: &str, lo: i64, hi: i64| -> Result<Option<i64>> {
        match tbl.raw_get::<Value>(key).map_err(map_lua)? {
            Value::Nil => Ok(None),
            Value::Integer(n) if (lo..=hi).contains(&n) => Ok(Some(n)),
            Value::Number(n) if n.fract() == 0.0 && (lo as f64..=hi as f64).contains(&n) => {
                Ok(Some(n as i64))
            }
            other => Err(anyhow!(
                "input render node: `{key}` must be an integer {lo} to {hi}, got {}",
                match other {
                    Value::Integer(n) => n.to_string(),
                    Value::Number(n) => n.to_string(),
                    other => other.type_name().to_string(),
                }
            )),
        }
    };
    if tbl.raw_get::<Value>("id").map_err(map_lua)?.is_nil() {
        return Err(anyhow!("input render node needs an `id`"));
    }
    let history = string("history")?;
    if let Some(name) = &history {
        let ok = (1..=64).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.-".contains(&b));
        if !ok {
            return Err(anyhow!(
                "input render node: `history` is {name:?}, expected 1..64 of a-z 0-9 _ . -"
            ));
        }
    }
    let one_line = |key: &str| -> Result<Option<String>> {
        Ok(string(key)?.map(|s| crate::render_tree::sanitize_text(&s).replace(['\n', '\r'], " ")))
    };
    let max_bytes = int(
        "max_bytes",
        1,
        crate::runtime::win_input::MAX_FIELD_BYTES as i64,
    )?
    .map_or(default_input_max_bytes(), |n| n as usize);
    let default = string("default")?.map(|s| {
        let mut s = crate::runtime::paste::normalize_paste(&s);
        s.truncate(s.floor_char_boundary(max_bytes));
        s
    });
    Ok(InputNode {
        id: None,
        default,
        prompt: one_line("prompt")?,
        placeholder: one_line("placeholder")?,
        multiline: flag("multiline")?,
        min_height: int("min_height", 1, 64)?.map_or(default_input_min_height(), |n| n as u16),
        max_height: int("max_height", 1, 64)?.map_or(default_input_max_height(), |n| n as u16),
        focus: flag("focus")?,
        history,
        secret: flag("secret")?,
        max_bytes,
        style: string("style")?,
        prompt_style: string("prompt_style")?,
        placeholder_style: string("placeholder_style")?,
    })
}

/// The fields a `scroll` node takes.
const SCROLL_KEYS: &[&str] = &["kind", "id", "offset", "child", "children"];

/// A `scroll` node: `child`, or `children` stacked as a vstack, clipped to
/// the node's rect from `offset` down. Strict: an unknown field or a wrong
/// type is an error naming it.
fn scroll_node_from_table(tbl: &Table) -> Result<crate::render_tree::ScrollNode> {
    use crate::render_tree::{ScrollNode, StackNode};
    for pair in tbl.pairs::<Value, Value>() {
        let (key, _) = pair.map_err(map_lua)?;
        let known = match &key {
            Value::String(k) => {
                let k = k.to_str().map_err(map_lua)?;
                let k: &str = &k;
                // `src` is the tag the surface hook wrapper sets on a node
                // it drew, for a later /inspect. No field of the node.
                k == "src" || SCROLL_KEYS.contains(&k)
            }
            _ => false,
        };
        if !known {
            return Err(anyhow!(
                "scroll render node: unknown field {} (fields: {})",
                match key {
                    Value::String(k) => format!("{:?}", k.to_string_lossy()),
                    other => other.type_name().to_string(),
                },
                SCROLL_KEYS[1..].join(", ")
            ));
        }
    }
    let offset: u16 = match tbl.raw_get::<Value>("offset").map_err(map_lua)? {
        Value::Nil => 0,
        Value::Integer(n) if (0..=i64::from(u16::MAX)).contains(&n) => n as u16,
        Value::Number(n) if n.fract() == 0.0 && (0.0..=f64::from(u16::MAX)).contains(&n) => {
            n as u16
        }
        other => {
            return Err(anyhow!(
                "scroll render node: `offset` must be an integer 0 to 65535, got {}",
                match other {
                    Value::Integer(n) => n.to_string(),
                    Value::Number(n) => n.to_string(),
                    other => other.type_name().to_string(),
                }
            ));
        }
    };
    let child = match tbl.raw_get::<Value>("child").map_err(map_lua)? {
        Value::Nil => None,
        value => Some(render_node_from_lua_value(value)?),
    };
    let children = lua_value_to_render_children(tbl.raw_get("children").ok())?;
    let child = match (child, children.is_empty()) {
        (Some(node), true) => node,
        (None, false) => RenderNode::VStack(StackNode {
            id: None,
            children,
            gap: 0,
            constraints: Vec::new(),
        }),
        (Some(_), false) => {
            return Err(anyhow!(
                "scroll render node takes `child` or `children`, not both"
            ));
        }
        (None, true) => {
            return Err(anyhow!("scroll render node needs a `child` or `children`"));
        }
    };
    Ok(ScrollNode {
        id: None,
        offset,
        child: Box::new(child),
    })
}

const PICKER_KEYS: &[&str] = &["kind", "id", "picker"];

/// A `picker_query`, `picker_list` or `picker_preview` node: one view of an
/// open native picker. Strict: an unknown field or a wrong type is an error
/// naming it.
fn picker_node_from_table(tbl: &Table) -> Result<crate::render_tree::PickerNode> {
    for pair in tbl.pairs::<Value, Value>() {
        let (key, _) = pair.map_err(map_lua)?;
        let known = match &key {
            Value::String(k) => {
                let k = k.to_str().map_err(map_lua)?;
                let k: &str = &k;
                // `src` is the tag the surface hook wrapper sets on a node
                // it drew, for a later /inspect. No field of the node.
                k == "src" || PICKER_KEYS.contains(&k)
            }
            _ => false,
        };
        if !known {
            return Err(anyhow!(
                "picker render node: unknown field {} (fields: {})",
                match key {
                    Value::String(k) => format!("{:?}", k.to_string_lossy()),
                    other => other.type_name().to_string(),
                },
                PICKER_KEYS[1..].join(", ")
            ));
        }
    }
    let picker = match tbl.raw_get::<Value>("picker").map_err(map_lua)? {
        Value::String(s) => s.to_str().map_err(map_lua)?.to_string(),
        Value::Nil => {
            return Err(anyhow!(
                "picker render node needs a `picker`, the id rb.ui.picker.open returned"
            ));
        }
        other => {
            return Err(anyhow!(
                "picker render node: `picker` must be a string, got {}",
                other.type_name()
            ));
        }
    };
    if picker.is_empty() || picker.len() > MAX_NODE_ID || picker.chars().any(char::is_control) {
        return Err(anyhow!(
            "picker render node: `picker` must be 1 to {MAX_NODE_ID} bytes without control characters, got {picker:?}"
        ));
    }
    Ok(crate::render_tree::PickerNode { id: None, picker })
}

/// How deep a tree's `children` may nest. A table that holds itself would
/// otherwise never end.
const MAX_TREE_DEPTH: usize = 32;

/// A tree node: `label`, `children`, `open` (default true) and `style`, which
/// styles the label. The label is a string or a span table.
fn tree_node_from_table(tbl: &Table, depth: usize) -> Result<crate::render_tree::TreeNode> {
    use crate::render_tree::{TextNode, TreeNode};
    if depth > MAX_TREE_DEPTH {
        return Err(anyhow!(
            "tree render node nests deeper than {MAX_TREE_DEPTH} levels"
        ));
    }
    let style: Option<String> = tbl.raw_get::<Option<String>>("style").ok().flatten();
    let mut label = match tbl.raw_get::<Value>("label").map_err(map_lua)? {
        Value::String(s) => TextNode {
            fg: None,
            bg: None,
            id: None,
            text: s.to_str().map_err(map_lua)?.to_string(),
            style: None,
            min_width: None,
            caret: false,
        },
        Value::Table(span) => {
            let (fg, bg) = span_colors(&span)?;
            TextNode {
                id: None,
                text: span
                    .raw_get::<Option<String>>("text")
                    .map_err(map_lua)?
                    .unwrap_or_default(),
                style: span.raw_get::<Option<String>>("style").map_err(map_lua)?,
                fg,
                bg,
                min_width: None,
                caret: span_caret(&span),
            }
        }
        Value::Nil => TextNode {
            fg: None,
            bg: None,
            id: None,
            text: String::new(),
            style: None,
            min_width: None,
            caret: false,
        },
        other => {
            return Err(anyhow!(
                "tree label must be a string or a span table, got {:?}",
                other.type_name()
            ));
        }
    };
    if style.is_some() {
        label.style = style;
    }
    let expanded = tbl
        .raw_get::<Option<bool>>("open")
        .map_err(map_lua)?
        .unwrap_or(true);
    let mut children = Vec::new();
    match tbl.raw_get::<Value>("children").map_err(map_lua)? {
        Value::Nil => {}
        Value::Table(list) => {
            for entry in list.sequence_values::<Value>() {
                match entry.map_err(map_lua)? {
                    Value::Table(child) => children.push(tree_node_from_table(&child, depth + 1)?),
                    other => {
                        return Err(anyhow!(
                            "tree children must be tree nodes, got {:?}",
                            other.type_name()
                        ));
                    }
                }
            }
        }
        other => {
            return Err(anyhow!(
                "tree children must be a table, got {:?}",
                other.type_name()
            ));
        }
    }
    Ok(TreeNode {
        id: node_id(tbl)?,
        label,
        children,
        expanded,
    })
}

/// Parse a float dimension from a Lua value. Accepts a number (`40` cells),
/// a percentage string (`"50%"`) or cell string (`"40"`), or a table with a
/// `percent`/`cells` key. Missing or unrecognized values fall back to the
/// `FloatDim` default (50%).
fn float_dim_from_lua(tbl: &Table, key: &str) -> Result<crate::render_tree::FloatDim> {
    use crate::render_tree::FloatDim;
    match tbl.raw_get::<Value>(key).map_err(map_lua)? {
        Value::Integer(i) => Ok(FloatDim::Cells(i.max(0) as u16)),
        Value::Number(n) => Ok(FloatDim::Cells(n.max(0.0) as u16)),
        Value::String(s) => {
            let raw = s.to_str().map_err(map_lua)?;
            let trimmed = raw.trim();
            if let Some(pct) = trimmed.strip_suffix('%') {
                Ok(FloatDim::Percent(pct.trim().parse::<u16>().unwrap_or(50)))
            } else {
                Ok(FloatDim::Cells(trimmed.parse::<u16>().unwrap_or(0)))
            }
        }
        Value::Table(t) => {
            if let Some(p) = t.raw_get::<Option<u64>>("percent").ok().flatten() {
                Ok(FloatDim::Percent(p.min(u16::MAX as u64) as u16))
            } else if let Some(c) = t.raw_get::<Option<u64>>("cells").ok().flatten() {
                Ok(FloatDim::Cells(c.min(u16::MAX as u64) as u16))
            } else {
                Ok(FloatDim::default())
            }
        }
        _ => Ok(FloatDim::default()),
    }
}

/// A span table's color words (`fg`/`bg`), the vocabulary of
/// [`super::parse_specs::parse_color_string`]: `#rrggbb`, a name or
/// `ansi:N`, painted over the named style.
fn span_colors(tbl: &Table) -> Result<(Option<String>, Option<String>)> {
    let word = |key: &str| -> Result<Option<String>> {
        match tbl.raw_get::<Value>(key).map_err(map_lua)? {
            Value::Nil => Ok(None),
            Value::String(s) => {
                let word = s.to_str().map_err(map_lua)?.to_string();
                super::parse_specs::parse_color_string(&word).map_err(|e| anyhow!("{e}"))?;
                Ok(Some(word))
            }
            other => Err(anyhow!(
                "span {key} must be a color word (#rrggbb, a name or ansi:N), got {:?}",
                other.type_name()
            )),
        }
    };
    Ok((word("fg")?, word("bg")?))
}

/// Whether a span says it is a text field's caret (`caret = true`).
fn span_caret(span: &mlua::Table) -> bool {
    span.raw_get::<Option<bool>>("caret")
        .ok()
        .flatten()
        .unwrap_or(false)
}

fn lua_value_to_text_nodes(v: Value) -> Result<Vec<crate::render_tree::TextNode>> {
    use crate::render_tree::TextNode;
    match v {
        Value::Table(tbl) => {
            let mut nodes = Vec::new();
            for entry in tbl.sequence_values::<Value>() {
                let entry_val = entry.map_err(map_lua)?;
                match entry_val {
                    Value::Table(span_tbl) => {
                        let text: String = span_tbl
                            .raw_get::<Option<String>>("text")
                            .ok()
                            .flatten()
                            .unwrap_or_default();
                        let style: Option<String> =
                            span_tbl.raw_get::<Option<String>>("style").ok().flatten();
                        let min_width: Option<u16> = span_tbl
                            .raw_get::<Option<u64>>("min_width")
                            .ok()
                            .flatten()
                            .map(|v| v as u16);
                        let (fg, bg) = span_colors(&span_tbl)?;
                        nodes.push(TextNode {
                            id: node_id(&span_tbl)?,
                            text,
                            style,
                            fg,
                            bg,
                            min_width,
                            caret: span_caret(&span_tbl),
                        });
                    }
                    Value::String(s) => {
                        nodes.push(TextNode {
                            fg: None,
                            bg: None,
                            id: None,
                            text: s.to_str().map_err(map_lua)?.to_string(),
                            style: None,
                            min_width: None,
                            caret: false,
                        });
                    }
                    _ => {}
                }
            }
            Ok(nodes)
        }
        Value::Nil => Ok(Vec::new()),
        _ => Ok(Vec::new()),
    }
}

fn lua_value_to_render_children(v: Option<Value>) -> Result<Vec<RenderNode>> {
    match v {
        None | Some(Value::Nil) => Ok(Vec::new()),
        Some(Value::Table(tbl)) => {
            let mut children = Vec::new();
            for entry in tbl.sequence_values::<Value>() {
                let child_val = entry.map_err(map_lua)?;
                children.push(render_node_from_lua_value(child_val)?);
            }
            Ok(children)
        }
        Some(other) => Err(anyhow!(
            "children must be a table, got {:?}",
            other.type_name()
        )),
    }
}

/// Parse a stack's `constraints` field: a list of strings, each `"grow:N"`,
/// `"fixed:N"`, or `"percent:N"` (bare `"grow"` = `Grow(1)`). Nil/absent
/// yields an empty vec, which renders as the legacy even split.
fn lua_value_to_stack_constraints(
    v: Option<Value>,
) -> Result<Vec<crate::render_tree::StackConstraint>> {
    match v {
        None | Some(Value::Nil) => Ok(Vec::new()),
        Some(Value::Table(tbl)) => {
            let mut out = Vec::new();
            for entry in tbl.sequence_values::<Value>() {
                let val = entry.map_err(map_lua)?;
                let raw = match val {
                    Value::String(s) => s.to_str().map_err(map_lua)?.to_string(),
                    other => {
                        return Err(anyhow!(
                            "stack constraint must be a string like \"grow:1\"/\"fixed:12\"/\"percent:30\", got {:?}",
                            other.type_name()
                        ));
                    }
                };
                out.push(raw.parse().map_err(|e: String| anyhow!(e))?);
            }
            Ok(out)
        }
        Some(other) => Err(anyhow!(
            "constraints must be a table, got {:?}",
            other.type_name()
        )),
    }
}

// ---------------------------------------------------------------------------
// Segment render from Lua
// ---------------------------------------------------------------------------

pub(super) fn segment_render_from_lua_value(v: Value) -> Result<SegmentRender> {
    segment_render_of(v, true)
}

/// One render, and when `with_forms`, the smaller forms it lists in `forms`.
/// A form never lists forms of its own.
fn segment_render_of(v: Value, with_forms: bool) -> Result<SegmentRender> {
    match v {
        Value::Table(tbl) => {
            let mut text: String = tbl
                .raw_get::<Option<String>>("text")
                .ok()
                .flatten()
                .unwrap_or_default();
            let style: Option<String> = tbl.raw_get::<Option<String>>("style").ok().flatten();
            let mut spans = Vec::new();
            if let Some(list) = tbl.raw_get::<Option<Table>>("spans").ok().flatten() {
                for entry in list.sequence_values::<Table>() {
                    let entry = entry.map_err(map_lua)?;
                    let part: String = entry
                        .raw_get::<Option<String>>("text")
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    let part_style = entry.raw_get::<Option<String>>("style").ok().flatten();
                    spans.push((part, part_style));
                }
                // The plain text of a segment drawn in parts is their sum. A
                // `text` that says something else is an edit of the node a
                // hook took from `ctx.default()`: the parts no longer
                // describe it, so the text stands and they go.
                let sum: String = spans.iter().map(|(t, _)| t.as_str()).collect();
                if text.is_empty() || text == sum {
                    text = sum;
                } else {
                    spans.clear();
                    // The forms described the segment the render made, not
                    // the text a hook put in its place.
                    return Ok(SegmentRender {
                        text,
                        style,
                        icon: tbl.raw_get::<Option<String>>("icon").ok().flatten(),
                        min_width: tbl
                            .raw_get::<Option<u64>>("min_width")
                            .ok()
                            .flatten()
                            .map(|v| v as u16),
                        spans,
                        forms: Vec::new(),
                        outlasts: Vec::new(),
                    });
                }
            }
            let icon: Option<String> = tbl.raw_get::<Option<String>>("icon").ok().flatten();
            let min_width: Option<u16> = tbl
                .raw_get::<Option<u64>>("min_width")
                .ok()
                .flatten()
                .map(|v| v as u16);
            let mut forms = Vec::new();
            if with_forms && let Some(list) = tbl.raw_get::<Option<Table>>("forms").ok().flatten() {
                for entry in list.sequence_values::<Value>() {
                    forms.push(segment_render_of(entry.map_err(map_lua)?, false)?);
                }
            }
            let mut outlasts = Vec::new();
            if with_forms
                && let Some(list) = tbl.raw_get::<Option<Table>>("outlasts").ok().flatten()
            {
                for id in list.sequence_values::<String>() {
                    outlasts.push(id.map_err(map_lua)?);
                }
            }
            Ok(SegmentRender {
                text,
                style,
                icon,
                min_width,
                spans,
                forms,
                outlasts,
            })
        }
        Value::String(s) => Ok(SegmentRender {
            text: s.to_str().map_err(map_lua)?.to_string(),
            ..SegmentRender::default()
        }),
        Value::Nil => Ok(SegmentRender::default()),
        other => Err(anyhow!(
            "segment render must return a table or string, got {:?}",
            other.type_name()
        )),
    }
}

// ---------------------------------------------------------------------------
// Command result from Lua
// ---------------------------------------------------------------------------

pub(super) fn command_result_from_lua_value(v: Value) -> Result<CommandResult> {
    match v {
        Value::Nil => Ok(CommandResult::None),
        Value::Table(tbl) => {
            let kind: String = tbl
                .raw_get::<Option<String>>("kind")
                .ok()
                .flatten()
                .unwrap_or_default();
            match kind.as_str() {
                "ipc" | "ipc_request" => {
                    let request_type: String = tbl
                        .raw_get::<Option<String>>("type")
                        .ok()
                        .flatten()
                        .ok_or_else(|| anyhow!("ipc command result missing request type"))?;
                    let mut payload = match lua_value_to_json_serde(Value::Table(tbl))? {
                        serde_json::Value::Object(map) => map,
                        _ => serde_json::Map::new(),
                    };
                    payload.remove("kind");
                    payload.remove("type");
                    let mut request = serde_json::Map::new();
                    if matches!(request_type.as_str(), "ListProviders" | "Shutdown") {
                        return Ok(CommandResult::Ipc(serde_json::Value::String(request_type)));
                    }
                    request.insert(request_type, serde_json::Value::Object(payload));
                    Ok(CommandResult::Ipc(serde_json::Value::Object(request)))
                }
                "ui_action" => {
                    let action: String = tbl
                        .raw_get::<Option<String>>("action")
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    Ok(CommandResult::UiAction(action))
                }
                "modal" => {
                    let json = lua_value_to_json_serde(Value::Table(tbl))?;
                    Ok(CommandResult::Modal(json))
                }
                "notice" => {
                    let json = lua_value_to_json_serde(Value::Table(tbl))?;
                    notice_from_json(json)
                }
                _ => {
                    // Generic table: treat as Ipc payload.
                    let json = lua_value_to_json_serde(Value::Table(tbl))?;
                    Ok(CommandResult::Ipc(json))
                }
            }
        }
        other => Err(anyhow!(
            "command result must be a table or nil, got {:?}",
            other.type_name()
        )),
    }
}

/// The fields that make a `notice` result structured. A result with only
/// `text` is the plain line it always was.
const STRUCTURED_NOTICE_FIELDS: [&str; 6] =
    ["command", "title", "status", "lines", "table", "sections"];

/// `{ kind = "notice", text? , command?, title?, status?, lines?, table?,
/// sections? }` as a command result.
fn notice_from_json(json: serde_json::Value) -> Result<CommandResult> {
    let serde_json::Value::Object(mut fields) = json else {
        return Ok(CommandResult::Notice(String::new()));
    };
    let text = fields
        .remove("text")
        .and_then(|t| t.as_str().map(str::to_string));
    if !STRUCTURED_NOTICE_FIELDS
        .iter()
        .any(|key| fields.contains_key(*key))
    {
        return Ok(CommandResult::Notice(text.unwrap_or_default()));
    }
    if let Some(text) = text.filter(|t| !t.is_empty()) {
        let mut lines = vec![serde_json::Value::String(text)];
        if let Some(serde_json::Value::Array(rest)) = fields.remove("lines") {
            lines.extend(rest);
        }
        fields.insert("lines".into(), serde_json::Value::Array(lines));
    }
    let block = command_notice_from_fields(fields)?;
    Ok(CommandResult::Report(block))
}

/// The `command_notice` block a notice table stands for: the fields a
/// command's answer carries, as `rb.ui.transcript.report` takes them and as
/// the msg layer's claim hears them (`node`). `text`, when present, becomes
/// the first line.
pub fn command_notice_block(
    json: serde_json::Value,
) -> Result<rb_schema::transcript::ContentBlock> {
    let serde_json::Value::Object(fields) = json else {
        return Err(anyhow!("the block is a table of fields"));
    };
    // A block already made (the claim's `node`, a serialized block) passes
    // through as it is; a notice result (no `type` of its own) is built.
    if fields.get("type").and_then(|t| t.as_str()) == Some("command_notice") {
        return serde_json::from_value::<rb_schema::transcript::ContentBlock>(
            serde_json::Value::Object(fields),
        )
        .map_err(|e| anyhow!("command_notice block: {e}"));
    }
    let mut fields = fields;
    let text = fields
        .remove("text")
        .and_then(|t| t.as_str().map(str::to_string));
    if let Some(text) = text.filter(|t| !t.is_empty()) {
        let mut lines = vec![serde_json::Value::String(text)];
        if let Some(serde_json::Value::Array(rest)) = fields.remove("lines") {
            lines.extend(rest);
        }
        fields.insert("lines".into(), serde_json::Value::Array(lines));
    }
    command_notice_from_fields(fields)
}

/// The shared tail of the two paths above: drop the fields that are not the
/// block's, turn an empty table into an absent list, and deserialize.
fn command_notice_from_fields(
    mut fields: serde_json::Map<String, serde_json::Value>,
) -> Result<rb_schema::transcript::ContentBlock> {
    fields.remove("kind");
    fields.remove("event");
    // Lua cannot tell an empty list from an empty table.
    for key in ["lines", "table", "sections"] {
        if fields
            .get(key)
            .is_some_and(|v| v.as_object().is_some_and(|o| o.is_empty()))
        {
            fields.remove(key);
        }
    }
    fields.insert("type".into(), "command_notice".into());
    serde_json::from_value::<rb_schema::transcript::ContentBlock>(serde_json::Value::Object(fields))
        .map_err(|e| anyhow!("notice result: {e}"))
}

#[cfg(test)]
mod src_tests {
    use super::*;
    use crate::render_tree::RenderNode;

    fn tagged(lua: &mlua::Lua, src: mlua::Value) -> Result<RenderNode> {
        let table = lua.create_table().unwrap();
        table.set("text", "x").unwrap();
        table.set("src", src).unwrap();
        render_node_from_lua_value(Value::Table(table))
    }

    fn src_of(node: RenderNode) -> Option<String> {
        match node {
            RenderNode::Tagged(t) => Some(t.src),
            _ => None,
        }
    }

    #[test]
    fn a_long_src_is_cut_on_a_char_boundary_not_refused() {
        let lua = mlua::Lua::new();
        let long = "é".repeat(100);
        let src = src_of(tagged(&lua, Value::String(lua.create_string(&long).unwrap())).unwrap())
            .expect("tagged");
        assert!(src.len() <= MAX_NODE_SRC && !src.is_empty());
        assert!(long.starts_with(&src));
    }

    #[test]
    fn control_characters_are_stripped_from_src() {
        let lua = mlua::Lua::new();
        let value = Value::String(lua.create_string("a\u{1b}[31mb\n").unwrap());
        assert_eq!(
            src_of(tagged(&lua, value).unwrap()).as_deref(),
            Some("a[31mb")
        );
    }

    #[test]
    fn a_src_that_is_not_a_string_or_is_empty_is_ignored() {
        let lua = mlua::Lua::new();
        assert!(src_of(tagged(&lua, Value::Integer(7)).unwrap()).is_none());
        assert!(src_of(tagged(&lua, Value::Boolean(true)).unwrap()).is_none());
        let empty = Value::String(lua.create_string("\u{7}").unwrap());
        assert!(src_of(tagged(&lua, empty).unwrap()).is_none());
    }
}
