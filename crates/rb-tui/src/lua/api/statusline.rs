//! `rb.ui.statusline.insert`: a segment put into a composition by name.

use super::super::*;
use rb_lua::doc::{FnDoc, Phase, VmKind, bind};

/// A descriptor for a UI binding.
pub(in crate::lua) fn ui_doc(path: &str, signature: &str, description: &str) -> FnDoc {
    FnDoc::sig(path, signature, description).vms(&[VmKind::Ui])
}

pub(in crate::lua) fn register(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let statusline: Table = ui.get("statusline")?;
    let reg = registries.statusline.clone();
    bind(
        lua,
        &statusline,
        ui_doc(
            "rb.ui.statusline.insert",
            "fun(id: string, group: string, segment_id: string, opts: { after: string?, before: string? }?)",
            "Put a segment into the left, center or right group of a composition, after or before another segment, or at the end. The composition keeps its other segments. A later `patch` that replaces the group takes the segment out again, and the UI tab of `/health` lists it.",
        )
        .phase(Phase::Reg),
        move |lua, (id, group, segment, opts): (String, String, String, Option<Table>)| {
            let fail = |reason: String| {
                mlua::Error::RuntimeError(format!("rb.ui.statusline.insert: {reason}"))
            };
            let group: StatuslineGroup = group.parse().map_err(fail)?;
            let (after, before) = match &opts {
                Some(opts) => (
                    opts.get::<Option<String>>("after")?,
                    opts.get::<Option<String>>("before")?,
                ),
                None => (None, None),
            };
            let owner = rb_lua::attribution::check_registration(lua, "rb.ui.statusline.insert")?;
            reg.lock()
                .map_err(lock_err)?
                .insert(StatuslineInsert {
                    composition: id,
                    group,
                    segment,
                    after,
                    before,
                    owner: owner.owner.key(),
                    anchor_missing: false,
                })
                .map_err(|e| fail(e.to_string()))
        },
    )
}
