//! `rb.ui.*` namespace registration functions.
//!
//! Extracted from `lua/mod.rs` (pure movement + de-dup). Each
//! `register_*_namespace` fn wires the Lua-callable methods for one `rb.ui`
//! sub-table; the repeated `lua.create_function(..)?` + `table.set(..)?`
//! boilerplate is collapsed behind the `set_lua_fn` helper from the parent.

use super::*;

// ---------------------------------------------------------------------------
// rb.ui.layout
// ---------------------------------------------------------------------------

pub(super) fn register_layout_namespace(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let layout_tbl = lua.create_table()?;

    // rb.ui.layout.register(id, spec)
    // The claimant of the higher rank holds the id, so a layout the user's
    // file replaced before the plugin registered it stays the user's.
    {
        let reg = registries.layouts.clone();
        let cbs = registries.callbacks.clone();
        let regs = registries.clone();
        set_lua_fn(
            lua,
            &layout_tbl,
            "register",
            move |lua, (id, tbl): (String, Table)| {
                let spec = lua_table_to_layout_spec(lua, &id, &tbl, &cbs).map_err(rt_err)?;
                let install = || {
                    reg.lock()
                        .map_err(lock_err)?
                        .register(spec)
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))
                };
                if regs.loaded.load(std::sync::atomic::Ordering::SeqCst) {
                    return install();
                }
                regs.claimed(lua, "layout", &id, "layout", false, install)
            },
        )?;
    }

    // rb.ui.layout.replace(id, spec)
    {
        let reg = registries.layouts.clone();
        let cbs = registries.callbacks.clone();
        let regs = registries.clone();
        set_lua_fn(
            lua,
            &layout_tbl,
            "replace",
            move |lua, (id, tbl): (String, Table)| {
                let spec = lua_table_to_layout_spec(lua, &id, &tbl, &cbs).map_err(rt_err)?;
                let install = || {
                    reg.lock()
                        .map_err(lock_err)?
                        .replace(spec)
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))
                };
                if regs.loaded.load(std::sync::atomic::Ordering::SeqCst) {
                    return install();
                }
                regs.claimed(lua, "layout", &id, "layout", true, install)
            },
        )?;
    }

    // rb.ui.layout.patch(id, patch) — best-effort deep merge
    {
        let reg = registries.layouts.clone();
        let cbs = registries.callbacks.clone();
        set_lua_fn(
            lua,
            &layout_tbl,
            "patch",
            move |lua, (id, tbl): (String, Table)| {
                let spec = lua_table_to_layout_spec(lua, &id, &tbl, &cbs).map_err(rt_err)?;
                reg.lock()
                    .map_err(lock_err)?
                    .replace(spec)
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                Ok(())
            },
        )?;
    }

    // rb.ui.layout.activate(id) — select the layout `draw()` solves.
    {
        let reg = registries.layouts.clone();
        set_lua_fn(lua, &layout_tbl, "activate", move |_, id: String| {
            reg.lock()
                .map_err(lock_err)?
                .activate(&id)
                .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
            Ok(())
        })?;
    }

    // rb.ui.layout.active()
    {
        let reg = registries.layouts.clone();
        set_lua_fn(lua, &layout_tbl, "active", move |_, ()| {
            Ok(reg.lock().map_err(lock_err)?.active().to_string())
        })?;
    }

    // rb.ui.layout.list()
    {
        let reg = registries.layouts.clone();
        set_lua_fn(lua, &layout_tbl, "list", move |lua, ()| {
            let rows = lua.create_table()?;
            for (i, spec) in reg.lock().map_err(lock_err)?.entries().enumerate() {
                let row = lua.create_table()?;
                row.set("id", spec.id.as_str())?;
                row.set("owner", spec.source.as_str())?;
                rows.set(i + 1, row)?;
            }
            Ok(rows)
        })?;
    }

    // rb.ui.layout.clear()
    {
        let reg = registries.layouts.clone();
        let regs = registries.clone();
        set_lua_fn(lua, &layout_tbl, "clear", move |_, ()| {
            reg.lock().map_err(lock_err)?.clear();
            regs.claims.lock().map_err(lock_err)?.release_kind("layout");
            Ok(())
        })?;
    }

    ui.set("layout", layout_tbl)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// rb.ui.panel
// ---------------------------------------------------------------------------

