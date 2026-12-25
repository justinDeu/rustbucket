//! `rb.ui.text`, `rb.ui.markdown` and `rb.ui.highlight`.
//!
//! Rust does the measuring, parsing and tokenizing. The UI stdlib decides how
//! any of it looks: it picks the styles, the glyphs and the layout.

use crate::{highlight, markdown, text};
use mlua::{Lua, LuaSerdeExt, Table, Value};

pub(super) fn register(lua: &Lua, ui: &Table) -> mlua::Result<()> {
    ui.set("text", text_namespace(lua)?)?;
    ui.set("markdown", markdown_namespace(lua)?)?;
    ui.set("highlight", highlight_namespace(lua)?)?;
    static PRELOAD: std::sync::Once = std::sync::Once::new();
    PRELOAD.call_once(highlight::preload);
    Ok(())
}

fn wrap_mode(opts: Option<Table>) -> mlua::Result<text::WrapMode> {
    let mode = match opts {
        Some(opts) => opts.get::<Option<String>>("mode")?,
        None => None,
    };
    Ok(match mode.as_deref() {
        Some("char") => text::WrapMode::Char,
        _ => text::WrapMode::Word,
    })
}

fn text_namespace(lua: &Lua) -> mlua::Result<Table> {
    let ns = lua.create_table()?;

    ns.set(
        "graphemes",
        lua.create_function(|_, s: mlua::LuaString| {
            use unicode_segmentation::UnicodeSegmentation;
            Ok(s.to_str()?
                .graphemes(true)
                .map(str::to_owned)
                .collect::<Vec<_>>())
        })?,
    )?;

    // rb.ui.text.width(s): display width in terminal cells.
    ns.set(
        "width",
        lua.create_function(|_, s: mlua::LuaString| Ok(text::width(&s.to_str()?)))?,
    )?;

    // Lua's string.sub takes one-based inclusive byte positions. Count the
    // bytes of the original pieces, since lowercasing can change their size.
    ns.set(
        "search_ranges",
        lua.create_function(|_, (s, query): (mlua::LuaString, mlua::LuaString)| {
            let mut ranges = Vec::new();
            let mut offset = 0;
            for (piece, hit) in
                rb_client::view::search::split_text_matches(&s.to_str()?, &query.to_str()?)
            {
                if hit {
                    ranges.push([offset + 1, offset + piece.len()]);
                }
                offset += piece.len();
            }
            Ok(ranges)
        })?,
    )?;

    // rb.ui.text.ellipsize(s, max [, from_start]): `s` cut to `max` cells with
    // a `…` where text was left out. `from_start` cuts the front instead, so
    // the end of a path stays. A negative `max` is no room, as 0 is: what is
    // left after margins on a terminal narrower than they are.
    ns.set(
        "ellipsize",
        lua.create_function(
            |_, (s, max, from_start): (mlua::LuaString, i64, Option<bool>)| {
                let s = s.to_str()?;
                let max = usize::try_from(max).unwrap_or(0);
                Ok(if from_start.unwrap_or(false) {
                    text::ellipsize_start(&s, max)
                } else {
                    text::ellipsize(&s, max)
                })
            },
        )?,
    )?;

    // rb.ui.text.hash(s, upto): integer cache key for a string, or for its
    // first `upto` bytes.
    ns.set(
        "hash",
        lua.create_function(|_, (s, upto): (mlua::LuaString, Option<usize>)| {
            let bytes = s.as_bytes();
            let end = upto.map_or(bytes.len(), |n| n.min(bytes.len()));
            Ok(text::hash(&bytes[..end]))
        })?,
    )?;

    // rb.ui.text.wrap(spans, width, opts): wrap styled spans into rows.
    // `spans` is a list of strings or `{text, style}` tables. `opts.mode` is
    // "word" (default) or "char". `opts.hang` indents the rows that continue
    // a line by that many cells. Returns a list of rows, each a list of
    // `{text, style}` spans, and a list with each row's display width.
    ns.set(
        "wrap",
        lua.create_function(|lua, (spans, width, opts): (Table, usize, Option<Table>)| {
            let hang = match &opts {
                Some(opts) => opts.get::<Option<usize>>("hang")?.unwrap_or(0),
                None => 0,
            };
            let mode = wrap_mode(opts)?;
            let mut texts: Vec<mlua::LuaString> = Vec::new();
            let mut styles: Vec<Value> = Vec::new();
            for value in spans.sequence_values::<Value>() {
                match value? {
                    Value::String(s) => {
                        texts.push(s);
                        styles.push(Value::Nil);
                    }
                    Value::Table(t) => {
                        let s = t
                            .get::<Option<mlua::LuaString>>("text")?
                            .map_or_else(|| lua.create_string(""), Ok)?;
                        texts.push(s);
                        styles.push(t.get::<Value>("style")?);
                    }
                    _ => {}
                }
            }
            let borrowed = texts
                .iter()
                .map(|s| s.to_str())
                .collect::<mlua::Result<Vec<_>>>()?;
            let input: Vec<(&str, usize)> = borrowed
                .iter()
                .enumerate()
                .map(|(i, s)| (&**s, i))
                .collect();
            let rows = text::wrap_hanging(&input, width, mode, hang);
            let out = lua.create_table_with_capacity(rows.len(), 0)?;
            let widths = lua.create_table_with_capacity(rows.len(), 0)?;
            for (r, (row, row_width)) in rows.into_iter().enumerate() {
                widths.raw_set(r + 1, row_width)?;
                let row_tbl = lua.create_table_with_capacity(row.len(), 0)?;
                for (s, seg) in row.into_iter().enumerate() {
                    let span = lua.create_table_with_capacity(0, 2)?;
                    span.set("text", seg.text)?;
                    if !matches!(styles[seg.tag], Value::Nil) {
                        span.set("style", styles[seg.tag].clone())?;
                    }
                    row_tbl.raw_set(s + 1, span)?;
                }
                out.raw_set(r + 1, row_tbl)?;
            }
            Ok((out, widths))
        })?,
    )?;

    // rb.ui.text.wrap_plain(text, width, opts): the rows of one string.
    ns.set(
        "wrap_plain",
        lua.create_function(
            |lua, (s, width, opts): (mlua::LuaString, usize, Option<Table>)| {
                let mode = wrap_mode(opts)?;
                let rows = text::wrap_plain(&s.to_str()?, width, mode);
                lua.create_sequence_from(rows)
            },
        )?,
    )?;

    // rb.ui.text.wrap_input(text, width): the rows the main input box wraps
    // `text` into (`input_layout::wrap`): a break at the last space that
    // fits, inside a word wider than a row, and at each newline. Always at
    // least one row. A card's own input draws these, so it wraps as the
    // input does.
    ns.set(
        "wrap_input",
        lua.create_function(|lua, (s, width): (mlua::LuaString, usize)| {
            let s = s.to_str()?;
            let rows = crate::input_layout::wrap(&s, width);
            lua.create_sequence_from(rows.iter().map(|row| s[row.start..row.end].to_string()))
        })?,
    )?;

    Ok(ns)
}

