//! Where the keyboard is: `rb.ui.focus` puts it on a panel or back on the
//! input, and `rb.ui.input.cursor_row` says where in the input the cursor is,
//! so a script can decide that a Down key leaves the input.

use super::super::*;
use super::effects::UiEffect;
use super::spec;
use super::statusline::ui_doc;
use rb_lua::doc::bind;

pub(in crate::lua) fn register(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let focus = lua.create_table()?;

    let (panels, effects) = (registries.panels.clone(), registries.effects.clone());
    bind(
        lua,
        &focus,
        ui_doc(
            "rb.ui.focus.panel",
            "fun(id: string)",
            "Put the keyboard on panel `id`. Keymap bindings with `context = id` apply, and the panel's `captures_keys` flag decides whether a key nothing binds is swallowed. The input keeps its text and cursor. An unknown panel is an error.",
        ),
        move |_, id: String| {
            let who = "rb.ui.focus.panel";
            if panels.lock().map_err(lock_err)?.get(&id).is_none() {
                return Err(spec::error(who, format!("no panel '{id}'")));
            }
            effects.push(UiEffect::Focus(Some(id)));
            Ok(())
        },
    )?;

    let effects = registries.effects.clone();
    bind(
        lua,
        &focus,
        ui_doc(
            "rb.ui.focus.input",
            "fun()",
            "Put the keyboard back on the input, in insert mode, with its text and cursor as they were.",
        ),
        move |_, ()| {
            effects.push(UiEffect::Focus(None));
            Ok(())
        },
    )?;
    ui.set("focus", focus)?;

    let input: Table = ui.get("input")?;
    let (mirror, wrap, width) = (
        registries.input.clone(),
        registries.input_wrap.clone(),
        registries.input_width.clone(),
    );
    bind(
        lua,
        &input,
        ui_doc(
            "rb.ui.input.cursor_row",
            "fun(): integer, integer",
            "Where the cursor is among the rows the input shows at its current width: the row it is on, from 0, and how many rows there are. A wrapped line counts as several rows. The first return is 0 on the first row and `rows - 1` on the last.",
        ),
        move |_, ()| {
            let (text, cursor) = {
                let mirror = mirror.lock().map_err(lock_err)?;
                (mirror.text.clone(), mirror.cursor)
            };
            let width = width.load(std::sync::atomic::Ordering::Relaxed).max(1);
            let mut wrap = wrap.lock().map_err(lock_err)?;
            let rows = wrap.rows(&text, width);
            Ok((
                crate::input_layout::cursor_row(&text, rows, cursor),
                rows.len(),
            ))
        },
    )
}