pub(super) fn register_panel_namespace(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let panel_tbl = lua.create_table()?;

    // rb.ui.panel.register(id, spec)
    {
        let reg = registries.panels.clone();
        let cbs = registries.callbacks.clone();
        let regs = registries.clone();
        set_lua_fn(
            lua,
            &panel_tbl,
            "register",
            move |lua, (id, tbl): (String, Table)| {
                // Claim before parsing: the spec's callbacks are keyed by id,
                // and a claimant that loses must not replace the holder's.
                regs.claimed(lua, "panel", &id, "panel", false, || {
                    let spec = staged(lua, &cbs, |cbs| {
                        lua_table_to_panel_spec(lua, &id, &tbl, cbs)
                    })?;
                    reg.lock().map_err(lock_err)?.replace(spec);
                    Ok(())
                })
            },
        )?;
    }

    // rb.ui.panel.replace(id, spec)
    {
        let reg = registries.panels.clone();
        let cbs = registries.callbacks.clone();
        let regs = registries.clone();
        set_lua_fn(
            lua,
            &panel_tbl,
            "replace",
            move |lua, (id, tbl): (String, Table)| {
                regs.claimed(lua, "panel", &id, "panel", true, || {
                    let spec = staged(lua, &cbs, |cbs| {
                        lua_table_to_panel_spec(lua, &id, &tbl, cbs)
                    })?;
                    reg.lock().map_err(lock_err)?.replace(spec);
                    Ok(())
                })
            },
        )?;
    }

    // rb.ui.panel.patch(id, patch) — replaces, mirroring layout.patch
    {
        let reg = registries.panels.clone();
        let cbs = registries.callbacks.clone();
        let regs = registries.clone();
        set_lua_fn(
            lua,
            &panel_tbl,
            "patch",
            move |lua, (id, tbl): (String, Table)| {
                regs.claimed(lua, "panel", &id, "panel", true, || {
                    let spec = staged(lua, &cbs, |cbs| {
                        lua_table_to_panel_spec(lua, &id, &tbl, cbs)
                    })?;
                    reg.lock().map_err(lock_err)?.replace(spec);
                    Ok(())
                })
            },
        )?;
    }

    // rb.ui.panel.disable(id)
    {
        let reg = registries.panels.clone();
        set_lua_fn(lua, &panel_tbl, "disable", move |_, id: String| {
            reg.lock().map_err(lock_err)?.disable(&id);
            Ok(())
        })?;
    }

    // rb.ui.panel.list()
    {
        let reg = registries.panels.clone();
        set_lua_fn(lua, &panel_tbl, "list", move |lua, ()| {
            let rows = lua.create_table()?;
            for (i, panel) in reg.lock().map_err(lock_err)?.listing().iter().enumerate() {
                let row = lua.create_table()?;
                row.set("id", panel.id.as_str())?;
                row.set("owner", panel.owner.as_str())?;
                if let Some(by) = &panel.replaced_by {
                    row.set("replaced_by", by.as_str())?;
                }
                rows.set(i + 1, row)?;
            }
            Ok(rows)
        })?;
    }

    // rb.ui.panel.clear()
    {
        let reg = registries.panels.clone();
        let regs = registries.clone();
        set_lua_fn(lua, &panel_tbl, "clear", move |_, ()| {
            reg.lock().map_err(lock_err)?.clear();
            regs.claims.lock().map_err(lock_err)?.release_kind("panel");
            Ok(())
        })?;
    }

    ui.set("panel", panel_tbl)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// rb.ui.statusline
// ---------------------------------------------------------------------------

/// One entry of `rb.opt.ui.statusline.segments`, as the table the option
/// holds it in.
fn segment_overrides(table: &Table) -> mlua::Result<super::statusline_layout::SegmentOverrides> {
    let word = |key: &str| -> mlua::Result<Option<String>> {
        match table.raw_get::<Value>(key)? {
            Value::Nil => Ok(None),
            Value::String(s) => Ok(Some(s.to_str()?.to_string())),
            other => Err(mlua::Error::RuntimeError(format!(
                "segments override {key:?} must be a string, got {:?}",
                other.type_name()
            ))),
        }
    };
    Ok(super::statusline_layout::SegmentOverrides {
        style: word("style")?,
        prefix: word("prefix")?,
        suffix: word("suffix")?,
        hide: table.raw_get::<Option<bool>>("hide")?.unwrap_or(false),
        min_width: table.raw_get::<Option<u64>>("min_width")?.map(|v| v as u16),
    })
}

/// Run one statusline segment. The segment's render is the built-in of the
/// `statusline.segment` hook (key = the segment's id, the vm the state), so
/// a hook decorates it, hides it with `false` or replaces it; `hide` in the
/// options drops it before anything runs. `None` when no segment has that
/// name or it renders no text.
fn render_segment(
    lua: &Lua,
    registries: &UiRegistries,
    segments: &BTreeMap<String, StatuslineSegmentSpec>,
    name: &str,
    state: &Value,
    width: u16,
    over: Option<&super::statusline_layout::SegmentOverrides>,
) -> mlua::Result<Option<super::statusline_layout::Seg>> {
    let Some(seg) = segments.get(name) else {
        return Ok(None);
    };
    if over.is_some_and(|over| over.hide) {
        return Ok(None);
    }
    let func: mlua::Function = {
        let locked = registries.callbacks.lock().map_err(lock_err)?;
        let key = locked.get(&seg.callback_id).ok_or_else(|| {
            mlua::Error::RuntimeError(format!(
                "statusline segment '{}' callback '{}' not found",
                name, seg.callback_id
            ))
        })?;
        lua.registry_value(key)?
    };
    let rendered = crate::surface::call_hook(
        lua,
        registries,
        "statusline.segment",
        name,
        state.clone(),
        Some(func),
        width,
    )?;
    let seg_render = match rendered {
        Value::Nil | Value::Boolean(false) => return Ok(None),
        other => segment_render_from_lua_value(other).map_err(rt_err)?,
    };
    Ok(Some(
        super::statusline_layout::build_seg(
            name,
            seg_render,
            over,
            &format!("ui.statusline.seg.{name}"),
        )
        .map_err(rt_err)?,
    ))
}

/// Read the `rb.opt.ui.statusline` line options the composition applies:
/// the powerline separators, the edge padding and the per-segment overrides.
/// The values may be functions; `surface_opt` runs them with the state.
fn line_options(
    lua: &Lua,
    registries: &UiRegistries,
    state: &Value,
) -> mlua::Result<super::statusline_layout::LineStyle> {
    use super::statusline_layout::LineStyle;

    let opt =
        |key: &str| crate::surface::surface_opt(lua, registries, "statusline", key, state.clone());
    let separators = match opt("separators")? {
        Value::Table(tbl) => {
            let word = |key: &str| -> mlua::Result<Option<String>> {
                match tbl.raw_get::<Value>(key)? {
                    Value::Nil | Value::Boolean(false) => Ok(None),
                    Value::String(s) => {
                        // An empty glyph counts as unset: that side keeps
                        // the text separator.
                        let word = s.to_str()?;
                        Ok((!word.is_empty()).then(|| word.to_string()))
                    }
                    other => Err(mlua::Error::RuntimeError(format!(
                        "separators.{key} must be a glyph string, got {:?}",
                        other.type_name()
                    ))),
                }
            };
            (word("left")?, word("right")?)
        }
        _ => (None, None),
    };
    let padding = match opt("padding")? {
        Value::Integer(n) => n.clamp(0, 8) as usize,
        _ => 1,
    };
    let mut segments = std::collections::HashMap::new();
    if let Value::Table(tbl) = opt("segments")? {
        for entry in tbl.pairs::<String, Table>() {
            let (id, over) = entry?;
            segments.insert(id, segment_overrides(&over)?);
        }
    }
    Ok(LineStyle {
        separator: String::new(),
        sep_style: Some("ui.statusline.sep"),
        powerline_left: separators.0,
        powerline_right: separators.1,
        padding,
        segments,
    })
}

pub(super) fn register_statusline_namespace(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let sl_tbl = lua.create_table()?;

    // rb.ui.statusline.register(id, spec)
    {
        let reg = registries.statusline.clone();
        let regs = registries.clone();
        set_lua_fn(
            lua,
            &sl_tbl,
            "register",
            move |lua, (id, tbl): (String, Table)| {
                let spec = lua_table_to_statusline_spec(&tbl).map_err(rt_err)?;
                if !regs.claim_slot(lua, "statusline", &id, "statusline", false)? {
                    return Ok(());
                }
                reg.lock().map_err(lock_err)?.register_composition(id, spec);
                Ok(())
            },
        )?;
    }

    // rb.ui.statusline.patch(id, patch)
    {
        let reg = registries.statusline.clone();
        set_lua_fn(
            lua,
            &sl_tbl,
            "patch",
            move |_, (id, tbl): (String, Table)| {
                let spec = lua_table_to_statusline_patch(&tbl).map_err(rt_err)?;
                let present = [
                    tbl.contains_key("left")?,
                    tbl.contains_key("center")?,
                    tbl.contains_key("right")?,
                    tbl.contains_key("separator")?,
                ];
                reg.lock()
                    .map_err(lock_err)?
                    .patch_composition(&id, spec, present)
                    .map_err(rt_err)?;
                Ok(())
            },
        )?;
    }

    // rb.ui.statusline.segment(id, spec)
    {
        let reg = registries.statusline.clone();
        let cbs = registries.callbacks.clone();
        let regs = registries.clone();
        set_lua_fn(
            lua,
            &sl_tbl,
            "segment",
            move |lua, (id, tbl): (String, Table)| {
                if !regs.claim_slot(lua, "statusline segment", &id, "segment", false)? {
                    return Ok(());
                }
                let label: String = tbl
                    .get::<Option<String>>("label")
                    .unwrap_or_default()
                    .unwrap_or_else(|| id.clone());

                let render_fn: mlua::Function = tbl.get("render").map_err(|_| {
                    mlua::Error::RuntimeError(format!(
                        "statusline.segment('{}').render must be a function",
                        id
                    ))
                })?;
                let callback_id = format!("statusline.segment.{id}.render");
                let key = lua.create_registry_value(render_fn)?;
                cbs.lock()
                    .map_err(lock_err)?
                    .insert(callback_id.clone(), key);

                let spec = StatuslineSegmentSpec { label, callback_id };
                reg.lock().map_err(lock_err)?.register_segment(id, spec);
                Ok(())
            },
        )?;
    }

    // rb.ui.statusline.render(id, state [, width]) -> RenderNode
    // Composes registered segments into a node for Lua panels. Segments that
    // render no text are skipped. With a width the result is one line with
    // the groups aligned (see `statusline_layout`), the powerline separators
    // coloured from the neighbouring segments' backgrounds. Without one it
    // is an hstack of one line per group.
    {
        let sl_reg = registries.statusline.clone();
        let regs = registries.clone();
        set_lua_fn(
            lua,
            &sl_tbl,
            "render",
            move |lua, (id, state, width): (String, Value, Option<u16>)| {
                use super::statusline_layout::{Seg, Side, compose, group_pieces};

                let (spec, segments) = {
                    let locked = sl_reg.lock().map_err(lock_err)?;
                    let spec = locked.get_composition(&id).cloned().ok_or_else(|| {
                        mlua::Error::RuntimeError(format!("statusline '{}' not found", id))
                    })?;
                    let segments = locked.segments.clone();
                    (spec, segments)
                };

                let mut line = line_options(lua, &regs, &state)?;
                line.separator = spec.separator;

                let render_group = |names: &[String]| -> mlua::Result<Vec<Seg>> {
                    let mut out = Vec::new();
                    for name in names {
                        let over = line.segments.get(name);
                        if let Some(seg) = render_segment(
                            lua,
                            &regs,
                            &segments,
                            name,
                            &state,
                            width.unwrap_or(0),
                            over,
                        )? && !seg.text.is_empty()
                        {
                            out.push(seg);
                        }
                    }
                    Ok(out)
                };

                let left = render_group(&spec.left)?;
                let center = render_group(&spec.center)?;
                let right = render_group(&spec.right)?;

                // A separator painted from the segments it sits between:
                // each piece's style resolves (one cached theme lookup) to
                // the background the glyph takes, the line's own background
                // standing in for a side that has none.
                let themes = regs.themes.lock().map_err(lock_err)?;
                let line_bg = themes
                    .resolve_style("ui.statusline.bg")
                    .bg
                    .map(|color| themes.color_word(&color));
                let bg_of = |style: &Option<String>| -> Option<String> {
                    style
                        .as_deref()
                        .and_then(|name| themes.resolve_style(name).bg)
                        .map(|color| themes.color_word(&color))
                        .or_else(|| line_bg.clone())
                };

                let span_table = |piece: &super::statusline_layout::Piece| -> mlua::Result<Table> {
                    let span = lua.create_table()?;
                    span.set("text", piece.text.as_str())?;
                    if let Some(style) = &piece.style {
                        span.set("style", style.as_str())?;
                    }
                    if let Some(fg) = &piece.fg {
                        span.set("fg", fg.as_str())?;
                    }
                    if let Some(bg) = &piece.bg {
                        span.set("bg", bg.as_str())?;
                    }
                    Ok(span)
                };
                let line_table = |pieces: &[super::statusline_layout::Piece],
                                  align: &str|
                 -> mlua::Result<Table> {
                    let node = lua.create_table()?;
                    node.set("kind", "line")?;
                    node.set("style", "ui.statusline.bg")?;
                    node.set("align", align)?;
                    let spans = lua.create_table()?;
                    for (i, piece) in pieces.iter().enumerate() {
                        spans.set(i + 1, span_table(piece)?)?;
                    }
                    node.set("spans", spans)?;
                    Ok(node)
                };

                if let Some(width) = width {
                    let pieces = compose(left, center, right, &line, &bg_of, usize::from(width));
                    return Ok(Value::Table(line_table(&pieces, "left")?));
                }

                let children = lua.create_table()?;
                let mut next = 1;
                // Each group sits at its own side of the share it gets.
                let groups = [
                    (left, Side::Left, "left"),
                    (center, Side::Left, "center"),
                    (right, Side::Right, "right"),
                ];
                for (i, (group, side, align)) in groups.into_iter().enumerate() {
                    // The first group stays even when empty, so the node has
                    // a child to draw.
                    if group.is_empty() && i > 0 {
                        continue;
                    }
                    let pieces = group_pieces(&group, &line, side, &bg_of);
                    children.set(next, line_table(&pieces, align)?)?;
                    next += 1;
                }
                let node = lua.create_table()?;
                node.set("kind", "hstack")?;
                node.set("children", children)?;
                Ok(Value::Table(node))
            },
        )?;
    }

    // rb.ui.statusline.segment_render(name, state [, width]) -> { text, style } | nil
    // One registered segment, drawn the way the default line draws it: its
    // hook chain, its option overrides and its `ui.statusline.seg.<id>` base
    // group included. A statusline panel a user replaced calls this to keep
    // the stdlib's own `git` and `jobs` segments (detached head, live count)
    // and place them itself. nil when the segment is unknown, hidden or has
    // nothing to show.
    {
        let sl_reg = registries.statusline.clone();
        let regs = registries.clone();
        set_lua_fn(
            lua,
            &sl_tbl,
            "segment_render",
            move |lua, (name, state, width): (String, Value, Option<u16>)| {
                let segments = sl_reg.lock().map_err(lock_err)?.segments.clone();
                let line = line_options(lua, &regs, &state)?;
                let over = line.segments.get(&name);
                let Some(seg) = render_segment(
                    lua,
                    &regs,
                    &segments,
                    &name,
                    &state,
                    width.unwrap_or(0),
                    over,
                )?
                else {
                    return Ok(Value::Nil);
                };
                if seg.text.is_empty() {
                    return Ok(Value::Nil);
                }
                let out = lua.create_table()?;
                out.set("text", seg.text)?;
                if let Some(style) = seg.style {
                    out.set("style", style)?;
                }
                if !seg.parts.is_empty() {
                    let spans = lua.create_table()?;
                    for (i, part) in seg.parts.iter().enumerate() {
                        let span = lua.create_table()?;
                        span.set("text", part.text.as_str())?;
                        if let Some(style) = &part.style {
                            span.set("style", style.as_str())?;
                        }
                        if let Some(fg) = &part.fg {
                            span.set("fg", fg.as_str())?;
                        }
                        if let Some(bg) = &part.bg {
                            span.set("bg", bg.as_str())?;
                        }
                        spans.set(i + 1, span)?;
                    }
                    out.set("spans", spans)?;
                }
                Ok(Value::Table(out))
            },
        )?;
    }

    ui.set("statusline", sl_tbl)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// rb.ui.renderer
// ---------------------------------------------------------------------------

pub(super) fn register_renderer_namespace(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let rend_tbl = lua.create_table()?;
    {
        let reg = registries.renderers.clone();
        set_lua_fn(lua, &rend_tbl, "generation", move |_, ()| {
            Ok(reg.lock().map_err(lock_err)?.generation())
        })?;
    }

    // rb.ui.renderer.register(id, spec)
    {
        let reg = registries.renderers.clone();
        let cbs = registries.callbacks.clone();
        let regs = registries.clone();
        set_lua_fn(
            lua,
            &rend_tbl,
            "register",
            move |lua, (id, tbl): (String, Table)| {
                // Claim before parsing: the spec's callbacks are keyed by id,
                // and a claimant that loses must not replace the holder's. A
                // higher rank that holds the id makes this a no-op, not a
                // duplicate.
                regs.claimed(lua, "renderer", &id, "renderer", false, || {
                    let spec = staged(lua, &cbs, |cbs| {
                        lua_table_to_renderer_spec(lua, &id, &tbl, cbs)
                    })?;
                    reg.lock().map_err(lock_err)?.replace(spec);
                    Ok(())
                })
            },
        )?;
    }

    // rb.ui.renderer.replace(id, spec)
    {
        let reg = registries.renderers.clone();
        let cbs = registries.callbacks.clone();
        let regs = registries.clone();
        set_lua_fn(
            lua,
            &rend_tbl,
            "replace",
            move |lua, (id, tbl): (String, Table)| {
                regs.claimed(lua, "renderer", &id, "renderer", true, || {
                    let spec = staged(lua, &cbs, |cbs| {
                        lua_table_to_renderer_spec(lua, &id, &tbl, cbs)
                    })?;
                    reg.lock().map_err(lock_err)?.replace(spec);
                    Ok(())
                })
            },
        )?;
    }

    // rb.ui.renderer.disable(id)
    {
        let reg = registries.renderers.clone();
        set_lua_fn(lua, &rend_tbl, "disable", move |_, id: String| {
            reg.lock().map_err(lock_err)?.disable(&id);
            Ok(())
        })?;
    }

    // rb.ui.renderer.render(kind, block, ctx) — Lua-callable helper.
    // Looks up renderer by `"content." .. kind` (or full id) and invokes it.
    {
        let reg = registries.renderers.clone();
        let cbs = registries.callbacks.clone();
        set_lua_fn(
            lua,
            &rend_tbl,
            "render",
            move |lua, (kind, block, ctx): (String, Value, Value)| {
                // Resolve renderer id.
                let renderer_id = if kind.starts_with("content.") {
                    kind.clone()
                } else {
                    format!("content.{kind}")
                };
                let callback_id = {
                    let locked = reg.lock().map_err(lock_err)?;
                    locked
                        .get(&renderer_id)
                        .filter(|spec| spec.enabled && !locked.is_disabled(&renderer_id))
                        .and_then(|spec| spec.callback_id.clone())
                };
                match callback_id {
                    Some(cb_id) => {
                        let locked_cbs = cbs.lock().map_err(lock_err)?;
                        let key = locked_cbs.get(&cb_id).ok_or_else(|| {
                            mlua::Error::RuntimeError(format!(
                                "renderer '{}' callback '{}' not found",
                                renderer_id, cb_id
                            ))
                        })?;
                        let func: mlua::Function = lua.registry_value(key)?;
                        drop(locked_cbs);
                        let result: Value = func.call::<Value>((block, ctx))?;
                        Ok(result)
                    }
                    None => {
                        let block_json = lua_value_to_json_serde(block).map_err(rt_err)?;
                        let summary = block_json.get("summary").and_then(|value| value.as_str());
                        let fallback = crate::recovery::unknown_block_node(
                            summary,
                            &serde_json::to_string(&block_json)
                                .unwrap_or_else(|_| "{}".to_string()),
                        );
                        render_node_to_lua_value(lua, &fallback)
                    }
                }
            },
        )?;
    }

    set_lua_fn(
        lua,
        &rend_tbl,
        "height",
        |_, (node, width): (Value, u16)| {
            let node = render_node_from_lua_value(node).map_err(rt_err)?;
            crate::render_tree::validate_render_tree(&node, &Default::default())
                .map_err(|e| rt_err(e.into()))?;
            Ok(crate::runtime::render::preferred_height(&node, width))
        },
    )?;
    ui.set("renderer", rend_tbl)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// rb.ui.keymap
// ---------------------------------------------------------------------------

// Drop the function callbacks of `slots`: out of the keymap's side table,
// the callback table, and the action registry an observation binding filled.
// Each lock is taken and dropped on its own; none is held with another.
fn release_keymap_fns(
    regs: &UiRegistries,
    slots: impl IntoIterator<Item = (ClaimOwner, KeyBindingKey)>,
) -> mlua::Result<()> {
    for (owner, key) in slots {
        let id = regs.keymap_fns.lock().map_err(lock_err)?.take(&owner, &key);
        if let Some(id) = id {
            regs.callbacks.lock().map_err(lock_err)?.remove(&id);
            regs.actions.lock().map_err(lock_err)?.remove(&id);
        }
    }
    Ok(())
}

pub(super) fn register_keymap_namespace(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let km_tbl = lua.create_table()?;

    // rb.ui.keymap.set(mode, key, action, opts?)
    // Claims the slot at the caller's rank. A taken slot is not an error: the
    // claimant of the highest rank holds it at freeze. The action may be a
    // Lua function, at load or from a callback after it: the keymap keeps it
    // under a callback id of its own, and a later `set` or an `unset` on the
    // slot releases it.
    {
        let reg = registries.keymaps.clone();
        let regs = registries.clone();
        let roots = registries.plugin_roots.clone();
        set_lua_fn(
            lua,
            &km_tbl,
            "set",
            move |lua, (mode, key, action, opts): (String, String, Value, Option<Table>)| {
                let who = "rb.ui.keymap.set";
                let seq =
                    parse_lua_key(&key).map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                let (context, desc, observation) = keymap_opts(opts.as_ref(), who)?;
                let owner = ClaimOwner::of_call(lua, &roots);
                let key = KeyBindingKey {
                    mode,
                    context,
                    sequence: seq,
                };
                let (ui_action, name) = match action {
                    Value::Function(f) => {
                        let id = format!("keymap.{}", regs.effects.next_id());
                        regs.callbacks
                            .lock()
                            .map_err(lock_err)?
                            .register(lua, id.clone(), f)?;
                        if let Err(e) = reg.lock().map_err(lock_err)?.set(
                            owner.clone(),
                            key.clone(),
                            UiAction::LuaCallback {
                                callback_id: id.clone(),
                            },
                            "lua function".to_string(),
                            desc.clone(),
                        ) {
                            // Nothing will name the callback.
                            regs.callbacks.lock().map_err(lock_err)?.remove(&id);
                            return Err(mlua::Error::RuntimeError(e.to_string()));
                        }
                        if !reg.lock().map_err(lock_err)?.holds(&owner, &key) {
                            // A clear of a stronger owner swallowed the claim,
                            // so nothing will ever name the callback.
                            regs.callbacks.lock().map_err(lock_err)?.remove(&id);
                            return Ok(());
                        }
                        if observation {
                            // What `allowed_in_observation` looks for: a
                            // child's read-only view grants no other Lua.
                            regs.actions.lock().map_err(lock_err)?.replace(
                                crate::actions::ActionSpec {
                                    description: desc.clone().unwrap_or_default(),
                                    action: UiAction::LuaCallback {
                                        callback_id: id.clone(),
                                    },
                                    id: id.clone(),
                                    palette: false,
                                    source: owner.key(),
                                    observation: true,
                                },
                            );
                        }
                        release_keymap_fns(&regs, [(owner.clone(), key.clone())])?;
                        regs.keymap_fns
                            .lock()
                            .map_err(lock_err)?
                            .put(owner, key, id);
                        return Ok(());
                    }
                    named => {
                        let name = action_label(&named);
                        let ui_action = lua_value_to_ui_action(&named).map_err(rt_err)?;
                        super::keys::check_renamed(&ui_action)
                            .map_err(|e| mlua::Error::RuntimeError(format!("{who}: {e}")))?;
                        (ui_action, name)
                    }
                };
                reg.lock()
                    .map_err(lock_err)?
                    .set(owner.clone(), key.clone(), ui_action, name, desc)
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                // A re-set over this owner's function binding retires it.
                release_keymap_fns(&regs, [(owner, key)])?;
                Ok(())
            },
        )?;
    }

    // rb.ui.keymap.unset(mode, key, opts?)
    // Claims the slot as empty at the caller's rank.
    {
        let reg = registries.keymaps.clone();
        let regs = registries.clone();
        let roots = registries.plugin_roots.clone();
        set_lua_fn(
            lua,
            &km_tbl,
            "unset",
            move |lua, (mode, key, opts): (String, String, Option<Table>)| {
                let seq =
                    parse_lua_key(&key).map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                let (context, _, _) = keymap_opts(opts.as_ref(), "rb.ui.keymap.unset")?;
                let owner = ClaimOwner::of_call(lua, &roots);
                let key = KeyBindingKey {
                    mode,
                    context,
                    sequence: seq,
                };
                reg.lock()
                    .map_err(lock_err)?
                    .unset(
                        owner.clone(),
                        &key.mode,
                        key.sequence.clone(),
                        key.context.clone(),
                    )
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                release_keymap_fns(&regs, [(owner, key)])?;
                Ok(())
            },
        )?;
    }

    // The two forms `set` and `unset` replace are gone, not documented
    // bindings. Calling one names the replacement, where an absent field
    // would only say "attempt to call a nil value".
    {
        let meta = lua.create_table()?;
        let gone = lua.create_function(|lua, (_, key): (Value, String)| {
            let new = match key.as_str() {
                "replace" => "set",
                "disable" => "unset",
                _ => return Ok(Value::Nil),
            };
            let message = format!(
                "rb.ui.keymap.{key} is gone: use rb.ui.keymap.{new}. A binding takes its slot by \
                 the rank of the file or plugin that sets it, so nothing needs to replace or \
                 disable what another owner bound"
            );
            Ok(Value::Function(lua.create_function(
                move |_, _: mlua::MultiValue| {
                    Err::<(), _>(mlua::Error::RuntimeError(message.clone()))
                },
            )?))
        })?;
        meta.set("__index", gone)?;
        km_tbl.set_metatable(Some(meta))?;
    }

    // rb.ui.keymap.lookup(mode, action) -> { "ctrl-p", ... }
    // The keys now bound to `action` in `mode`, as a person reads them. Empty
    // when nothing is bound, so a screen that names a key can leave it out
    // after the user unbinds it, and shows the new key after a rebind.
    {
        let reg = registries.keymaps.clone();
        set_lua_fn(
            lua,
            &km_tbl,
            "lookup",
            move |lua, (mode, action): (String, Value)| {
                let wanted = serde_json::to_value(lua_value_to_ui_action(&action).map_err(rt_err)?)
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                let locked = reg.lock().map_err(lock_err)?;
                let mut keys = Vec::new();
                for binding in locked.bindings() {
                    if binding.key.mode == mode
                        && binding.key.context.is_none()
                        && serde_json::to_value(&binding.action).ok().as_ref() == Some(&wanted)
                    {
                        keys.push(display_key_sequence(&binding.key.sequence));
                    }
                }
                lua.create_sequence_from(keys)
            },
        )?;
    }

    // rb.ui.keymap.clear(mode?)
    // Without a mode, every claim of a lower rank goes except those of the
    // modal modes (search, codeblock). With one, that mode's.
    {
        let reg = registries.keymaps.clone();
        let regs = registries.clone();
        let roots = registries.plugin_roots.clone();
        set_lua_fn(lua, &km_tbl, "clear", move |lua, mode: Option<String>| {
            let owner = ClaimOwner::of_call(lua, &roots);
            reg.lock().map_err(lock_err)?.clear(owner, mode.as_deref());
            // The function bindings whose claims clear dropped go with them.
            let slots = regs.keymap_fns.lock().map_err(lock_err)?.slots();
            let gone: Vec<_> = {
                let keymaps = reg.lock().map_err(lock_err)?;
                slots
                    .into_iter()
                    .filter(|(o, k)| !keymaps.holds(o, k))
                    .collect()
            };
            release_keymap_fns(&regs, gone)?;
            Ok(())
        })?;
    }

    // rb.ui.keymap.list()
    // One row per slot somebody claimed: the winner and who it shadows.
    {
        let reg = registries.keymaps.clone();
        set_lua_fn(lua, &km_tbl, "list", move |lua, ()| {
            let rows = lua.create_table()?;
            for (i, slot) in reg.lock().map_err(lock_err)?.slots().iter().enumerate() {
                let row = lua.create_table()?;
                row.set("mode", slot.key.mode.as_str())?;
                row.set("key", slot.key.sequence.notation())?;
                if let Some(context) = &slot.key.context {
                    row.set("context", context.as_str())?;
                }
                if let Some(action) = &slot.action {
                    row.set("action", action.as_str())?;
                }
                row.set("owner", slot.winner.key())?;
                if let Some(desc) = &slot.desc {
                    row.set("desc", desc.as_str())?;
                }
                let shadowed = lua.create_table()?;
                for (j, (owner, action)) in slot.shadowed.iter().enumerate() {
                    let entry = lua.create_table()?;
                    entry.set("owner", owner.key())?;
                    if let Some(action) = action {
                        entry.set("action", action.as_str())?;
                    }
                    shadowed.set(j + 1, entry)?;
                }
                row.set("shadowed", shadowed)?;
                rows.set(i + 1, row)?;
            }
            Ok(rows)
        })?;
    }

    ui.set("keymap", km_tbl)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// rb.ui.command
// ---------------------------------------------------------------------------

/// The owner's commands (`/selfdev`, `/swap`, `/monitor`) belong to the
/// runtime's `ui` component: no other claimant registers or replaces them,
/// none takes an alias, and no command takes their names as aliases. The
/// host runs them from the line the owner typed.
fn guard_owner_commands(
    lua: &Lua,
    regs: &UiRegistries,
    who: &str,
    name: &str,
    spec: &Table,
) -> mlua::Result<()> {
    let aliases: Vec<String> = match spec.get::<Option<Table>>("aliases")? {
        Some(list) => list
            .sequence_values::<String>()
            .collect::<mlua::Result<_>>()?,
        None => Vec::new(),
    };
    if let Some(alias) = aliases
        .iter()
        .find(|alias| crate::runtime::is_owner_command(alias))
    {
        return Err(mlua::Error::RuntimeError(format!(
            "{who}: '{alias}' is the owner's command: no alias may take its name"
        )));
    }
    if !crate::runtime::is_owner_command(name) {
        return Ok(());
    }
    if !aliases.is_empty() {
        return Err(mlua::Error::RuntimeError(format!(
            "{who}: /{name} is the owner's command and takes no aliases"
        )));
    }
    // The runtime's `ui` component, bundled, or loaded from disk by
    // `rustbucket plugin test`. A plugin of that name takes the whole UI's
    // place, so it is the owner's own install.
    if crate::claims::ClaimOwner::of_call(lua, &regs.plugin_roots).plugin_name() != Some("ui") {
        return Err(mlua::Error::RuntimeError(format!(
            "{who}: /{name} is the owner's command: only the runtime defines it"
        )));
    }
    Ok(())
}

pub(super) fn register_command_namespace(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let cmd_tbl = lua.create_table()?;

    // rb.ui.command.register(name, spec)
    {
        let reg = registries.commands.clone();
        let cbs = registries.callbacks.clone();
        let regs = registries.clone();
        set_lua_fn(
            lua,
            &cmd_tbl,
            "register",
            move |lua, (name, tbl): (String, Table)| {
                guard_owner_commands(lua, &regs, "rb.ui.command.register", &name, &tbl)?;
                // Claim before parsing: the spec's callbacks are keyed by
                // name, and a claimant that loses must not replace the
                // holder's.
                regs.claimed(lua, "command", &name, "command", false, || {
                    let spec = staged(lua, &cbs, |cbs| {
                        lua_table_to_command_spec(lua, &name, &tbl, cbs)
                    })?;
                    install_command(lua, &regs, &reg, spec)
                })
            },
        )?;
    }

    // rb.ui.command.replace(name, spec)
    {
        let reg = registries.commands.clone();
        let cbs = registries.callbacks.clone();
        let regs = registries.clone();
        set_lua_fn(
            lua,
            &cmd_tbl,
            "replace",
            move |lua, (name, tbl): (String, Table)| {
                guard_owner_commands(lua, &regs, "rb.ui.command.replace", &name, &tbl)?;
                regs.claimed(lua, "command", &name, "command", true, || {
                    let spec = staged(lua, &cbs, |cbs| {
                        lua_table_to_command_spec(lua, &name, &tbl, cbs)
                    })?;
                    install_command(lua, &regs, &reg, spec)
                })
            },
        )?;
    }

    // rb.ui.command.disable(name)
    {
        let reg = registries.commands.clone();
        set_lua_fn(lua, &cmd_tbl, "disable", move |_, name: String| {
            reg.lock()
                .map_err(lock_err)?
                .disable(&name)
                .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
            Ok(())
        })?;
    }

    // rb.ui.command.list() — the enabled palette commands, by name.
    {
        let reg = registries.commands.clone();
        set_lua_fn(lua, &cmd_tbl, "list", move |lua, ()| {
            let rows = lua.create_table()?;
            let commands = reg.lock().map_err(lock_err)?;
            for (i, spec) in commands.palette_entries().into_iter().enumerate() {
                let row = lua.create_table()?;
                row.set("name", spec.name.as_str())?;
                row.set("description", spec.description.as_str())?;
                row.set("source", spec.source.as_str())?;
                if let Some(group) = &spec.group {
                    row.set("group", group.as_str())?;
                }
                row.set("offline_only", spec.offline_only)?;
                row.set("usage", spec.usage())?;
                let aliases = lua.create_table()?;
                for (j, alias) in spec.aliases.iter().enumerate() {
                    aliases.set(j + 1, alias.as_str())?;
                }
                row.set("aliases", aliases)?;
                let args = lua.create_table()?;
                for (j, arg) in spec.args.iter().enumerate() {
                    let entry = lua.create_table()?;
                    entry.set("name", arg.name.as_str())?;
                    entry.set("required", arg.required)?;
                    if let Some(description) = &arg.description {
                        entry.set("description", description.as_str())?;
                    }
                    args.set(j + 1, entry)?;
                }
                row.set("args", args)?;
                if let Some(hint) = &spec.arg_hint {
                    row.set("arg_hint", hint.as_str())?;
                }
                rows.set(i + 1, row)?;
            }
            Ok(rows)
        })?;
    }

    ui.set("command", cmd_tbl)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// rb.ui.input
// ---------------------------------------------------------------------------

/// Fold a presentation table — the merged geometry keys of the state the
/// panel draws — over the base `rb.opt.ui.input` options. Keys the table
/// leaves out keep the base; values of the wrong shape keep it too.
fn merge_presentation(
    base: &crate::input_layout::InputOptions,
    table: &Table,
) -> mlua::Result<crate::input_layout::InputOptions> {
    use crate::input_layout::InputPadding;

    let mut merged = base.clone();
    if let Some(border) = table.get::<Option<String>>("border")?
        && !border.is_empty()
    {
        merged.border = border;
    }
    if let Some(prompt) = table.get::<Option<String>>("prompt")? {
        merged.prompt = prompt;
    }
    if let Some(hints) = table.get::<Option<bool>>("footer_hints")? {
        merged.footer_hints = hints;
    }
    if let Some(padding) = table.get::<Option<Table>>("padding")? {
        let mut sides = InputPadding::default();
        if let Some(left) = padding.get::<Option<u16>>("left")? {
            sides.left = left.min(16);
        }
        if let Some(right) = padding.get::<Option<u16>>("right")? {
            sides.right = right.min(16);
        }
        if let Some(top) = padding.get::<Option<u16>>("top")? {
            sides.top = top.min(16);
        }
        if let Some(bottom) = padding.get::<Option<u16>>("bottom")? {
            sides.bottom = bottom.min(16);
        }
        merged.padding = sides;
    }
    if let Some(frame) = table.get::<Option<Table>>("frame")? {
        let edge = |key: &str| -> mlua::Result<Option<String>> {
            Ok(frame
                .get::<Option<String>>(key)?
                .filter(|edge| edge.chars().count() <= 1 && !edge.chars().any(char::is_control)))
        };
        if let Some(left) = edge("left")? {
            merged.frame.left = left;
        }
        if let Some(right) = edge("right")? {
            merged.frame.right = right;
        }
        if let Some(top) = edge("top")? {
            merged.frame.top = top;
        }
        if let Some(bottom) = edge("bottom")? {
            merged.frame.bottom = bottom;
        }
        if let Some(style) = frame
            .get::<Option<String>>("style")?
            .filter(|style| !style.is_empty() && style.len() <= 128)
        {
            merged.frame.style = style;
        }
    }
    Ok(merged)
}

pub(super) fn register_input_namespace(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    use crate::input_layout::view;

    let input_tbl = lua.create_table()?;
    let options = registries.options.clone();
    set_lua_fn(
        lua,
        &input_tbl,
        "geometry",
        move |lua, (width, presentation): (u16, Option<mlua::Table>)| {
            let options = options.lock().map_err(lock_err)?;
            // The panel passes the merged presentation of the state it draws
            // (its geometry keys folded over the base); no second argument
            // is the base itself, what the statusline aligns with.
            let merged = match presentation {
                Some(table) => merge_presentation(&options.input, &table)?,
                None => options.input.clone(),
            };
            let geometry = crate::input_layout::geometry(width, &merged);
            let out = lua.create_table()?;
            out.set("left", geometry.left)?;
            out.set("right", geometry.right)?;
            out.set("top", geometry.top)?;
            out.set("bottom", geometry.bottom)?;
            out.set("prefix_width", geometry.prefix_width)?;
            out.set("content_width", geometry.content_width)?;
            Ok(out)
        },
    )?;

    // rb.ui.input.layout(text, cursor, width, height, selection?) -> view
    //
    // Wraps `text` to `width` cells and returns the `height` rows around the
    // byte offset `cursor` (nil: the end of the text):
    //
    //   rows    display text of each visible row, top to bottom
    //   first   1-based index of rows[1] among all rows
    //   total   rows in the whole buffer
    //   lines   logical lines in the whole buffer
    //   cursor  { row, line, col, before, at, after }: 1-based row and line,
    //           0-based cell column, and the cursor's row split around the
    //           cell the cursor is on
    //   spans   when `selection` (a table `{ start, stop }` of byte offsets,
    //           `stop` exclusive) shows on screen: for each visible row an
    //           array of `{ text, sel }` pieces in draw order; absent when no
    //           selection is set or none of it is on screen
    //
    // The wrap is cached across calls, so a frame that changed neither the
    // text nor the width costs one comparison of the text.
    {
        let cache = registries.input_wrap.clone();
        set_lua_fn(
            lua,
            &input_tbl,
            "layout",
            move |lua,
                  (text, cursor, width, height, selection): (
                mlua::LuaString,
                Option<mlua::Integer>,
                mlua::Integer,
                mlua::Integer,
                Option<mlua::Table>,
            )| {
                let text = text.to_str()?;
                let cursor = match cursor {
                    Some(cursor) => usize::try_from(cursor).unwrap_or(0),
                    None => text.len(),
                };
                let width = usize::try_from(width).unwrap_or(1);
                let height = usize::try_from(height).unwrap_or(1);
                let selection = selection
                    .map(|sel| {
                        let start: Option<mlua::Integer> = sel.get("start")?;
                        let stop: Option<mlua::Integer> = sel.get("stop")?;
                        let (Some(start), Some(stop)) = (start, stop) else {
                            return Err(mlua::Error::runtime(
                                "selection needs both start and stop",
                            ));
                        };
                        let start = usize::try_from(start)
                            .map_err(|_| mlua::Error::runtime("selection start is negative"))?;
                        let stop = usize::try_from(stop)
                            .map_err(|_| mlua::Error::runtime("selection stop is negative"))?;
                        Ok::<_, mlua::Error>(if start <= stop {
                            (start, stop)
                        } else {
                            (stop, start)
                        })
                    })
                    .transpose()?;

                let mut cache = cache.lock().map_err(lock_err)?;
                let view = view(&text, cache.rows(&text, width), cursor, height, selection);

                let cursor_tbl = lua.create_table()?;
                cursor_tbl.set("row", view.cursor_row + 1)?;
                cursor_tbl.set("line", view.cursor_line + 1)?;
                cursor_tbl.set("col", view.cursor_col)?;
                cursor_tbl.set("before", view.before)?;
                cursor_tbl.set("at", view.at)?;
                cursor_tbl.set("after", view.after)?;

                let out = lua.create_table()?;
                out.set("rows", view.rows)?;
                out.set("first", view.first + 1)?;
                out.set("total", view.total)?;
                out.set("lines", view.lines)?;
                out.set("cursor", cursor_tbl)?;
                if let Some(spans) = view.spans {
                    let spans_tbl = lua.create_table_with_capacity(spans.len(), 0)?;
                    for (i, pieces) in spans.iter().enumerate() {
                        let row_tbl = lua.create_table_with_capacity(pieces.len(), 0)?;
                        for (j, (piece, selected)) in pieces.iter().enumerate() {
                            let piece_tbl = lua.create_table()?;
                            piece_tbl.set("text", piece.as_str())?;
                            piece_tbl.set("sel", *selected)?;
                            row_tbl.raw_seti(j + 1, piece_tbl)?;
                        }
                        spans_tbl.raw_seti(i + 1, row_tbl)?;
                    }
                    out.set("spans", spans_tbl)?;
                }
                Ok(out)
            },
        )?;
    }

    ui.set("input", input_tbl)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// rb.ui.mouse — whether the TUI captures the mouse.
//
// On (the default), the wheel scrolls the transcript and the terminal needs
// Shift held to select text. Off, the terminal owns the mouse again. Set it
// from init.lua, or toggle it at runtime with `/mouse`; the runtime applies the
// option to the terminal before the next frame.
// ---------------------------------------------------------------------------

pub(super) fn register_mouse_namespace(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let mouse_tbl = lua.create_table()?;

    // rb.ui.mouse.enable() / disable()
    for (name, on) in [("enable", true), ("disable", false)] {
        let options = registries.options.clone();
        set_lua_fn(lua, &mouse_tbl, name, move |_, ()| {
            options.lock().map_err(lock_err)?.mouse = on;
            Ok(())
        })?;
    }

    // rb.ui.mouse.enabled() -> bool
    {
        let options = registries.options.clone();
        set_lua_fn(lua, &mouse_tbl, "enabled", move |_, ()| {
            Ok(options.lock().map_err(lock_err)?.mouse)
        })?;
    }

    ui.set("mouse", mouse_tbl)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// rb.dictation — native dictation (speech-to-text) config-as-code API.
//
// All dictation config is Lua *code*, driven through rb.dictation.setup{}, with
// runtime toggles + a doctor. There is deliberately no TOML (mirroring the
// Neovim-style config model). Prompt-shaped options may be a literal string, a
// function `(ctx) -> string` (stored as a callback, resolved on the runtime
// thread at record time), or a prompt_file path — inline/function wins.
// ---------------------------------------------------------------------------

pub(super) fn register_dictation_namespace(
    lua: &Lua,
    rb: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let dt = lua.create_table()?;

    // rb.dictation.setup(opts) -> true
    {
        let reg = registries.dictation.clone();
        let cbs = registries.callbacks.clone();
        set_lua_fn(lua, &dt, "setup", move |lua, tbl: Table| {
            let config = lua_table_to_dictation_config(lua, &tbl, &cbs).map_err(rt_err)?;
            reg.lock().map_err(lock_err)?.setup(config);
            Ok(true)
        })?;
    }

    // rb.dictation.enable() / disable()
    {
        let reg = registries.dictation.clone();
        set_lua_fn(lua, &dt, "enable", move |_, ()| {
            reg.lock().map_err(lock_err)?.set_enabled(true);
            Ok(true)
        })?;
    }
    {
        let reg = registries.dictation.clone();
        set_lua_fn(lua, &dt, "disable", move |_, ()| {
            reg.lock().map_err(lock_err)?.set_enabled(false);
            Ok(true)
        })?;
    }

    // rb.dictation.enabled() -> bool
    {
        let reg = registries.dictation.clone();
        set_lua_fn(lua, &dt, "enabled", move |_, ()| {
            Ok(reg.lock().map_err(lock_err)?.is_enabled())
        })?;
    }

    // rb.dictation.set_model(name | nil) — runtime STT model override.
    {
        let reg = registries.dictation.clone();
        set_lua_fn(lua, &dt, "set_model", move |_, name: Option<String>| {
            reg.lock().map_err(lock_err)?.set_stt_model(name);
            Ok(true)
        })?;
    }

    // rb.dictation.refine_enable() / refine_disable()
    {
        let reg = registries.dictation.clone();
        set_lua_fn(lua, &dt, "refine_enable", move |_, ()| {
            reg.lock().map_err(lock_err)?.set_refine_enabled(true);
            Ok(true)
        })?;
    }
    {
        let reg = registries.dictation.clone();
        set_lua_fn(lua, &dt, "refine_disable", move |_, ()| {
            reg.lock().map_err(lock_err)?.set_refine_enabled(false);
            Ok(true)
        })?;
    }

    // rb.dictation.available() -> bool — false in an isolated UI (the headless
    // driver), which has no microphone and runs no dictation command.
    {
        let reg = registries.dictation.clone();
        set_lua_fn(lua, &dt, "available", move |_, ()| {
            Ok(!reg.lock().map_err(lock_err)?.is_isolated())
        })?;
    }

    // rb.dictation.install_help() -> string — how to install the recorder and
    // the speech engine (what `/dictation setup` shows).
    set_lua_fn(lua, &dt, "install_help", move |_, ()| {
        Ok(crate::dictation::setup::render_install())
    })?;

    // rb.dictation.doctor() -> string — bootstrap report (detect/install/fix).
    {
        let reg = registries.dictation.clone();
        set_lua_fn(lua, &dt, "doctor", move |_, ()| {
            let report = {
                let reg = reg.lock().map_err(lock_err)?;
                let eff = reg.effective();
                crate::dictation::setup::doctor(Some(&eff.stt.whisper_cpp)).render()
            };
            Ok(report)
        })?;
    }

    rb.set("dictation", dt)?;
    Ok(())
}

/// Read a nested sub-table, defaulting to a fresh empty table when absent.
fn lua_sub_table(lua: &Lua, parent: &Table, key: &str) -> Result<Table> {
    Ok(parent
        .get::<Option<Table>>(key)
        .ok()
        .flatten()
        .unwrap_or_else(|| lua.create_table().unwrap()))
}

/// Read a `Vec<String>` sequence field, or `None` when absent/empty.
fn lua_string_array(tbl: &Table, key: &str) -> Result<Option<Vec<String>>> {
    Ok(match tbl.get::<Value>(key).map_err(map_lua)? {
        Value::Table(arr) => {
            let mut v = Vec::new();
            for entry in arr.sequence_values::<String>() {
                v.push(entry.map_err(map_lua)?);
            }
            if v.is_empty() { None } else { Some(v) }
        }
        Value::Nil => None,
        other => {
            return Err(anyhow!(
                "{key:?} must be an array of strings, got {:?}",
                other.type_name()
            ));
        }
    })
}

/// Resolve a prompt-shaped option to a [`PromptSpec`]. `prompt` may be a string
/// (inline), a function (stored as a callback), or nil; nil falls back to
/// `prompt_file`. Inline/function win over the file, per the design.
fn read_prompt_spec(
    lua: &Lua,
    tbl: &Table,
    cbs: &Arc<Mutex<CallbackTable>>,
    cb_prefix: &str,
) -> Result<crate::dictation::config::PromptSpec> {
    use crate::dictation::config::{PromptSpec, expand_tilde};
    use std::path::PathBuf;
    match tbl.get::<Value>("prompt").map_err(map_lua)? {
        Value::String(s) => Ok(PromptSpec::Inline(s.to_str().map_err(map_lua)?.to_string())),
        Value::Function(func) => {
            let cb_id = format!("{cb_prefix}.prompt");
            let key = lua.create_registry_value(func).map_err(map_lua)?;
            cbs.lock().map_err(lock_err)?.insert(cb_id.clone(), key);
            Ok(PromptSpec::Function(cb_id))
        }
        Value::Nil => match tbl.get::<Option<String>>("prompt_file").ok().flatten() {
            Some(path) => Ok(PromptSpec::File(expand_tilde(&PathBuf::from(path)))),
            None => Ok(PromptSpec::None),
        },
        other => Err(anyhow!(
            "prompt must be a string, a function, or nil (use prompt_file for a file path); got {:?}",
            other.type_name()
        )),
    }
}

/// Parse a `rb.dictation.setup{}` options table into a [`DictationConfig`].
///
/// Mirrors `lua_table_to_command_spec`: permissive on optionals (unknown/nil
/// fields default), strict on engine names (validated so a typo fails loudly).
fn lua_table_to_dictation_config(
    lua: &Lua,
    tbl: &Table,
    cbs: &Arc<Mutex<CallbackTable>>,
) -> Result<crate::dictation::config::DictationConfig> {
    use crate::dictation::config::{
        ApiSttConfig, CaptureConfig, DictationConfig, RefineConfig, SttConfig, WhisperCppConfig,
        expand_tilde, validate_refine_engine, validate_stt_engine,
    };
    use std::path::PathBuf;

    let enabled: bool = tbl
        .get::<Option<bool>>("enabled")
        .ok()
        .flatten()
        .unwrap_or(true);
    let mode: String = tbl
        .get::<Option<String>>("mode")
        .ok()
        .flatten()
        .unwrap_or_else(|| "hold".to_string());
    let hold_key: String = tbl
        .get::<Option<String>>("hold_key")
        .ok()
        .flatten()
        .unwrap_or_else(|| "space".to_string());
    let tap_threshold_ms: u64 = tbl
        .get::<Option<u64>>("tap_threshold_ms")
        .ok()
        .flatten()
        .unwrap_or(200);
    let hold_requires_empty_input: bool = tbl
        .get::<Option<bool>>("hold_requires_empty_input")
        .ok()
        .flatten()
        .unwrap_or(true);
    let hotkey: Option<String> = tbl.get::<Option<String>>("hotkey").ok().flatten();

    // --- stt ---
    let stt_tbl = lua_sub_table(lua, tbl, "stt")?;
    let engine: String = stt_tbl
        .get::<Option<String>>("engine")
        .ok()
        .flatten()
        .unwrap_or_else(|| "whisper-cpp".to_string());
    validate_stt_engine(&engine)?;

    let wc_tbl = lua_sub_table(lua, &stt_tbl, "whisper_cpp")?;
    let whisper_cpp = WhisperCppConfig {
        binary: wc_tbl
            .get::<Option<String>>("binary")
            .ok()
            .flatten()
            .map(|p| expand_tilde(&PathBuf::from(p))),
        model: wc_tbl
            .get::<Option<String>>("model")
            .ok()
            .flatten()
            .map(|p| expand_tilde(&PathBuf::from(p))),
        language: wc_tbl
            .get::<Option<String>>("language")
            .ok()
            .flatten()
            .unwrap_or_else(|| "auto".to_string()),
        prompt: read_prompt_spec(lua, &wc_tbl, cbs, "dictation.stt.whisper_cpp")?,
    };
    let command = lua_string_array(&stt_tbl, "command")?;
    let api = match lua_sub_table(lua, &stt_tbl, "api")? {
        api_tbl if !api_tbl.is_empty() => Some(ApiSttConfig {
            base_url: api_tbl.get::<Option<String>>("base_url").ok().flatten(),
            api_key_env: api_tbl.get::<Option<String>>("api_key_env").ok().flatten(),
            model: api_tbl.get::<Option<String>>("model").ok().flatten(),
        }),
        _ => None,
    };
    let stt = SttConfig {
        engine,
        whisper_cpp,
        command,
        api,
    };

    // --- capture ---
    let cap_tbl = lua_sub_table(lua, tbl, "capture")?;
    let capture = CaptureConfig {
        backend: cap_tbl
            .get::<Option<String>>("backend")
            .ok()
            .flatten()
            .unwrap_or_else(|| "ffmpeg".to_string()),
        device: cap_tbl
            .get::<Option<String>>("device")
            .ok()
            .flatten()
            .unwrap_or_else(|| "default".to_string()),
        sample_rate: cap_tbl
            .get::<Option<mlua::Number>>("sample_rate")
            .ok()
            .flatten()
            .map(|n| n as u32)
            .unwrap_or(16_000),
        max_seconds: cap_tbl
            .get::<Option<mlua::Number>>("max_seconds")
            .ok()
            .flatten()
            .map(|n| n as u64)
            .unwrap_or(600),
        mute_threshold_db: cap_tbl
            .get::<Option<mlua::Number>>("mute_threshold_db")
            .ok()
            .flatten()
            .map(|n| n as f32)
            .unwrap_or(-80.0),
    };

    // --- refine ---
    let ref_tbl = lua_sub_table(lua, tbl, "refine")?;
    let refine_engine: String = ref_tbl
        .get::<Option<String>>("engine")
        .ok()
        .flatten()
        .unwrap_or_else(|| "provider".to_string());
    validate_refine_engine(&refine_engine)?;
    let refine = RefineConfig {
        enabled: ref_tbl
            .get::<Option<bool>>("enabled")
            .ok()
            .flatten()
            .unwrap_or(true),
        engine: refine_engine,
        provider: ref_tbl.get::<Option<String>>("provider").ok().flatten(),
        model: ref_tbl.get::<Option<String>>("model").ok().flatten(),
        temperature: ref_tbl
            .get::<Option<mlua::Number>>("temperature")
            .ok()
            .flatten()
            .map(|n| n as f32),
        prompt: read_prompt_spec(lua, &ref_tbl, cbs, "dictation.refine")?,
        command: lua_string_array(&ref_tbl, "command")?,
    };

    Ok(DictationConfig {
        enabled,
        mode,
        hold_key,
        tap_threshold_ms,
        hold_requires_empty_input,
        hotkey,
        stt,
        capture,
        refine,
    })
}

/// The options of `rb.ui.keymap.set` and `unset`: the panel a key is limited
/// to, and a description for `/keys`. The binding's owner is the file that
/// makes the call, so the old free-string `source` is an error.
fn keymap_opts(
    opts: Option<&Table>,
    who: &str,
) -> mlua::Result<(Option<String>, Option<String>, bool)> {
    let Some(opts) = opts else {
        return Ok((None, None, false));
    };
    if !matches!(opts.get::<Value>("source")?, Value::Nil) {
        return Err(mlua::Error::RuntimeError(format!(
            "{who}: `source` is gone. The owner of a binding is the file or plugin that makes the call"
        )));
    }
    if !matches!(opts.get::<Value>("description")?, Value::Nil) {
        return Err(mlua::Error::RuntimeError(format!(
            "{who}: `description` is now `desc`"
        )));
    }
    Ok((
        opts.get::<Option<String>>("context")?,
        opts.get::<Option<String>>("desc")?,
        opts.get::<Option<bool>>("observation")?.unwrap_or(false),
    ))
}

/// The action as the caller named it, for `/keys`. A function action has no
/// name of its own; the keymap keeps it under a generated callback id.
fn action_label(action: &Value) -> String {
    match action {
        Value::String(s) => s.to_string_lossy().to_string(),
        Value::Table(t) => t
            .get::<Option<String>>("action_id")
            .ok()
            .flatten()
            .or_else(|| t.get::<Option<String>>(1).ok().flatten())
            .unwrap_or_default(),
        _ => String::new(),
    }
}

/// Put a command in the registry whose name the caller holds. A name and an
/// alias share one namespace, and a command's `aliases` list exactly the alias
/// slots it holds, so:
/// - the aliases of the command it replaces are free again,
/// - the commands that listed this name as an alias lose that alias,
/// - an alias that takes the name of another command displaces that command,
///   aliases included,
/// - an alias that takes another command's alias slot leaves that command
///   without it, and
/// - an alias another claimant holds stays with it.
fn install_command(
    lua: &Lua,
    regs: &UiRegistries,
    commands: &Arc<Mutex<CommandRegistry>>,
    mut spec: CommandSpec,
) -> mlua::Result<()> {
    let mut commands = commands.lock().map_err(lock_err)?;
    let release = |aliases: &[String]| -> mlua::Result<()> {
        let mut claims = regs.claims.lock().map_err(lock_err)?;
        for alias in aliases {
            claims.release("command", alias);
        }
        Ok(())
    };
    commands.drop_alias_from_others(&spec.name, &spec.name);
    if let Some(old) = commands.get(&spec.name).filter(|c| c.name == spec.name) {
        release(&old.aliases)?;
    }
    let mut taken = Vec::new();
    for alias in std::mem::take(&mut spec.aliases) {
        if !regs.claim_slot(lua, "command", &alias, "alias", false)? {
            continue;
        }
        if let Some(displaced) = commands.get(&alias).filter(|c| c.name == alias) {
            release(&displaced.aliases)?;
            commands.remove(&alias);
        }
        commands.drop_alias_from_others(&alias, &spec.name);
        taken.push(alias);
    }
    spec.aliases = taken;
    commands.replace(spec);
    Ok(())
}

/// Parse a spec whose callbacks land in a scratch table, and move them into
/// the real one only when the whole spec parsed. A spec that fails halfway
/// leaves the callbacks of the holder, which share its ids, as they were.
fn staged<T>(
    lua: &Lua,
    real: &Arc<Mutex<CallbackTable>>,
    parse: impl FnOnce(&Arc<Mutex<CallbackTable>>) -> anyhow::Result<T>,
) -> mlua::Result<T> {
    let scratch = Arc::new(Mutex::new(CallbackTable::new()));
    let parsed = parse(&scratch).map_err(rt_err)?;
    let scratch = scratch.lock().map_err(lock_err)?;
    let mut real = real.lock().map_err(lock_err)?;
    for id in scratch.ids() {
        if let Some(function) = scratch.function(lua, id)? {
            real.register(lua, id, function)?;
        }
    }
    Ok(parsed)
}

// ---------------------------------------------------------------------------
// rb.ui.hook, rb.ui.replace / rb.ui.restore, rb.ui.surface
// ---------------------------------------------------------------------------

use crate::surface::{
    HookClass, HookDecl, HookEntry, Replacement, SurfaceRegistry, SurfaceSpec, deep_copy_value,
};
use mlua::Function;

/// A surface id: lowercase words, digits and dashes, with dot-separated
/// segments (a replace id of a shipped picker, `picker.model`). A hook name
/// `<surface>.<hook>` splits on its last dot, so the dots cost nothing there.
fn check_surface_id(id: &str) -> Result<(), String> {
    let valid = !id.is_empty()
        && !id.starts_with('.')
        && !id.ends_with('.')
        && !id.contains("..")
        && id.split('.').all(|segment| {
            !segment.is_empty()
                && segment
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        });
    valid.then_some(()).ok_or_else(|| {
        format!("bad surface id {id:?}: dot-separated lowercase words, digits and dashes (not \"My Surface\")")
    })
}

/// The shipped surfaces the host defines in Rust, before any user file runs,
/// so a hook set in the user's `init.lua` — which loads first — finds them.
/// `autocomplete`'s options come from `runtime/ui/options/autocomplete.json`,
/// which registers the `ui.autocomplete` domain itself, so the definition
/// declares no defaults of its own.
pub(super) fn define_builtin_surfaces(lua: &Lua, registries: &UiRegistries) -> mlua::Result<()> {
    let mut hooks = std::collections::BTreeMap::new();
    hooks.insert(
        "row".to_string(),
        HookDecl {
            class: HookClass::Row,
            keys: Some(
                [
                    "command", "skill", "mcp", "plugin", "file", "dir", "agent", "arg",
                ]
                .iter()
                .map(|kind| (*kind).to_string())
                .collect(),
            ),
            cache: true,
        },
    );
    let defaults = Arc::new(lua.create_registry_value(lua.create_table()?)?);
    lock_surfaces(registries)?.define(SurfaceSpec {
        id: "autocomplete".into(),
        version: 1,
        groups: vec![
            "border".into(),
            "item".into(),
            "selected".into(),
            "match".into(),
            "description".into(),
            "icon".into(),
            "kind".into(),
        ],
        defaults,
        hooks,
        replace: true,
        owner: ClaimOwner::Host,
        source: "runtime".into(),
    });

    // The approval card: the surface a call asks the user to let it run.
    // The runtime defines it — the user's init.lua runs before the runtime
    // UI loads, so a hook or a replacement a user's files set on it must
    // find the surface already there — and `rb.ui.cards.approval` is the
    // built-in the `render` hook chain stands on. Any tool may key a hook
    // (`rb.ui.hook.set("approval.render", fn, { match = { "shell" } })`).
    let mut hooks = std::collections::BTreeMap::new();
    hooks.insert(
        "render".to_string(),
        HookDecl {
            class: HookClass::Card,
            keys: None,
            cache: true,
        },
    );
    let defaults = Arc::new(lua.create_registry_value(lua.create_table()?)?);
    lock_surfaces(registries)?.define(SurfaceSpec {
        id: "approval".into(),
        version: 1,
        groups: vec![
            "border".into(),
            "border.warn".into(),
            "title".into(),
            "title.right".into(),
            "where".into(),
            "where.outside".into(),
            "reason".into(),
            "more".into(),
            "body".into(),
            "command".into(),
            "path".into(),
            "summary".into(),
            "always".into(),
            "key".into(),
            "key.desc".into(),
            "menu.selected".into(),
            "menu.number".into(),
            "menu.choice".into(),
        ],
        defaults,
        hooks,
        replace: true,
        owner: ClaimOwner::Host,
        source: "runtime".into(),
    });

    // The `/agents` view: every live and finished child of the session,
    // descendants indented, with badges for the isolated, forked and
    // schema runs and their unapplied changes. `agents.row` keys on the
    // agent definition's name (or `*`), an open key set: definitions are
    // the user's, so none is enumerated here.
    let mut hooks = std::collections::BTreeMap::new();
    hooks.insert(
        "row".to_string(),
        HookDecl {
            class: HookClass::Row,
            keys: None,
            cache: true,
        },
    );
    hooks.insert(
        "detail".to_string(),
        HookDecl {
            class: HookClass::Card,
            keys: None,
            cache: true,
        },
    );
    let defaults = Arc::new(lua.create_registry_value(lua.create_table()?)?);
    lock_surfaces(registries)?.define(SurfaceSpec {
        id: "agents".into(),
        version: 1,
        groups: vec![
            "border".into(),
            "title".into(),
            "summary".into(),
            "name".into(),
            "meta".into(),
            "action".into(),
            "hint".into(),
            "indent".into(),
            "selected".into(),
            "glyph.running".into(),
            "glyph.succeeded".into(),
            "glyph.failed".into(),
            "glyph.cancelled".into(),
            "glyph.waiting".into(),
            "badge".into(),
            "badge.wt".into(),
            "badge.fork".into(),
            "badge.schema".into(),
            "badge.unapplied".into(),
            "change.added".into(),
            "change.removed".into(),
            "change.path".into(),
            "result.key".into(),
            "result.value".into(),
        ],
        defaults,
        hooks,
        replace: true,
        owner: ClaimOwner::Host,
        source: "runtime".into(),
    });
    Ok(())
}

/// The `hooks` table of a definition: `<hook> = <class>` or
/// `<hook> = { class = <class>, keys = { ... } }`.
fn parse_hook_decls(spec: &Table) -> mlua::Result<std::collections::BTreeMap<String, HookDecl>> {
    let mut out = std::collections::BTreeMap::new();
    let Some(table) = spec.get::<Option<Table>>("hooks")? else {
        return Ok(out);
    };
    for pair in table.pairs::<String, Value>() {
        let (hook, value) = pair?;
        if hook.is_empty() || hook.contains('.') {
            return Err(mlua::Error::RuntimeError(format!(
                "rb.ui.surface.define: bad hook name {hook:?}: one word, no dot"
            )));
        }
        let decl = match value {
            Value::String(word) => HookDecl {
                class: HookClass::parse(&word.to_string_lossy()).map_err(|e| {
                    mlua::Error::RuntimeError(format!("rb.ui.surface.define: hook {hook:?}: {e}"))
                })?,
                keys: None,
                cache: true,
            },
            Value::Table(table) => {
                let class = table.get::<Option<String>>("class")?.unwrap_or_default();
                let keys = table.get::<Option<Vec<String>>>("keys")?;
                let cache = table.get::<Option<bool>>("cache")?.unwrap_or(true);
                HookDecl {
                    class: HookClass::parse(&class).map_err(|e| {
                        mlua::Error::RuntimeError(format!(
                            "rb.ui.surface.define: hook {hook:?}: {e}"
                        ))
                    })?,
                    keys,
                    cache,
                }
            }
            other => {
                return Err(mlua::Error::RuntimeError(format!(
                    "rb.ui.surface.define: hook {hook:?} is {other:?}, not a class word or a table"
                )));
            }
        };
        out.insert(hook, decl);
    }
    Ok(out)
}

/// `rb.ui.hook`: the hooks of the surfaces, by rank.
pub(super) fn register_hook_namespace(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let hook = lua.create_table()?;

    // rb.ui.hook.set(name, fn, { key = ..., version = ... })
    {
        let regs = registries.clone();
        set_lua_fn(
            lua,
            &hook,
            "set",
            move |lua, (name, function, opts): (String, Function, Option<Table>)| {
                let key: Option<String> = match &opts {
                    Some(table) => table.get("key")?,
                    None => None,
                };
                let version: Option<u32> = match &opts {
                    Some(table) => table.get("version")?,
                    None => None,
                };
                let fail =
                    |reason: String| mlua::Error::RuntimeError(format!("rb.ui.hook.set: {reason}"));
                let validated =
                    registries_validate(&regs, &name, key.as_deref(), version).map_err(fail)?;
                let owner = ClaimOwner::of_call(lua, &regs.plugin_roots);
                let (callback, seq) = {
                    let mut surfaces = lock_surfaces(&regs)?;
                    (surfaces.next_callback_id(), surfaces.next_seq())
                };
                regs.callbacks.lock().map_err(lock_err)?.register(
                    lua,
                    callback.clone(),
                    function,
                )?;
                lock_surfaces(&regs)?.set_hook(HookEntry::new(
                    name.clone(),
                    key.unwrap_or_else(|| "*".into()),
                    owner,
                    callback,
                    validated.version,
                    validated.class,
                    seq,
                ));
                Ok(())
            },
        )?;
    }

    // rb.ui.hook.del(name, key?)
    {
        let regs = registries.clone();
        set_lua_fn(
            lua,
            &hook,
            "del",
            move |lua, (name, key): (String, Option<String>)| {
                let fail =
                    |reason: String| mlua::Error::RuntimeError(format!("rb.ui.hook.del: {reason}"));
                registries_validate(&regs, &name, key.as_deref(), None).map_err(fail)?;
                let owner = ClaimOwner::of_call(lua, &regs.plugin_roots);
                let removed = lock_surfaces(&regs)?.del_hooks(&owner, &name, key.as_deref());
                let mut callbacks = regs.callbacks.lock().map_err(lock_err)?;
                for id in &removed {
                    callbacks.remove(id);
                }
                Ok(removed.len())
            },
        )?;
    }

    // rb.ui.hook.list()
    {
        let regs = registries.clone();
        set_lua_fn(lua, &hook, "list", move |lua, ()| {
            let rows = lock_surfaces(&regs)?.hook_rows();
            let out = lua.create_table()?;
            for (at, row) in rows.into_iter().enumerate() {
                let table = lua.create_table()?;
                table.set("name", row.name)?;
                table.set("key", row.key)?;
                table.set("owner", row.owner)?;
                table.set("version", row.version)?;
                table.set("calls", row.calls)?;
                table.set("max_us", row.max_us)?;
                table.set("over_budget", row.over_budget)?;
                table.set("disabled", row.disabled)?;
                if row.last_error.is_empty() {
                    table.set("last_error", Value::Nil)?;
                } else {
                    table.set("last_error", row.last_error)?;
                }
                out.set((at + 1) as i64, table)?;
            }
            Ok(out)
        })?;
    }

    // rb.ui.hook.generation()
    {
        let regs = registries.clone();
        set_lua_fn(lua, &hook, "generation", move |_, ()| {
            Ok(lock_surfaces(&regs)?.generation())
        })?;
    }

    // rb.ui.hook.call(name, key, vm, builtin?, width?) — the wrapper itself,
    // for tests of the machinery and for a surface whose driver lives in Lua.
    {
        let regs = registries.clone();
        set_lua_fn(
            lua,
            &hook,
            "call",
            move |lua,
                  (name, key, vm, builtin, width): (
                String,
                Option<String>,
                Value,
                Option<Function>,
                Option<u16>,
            )| {
                let width = match width {
                    Some(width) => width,
                    None => regs.windows.lock().map_err(lock_err)?.screen.0,
                };
                crate::surface::call_hook(
                    lua,
                    &regs,
                    &name,
                    key.as_deref().unwrap_or("*"),
                    vm,
                    builtin,
                    width,
                )
            },
        )?;
    }

    ui.set("hook", hook)?;
    Ok(())
}

/// `rb.ui.replace(id, spec)` and `rb.ui.restore(id)`: a full takeover of a
/// surface that allows one, and the built-in back.
pub(super) fn register_replace_namespace(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    {
        let regs = registries.clone();
        set_lua_fn(
            lua,
            ui,
            "replace",
            move |lua, (id, given): (String, Value)| {
                let fail =
                    |reason: String| mlua::Error::RuntimeError(format!("rb.ui.replace: {reason}"));
                // A bare function is the `show` of an otherwise empty spec.
                let spec = match given {
                    Value::Function(show) => {
                        let table = lua.create_table()?;
                        table.set("show", show)?;
                        table
                    }
                    Value::Table(spec) => spec,
                    other => {
                        return Err(fail(format!(
                            "expected the spec table or the show function, got {}",
                            other.type_name()
                        )));
                    }
                };
                check_surface_id(&id).map_err(fail)?;
                let allows = {
                    let surfaces = lock_surfaces(&regs)?;
                    match surfaces.surface(&id) {
                        Some(spec) => spec.replace,
                        None => {
                            let known = surfaces.surface_ids().join(", ");
                            return Err(fail(format!(
                                "unknown surface {id:?}; the defined surfaces are {known}"
                            )));
                        }
                    }
                };
                if !allows {
                    return Err(fail(format!(
                        "the surface {id:?} does not allow a replacement"
                    )));
                }
                let owner = ClaimOwner::of_call(lua, &regs.plugin_roots);
                // The install is not gated on the claim: the stack holds a
                // replacement of every rank, the active one first, so the
                // shipped built-in at the host rank stays below a user's or
                // a plugin's as its fallback. The claim only reports the
                // active one at freeze, and a failing install rolls it back.
                let checkpoint = regs
                    .claims
                    .lock()
                    .map_err(lock_err)?
                    .checkpoint("surface-replace", &id);
                let installed = (|| {
                    let show: Function = spec
                        .get::<Option<Function>>("show")
                        .map_err(|e| fail(format!("show: {e}")))?
                        .ok_or_else(|| fail("the spec has no show function".into()))?;
                    let callback = lock_surfaces(&regs)?.next_callback_id();
                    regs.callbacks.lock().map_err(lock_err)?.register(
                        lua,
                        callback.clone(),
                        show,
                    )?;
                    let parked = std::sync::Arc::new(lua.create_registry_value(spec.clone())?);
                    let previous = lock_surfaces(&regs)?.replace(
                        &id,
                        Replacement {
                            owner,
                            show: callback,
                            spec: parked,
                            source: rb_lua::attribution::current_root(lua).label,
                        },
                    );
                    drop_replacement(lua, &regs, previous);
                    Ok(())
                })();
                if installed.is_err() {
                    regs.claims.lock().map_err(lock_err)?.rollback(
                        "surface-replace",
                        &id,
                        checkpoint,
                    );
                    return installed;
                }
                let _ = regs.claim_slot(lua, "surface-replace", &id, "surface replacement", false);
                Ok(())
            },
        )?;
    }

    {
        let regs = registries.clone();
        set_lua_fn(lua, ui, "restore", move |lua, id: String| {
            // Only an authority at or above a replacement's takes it down: a
            // plugin cannot tear out the user's replacement. The host can
            // always — the surface and the program running it are its own.
            // What comes off is the topmost one the caller may remove, so
            // the host's `restore` reveals its own built-in again while a
            // user's replacement stays above it.
            let caller = ClaimOwner::of_call(lua, &regs.plugin_roots);
            let may_remove =
                |owner: &ClaimOwner| caller == ClaimOwner::Host || caller.rank() >= owner.rank();
            let (removed, top) = {
                let mut surfaces = lock_surfaces(&regs)?;
                let top = surfaces.replacement(&id).map(|held| held.owner.clone());
                let removed = surfaces.restore(&id, may_remove);
                (removed, top)
            };
            let was = removed.is_some();
            if !was && let Some(top) = top {
                return Err(mlua::Error::RuntimeError(format!(
                    "rb.ui.restore: the replacement of {id} was installed by {}, \
                     which ranks above {}",
                    top.key(),
                    caller.key()
                )));
            }
            drop_replacement(lua, &regs, removed);
            // The claim follows the active replacement: released when the
            // stack empties, taken again for the one that shows below.
            match lock_surfaces(&regs)?
                .replacement(&id)
                .map(|held| held.owner.clone())
            {
                Some(owner) => {
                    let _ = regs.claims.lock().map_err(lock_err)?.claim(
                        "surface-replace",
                        &id,
                        owner,
                        "surface replacement",
                        true,
                    );
                }
                None => {
                    regs.claims
                        .lock()
                        .map_err(lock_err)?
                        .release("surface-replace", &id);
                }
            }
            Ok(was)
        })?;
    }
    Ok(())
}

/// `rb.ui.surface`: definitions, their ids and their options.
pub(super) fn register_surface_namespace(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let surface = lua.create_table()?;

    // rb.ui.surface.define(id, spec)
    {
        let regs = registries.clone();
        set_lua_fn(
            lua,
            &surface,
            "define",
            move |lua, (id, spec): (String, Table)| {
                let fail = |reason: String| {
                    mlua::Error::RuntimeError(format!("rb.ui.surface.define: {reason}"))
                };
                check_surface_id(&id).map_err(fail)?;
                let version = spec.get::<Option<u32>>("version")?.unwrap_or(1);
                if version == 0 {
                    return Err(fail("version starts at 1".into()));
                }
                let groups: Vec<String> = spec
                    .get::<Option<Vec<String>>>("groups")?
                    .unwrap_or_default();
                // A group is the dotted part under `ui.<id>.` (`user`,
                // `user.prefix`), so dots inside it go but empty segments do
                // not, and naming the surface's own prefix doubles it.
                let prefixed = format!("ui.{id}.");
                for group in &groups {
                    let bad = group.is_empty()
                        || group.starts_with(&prefixed)
                        || group.split('.').any(str::is_empty);
                    if bad {
                        return Err(fail(format!(
                            "bad group {group:?}: the dotted part under ui.{id}. (the prefix is added)"
                        )));
                    }
                }
                let hooks = parse_hook_decls(&spec)?;
                let replace: bool = spec.get::<Option<bool>>("replace")?.unwrap_or(false);
                let option: Table = spec
                    .get::<Option<Table>>("option")?
                    .unwrap_or_else(|| lua.create_table().expect("empty table"));
                regs.claimed(lua, "surface", &id, "surface", false, || {
                    let defaults = std::sync::Arc::new(lua.create_registry_value(option.clone())?);
                    let spec = SurfaceSpec {
                        id: id.clone(),
                        version,
                        groups: groups.clone(),
                        defaults,
                        hooks: hooks.clone(),
                        replace,
                        owner: ClaimOwner::of_call(lua, &regs.plugin_roots),
                        source: rb_lua::attribution::effective(lua).owner.key(),
                    };
                    let previous = lock_surfaces(&regs)?.define(spec);
                    if let Some(old) = previous
                        && let Ok(key) = std::sync::Arc::try_unwrap(old.defaults)
                    {
                        let _ = lua.remove_registry_value(key);
                    }
                    Ok(())
                })
            },
        )?;
    }

    // rb.ui.surface.opt_generation(): a number that moves when any option
    // is patched, so a script that caches what options resolved to can tell.
    set_lua_fn(lua, &surface, "opt_generation", move |lua, ()| {
        Ok(rb_lua::config::LiveOptions::of(lua).map_or(0, |live| live.patch_generation()))
    })?;
    // rb.ui.surface.get(id)
    {
        let regs = registries.clone();
        set_lua_fn(lua, &surface, "get", move |lua, id: String| {
            let Some(spec) = lock_surfaces(&regs)?.surface(&id).cloned() else {
                return Ok(Value::Nil);
            };
            let out = lua.create_table()?;
            out.set("version", spec.version)?;
            out.set("replace", spec.replace)?;
            out.set("owner", spec.owner.key())?;
            out.set("source", spec.source.clone())?;
            // A replacement names its owner; nil when the built-in draws.
            let replacement = lock_surfaces(&regs)?
                .replacement(&id)
                .map(|held| held.owner.key());
            out.set("replacement", replacement)?;
            let groups = lua.create_table()?;
            for (at, group) in spec.groups.iter().enumerate() {
                groups.set((at + 1) as i64, group.clone())?;
            }
            out.set("groups", groups)?;
            let defaults = Value::Table(lua.registry_value::<Table>(&spec.defaults)?);
            // A defaults table too large to copy is handed out as it is:
            // nothing about it errors the report.
            out.set(
                "option",
                deep_copy_value(lua, &defaults).unwrap_or(defaults),
            )?;
            // A shipped surface's options live in its option file: the
            // file's defaults and the effective table (the user's patches
            // over them), key by key, for `/inspect surfaces`.
            if let Some(live) = rb_lua::config::LiveOptions::of(lua) {
                let path = format!("ui.{id}");
                for (field, table) in [
                    ("file_option", live.option_default(&path)),
                    ("effective_option", live.option(&path)),
                ] {
                    if let Some(serde_json::Value::Object(map)) = table {
                        let out_table = lua.create_table()?;
                        for (key, value) in &map {
                            out_table
                                .set(key.as_str(), crate::surface::opt_value_to_lua(lua, value)?)?;
                        }
                        out.set(field, out_table)?;
                    }
                }
            }
            let hooks = lua.create_table()?;
            for (hook, decl) in &spec.hooks {
                let table = lua.create_table()?;
                table.set("class", decl.class.as_str())?;
                match &decl.keys {
                    Some(keys) => {
                        let list = lua.create_table()?;
                        for (at, key) in keys.iter().enumerate() {
                            list.set((at + 1) as i64, key.clone())?;
                        }
                        table.set("keys", list)?;
                    }
                    None => {
                        table.set("keys", Value::Nil)?;
                    }
                }
                hooks.set(hook.clone(), table)?;
            }
            out.set("hooks", hooks)?;
            // A replacement installed over the surface, as its spec parked
            // it: `show` runs as the chain's first frame, and `update` and
            // `hide` are the driver's to call when the vm changed or the
            // surface closed. Nil when none is installed. Under its own key:
            // `replacement` stays the owner's name, which `/inspect` shows.
            if let Some(held) = lock_surfaces(&regs)?.replacement(&id).cloned() {
                let parked = lua.registry_value::<Table>(&held.spec)?;
                let shown = lua.create_table()?;
                shown.set("owner", held.owner.key())?;
                for part in ["show", "update", "hide"] {
                    let found: Option<Function> = parked.get(part)?;
                    shown.set(part, found)?;
                }
                out.set("replacement_fns", shown)?;
            }
            Ok(Value::Table(out))
        })?;
    }

    // rb.ui.surface.list()
    {
        let regs = registries.clone();
        set_lua_fn(lua, &surface, "list", move |lua, ()| {
            let ids = lock_surfaces(&regs)?.surface_ids();
            let out = lua.create_table()?;
            for (at, id) in ids.into_iter().enumerate() {
                out.set((at + 1) as i64, id)?;
            }
            Ok(out)
        })?;
    }

    // rb.ui.surface.opt(surface, key, vm)
    {
        let regs = registries.clone();
        set_lua_fn(
            lua,
            &surface,
            "opt",
            move |lua, (surface, key, vm): (String, String, Value)| {
                crate::surface::surface_opt(lua, &regs, &surface, &key, vm)
            },
        )?;
    }

    ui.set("surface", surface)?;
    Ok(())
}

fn lock_surfaces(regs: &UiRegistries) -> mlua::Result<std::sync::MutexGuard<'_, SurfaceRegistry>> {
    Ok(regs.surfaces.lock().unwrap_or_else(|e| e.into_inner()))
}

fn registries_validate(
    regs: &UiRegistries,
    name: &str,
    key: Option<&str>,
    version: Option<u32>,
) -> Result<crate::surface::ValidatedHook, String> {
    lock_surfaces(regs)
        .map_err(|e| e.to_string())?
        .validate_hook(name, key, version)
}

/// Take a replacement down all the way: its callback, its parked spec, and
/// (the caller does this) its claim.
fn drop_replacement(lua: &Lua, regs: &UiRegistries, removed: Option<Replacement>) {
    let Some(removed) = removed else {
        return;
    };
    regs.callbacks
        .lock()
        .map_err(lock_err)
        .map(|mut callbacks| callbacks.remove(&removed.show))
        .ok();
    if let Ok(key) = std::sync::Arc::try_unwrap(removed.spec) {
        let _ = lua.remove_registry_value(key);
    }
}