fn markdown_namespace(lua: &Lua) -> mlua::Result<Table> {
    let ns = lua.create_table()?;

    type Shared = std::sync::Arc<std::sync::Mutex<crate::runtime::diagrams::Cache>>;
    ns.set(
        "diagram_health",
        lua.create_function(|lua, ()| {
            let shared = lua.app_data_ref::<Shared>().expect("UI diagram state");
            Ok(shared.lock().unwrap().health())
        })?,
    )?;
    ns.set(
        "diagram",
        lua.create_function(|lua, (lang, source, width): (String, String, u16)| {
            use crate::runtime::diagrams::Preview;
            let shared = lua.app_data_ref::<Shared>().expect("UI diagram state");
            let Some((id, preview)) = shared.lock().unwrap().get(&lang, &source) else {
                return Ok(None);
            };
            let out = lua.create_table()?;
            out.set("handle", crate::runtime::diagrams::handle(&lang, &source))?;
            match preview {
                Preview::Evicted => out.set("message", "Open /diagrams to render again")?,
                Preview::Loading => out.set("message", "Rendering…")?,
                Preview::Failed(e) => out.set("message", e)?,
                Preview::Text(text) => out.set("text", text)?,
                Preview::Picture(pic) => {
                    let rows = shared.lock().unwrap().rows(width, &pic);
                    out.set("rows", rows)?;
                    out.set("id", id)?;
                }
            }
            Ok(Some(out))
        })?,
    )?;
    // rb.ui.markdown.parse(text, from): blocks of `text[from..]` (a 0-based
    // byte offset, default 0), each with a `hash` of its source. `stable` is
    // how many leading blocks can no longer change as text is appended and
    // `next` is the offset to pass as `from` next time.
    ns.set(
        "parse",
        lua.create_function(|lua, (src, from): (mlua::LuaString, Option<usize>)| {
            let parsed = markdown::parse(&src.to_str()?, from.unwrap_or(0));
            let blocks = lua.create_table_with_capacity(parsed.blocks.len(), 0)?;
            for (i, parsed_block) in parsed.blocks.iter().enumerate() {
                let value = lua.to_value(&parsed_block.block)?;
                if let Value::Table(tbl) = &value {
                    tbl.set("hash", parsed_block.hash)?;
                }
                blocks.raw_set(i + 1, value)?;
            }
            let out = lua.create_table_with_capacity(0, 3)?;
            out.set("blocks", blocks)?;
            out.set("stable", parsed.stable)?;
            out.set("next", parsed.next)?;
            Ok(out)
        })?,
    )?;

    Ok(ns)
}

fn tokens_to_lua(lua: &Lua, lines: Vec<Vec<highlight::Token>>) -> mlua::Result<Table> {
    let out = lua.create_table_with_capacity(lines.len(), 0)?;
    for (l, line) in lines.into_iter().enumerate() {
        let line_tbl = lua.create_table_with_capacity(line.len(), 0)?;
        for (t, token) in line.into_iter().enumerate() {
            let tok = lua.create_table_with_capacity(0, 2)?;
            tok.set("text", token.text)?;
            if let Some(group) = token.group {
                tok.set("group", group)?;
            }
            line_tbl.raw_set(t + 1, tok)?;
        }
        out.raw_set(l + 1, line_tbl)?;
    }
    Ok(out)
}

fn highlight_namespace(lua: &Lua) -> mlua::Result<Table> {
    let ns = lua.create_table()?;

    // rb.ui.highlight.lines(lang, code, from): one token list per line, each
    // token `{text, group}` (`group` is absent for plain text). nil when
    // `lang` is unknown. Resumes from the previous call when `code` extends
    // it. With `from` (1-based) only the lines from there on come back, so a
    // growing block asks for its new lines only.
    ns.set(
        "lines",
        lua.create_function(
            |lua, (lang, code, from): (String, mlua::LuaString, Option<usize>)| {
                match highlight::highlight_from(
                    &lang,
                    &code.to_str()?,
                    from.unwrap_or(1).saturating_sub(1),
                ) {
                    Some(lines) => Ok(Value::Table(tokens_to_lua(lua, lines)?)),
                    None => Ok(Value::Nil),
                }
            },
        )?,
    )?;

    // rb.ui.highlight.stream(lang, lines): highlight separate lines as one
    // stream without the resume cache.
    ns.set(
        "stream",
        lua.create_function(|lua, (lang, lines): (String, Vec<String>)| {
            let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
            match highlight::highlight_lines(&lang, &refs) {
                Some(out) => Ok(Value::Table(tokens_to_lua(lua, out)?)),
                None => Ok(Value::Nil),
            }
        })?,
    )?;

    // rb.ui.highlight.language(lang): the grammar name, or nil for unknown
    // and plain-text languages.
    ns.set(
        "language",
        lua.create_function(|_, lang: String| Ok(highlight::canonical(&lang)))?,
    )?;

    // rb.ui.highlight.language_for_path(path): the grammar name for a file.
    ns.set(
        "language_for_path",
        lua.create_function(|_, path: String| Ok(highlight::language_for_path(&path)))?,
    )?;

    Ok(ns)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ellipsize_takes_a_negative_width_as_no_room() -> mlua::Result<()> {
        let lua = Lua::new();
        let cut = text_namespace(&lua)?.get::<mlua::Function>("ellipsize")?;
        for from_start in [false, true] {
            let none = cut.call::<String>(("some text", 0, from_start))?;
            assert_eq!(cut.call::<String>(("some text", -4, from_start))?, none);
        }
        Ok(())
    }

    #[test]
    fn search_ranges_use_lua_byte_offsets_in_the_original_text() -> mlua::Result<()> {
        let lua = Lua::new();
        let find = text_namespace(&lua)?.get::<mlua::Function>("search_ranges")?;
        let ranges = |text: &str, query: &str| find.call::<Vec<[usize; 2]>>((text, query));
        assert_eq!(ranges("界Éé", "é")?, [[4, 5], [6, 7]]);
        assert_eq!(ranges("K and K", "k")?, [[1, 3], [9, 9]]);
        assert!(ranges("text", "")?.is_empty());
        assert!(ranges("text", "missing")?.is_empty());
        Ok(())
    }
}
