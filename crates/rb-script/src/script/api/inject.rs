//! `rb.inject` (`lua-api.md` 4): notes for the model's next request.
//!
//! `queue` puts a note in the queue of the callback's session. The seam
//! (`plugins.md` 17) checks it again at delivery, caps it, deduplicates it
//! against the transcript and stores it as a note message. What is checked
//! here is what a Lua table can get wrong: a name that breaks the key rule,
//! a field the API has no use for, a wake no plugin may ask for yet.

use super::host::Bridge;
use super::{callback_session, fail, options};
use mlua::{Lua, Table, Value};
use rb_agent::inject::valid_name;
use rb_lua::doc::{FnDoc, Phase, VmKind};
use rb_schema::hook::NoteSpec;
use std::sync::Arc;

const WHAT: &str = "rb.inject.queue";

/// The fields of a note a Lua table may carry.
const NOTE_FIELDS: [&str; 8] = [
    "key",
    "text",
    "kind",
    "attach",
    "lifetime",
    "on_compact",
    "priority",
    "untrusted",
];

/// A note from the table a plugin passed. A key the note does not have, or a
/// value of the wrong shape, is an error that names it.
fn parse_note(table: &Table) -> mlua::Result<NoteSpec> {
    // `options` refuses keys that are not names and keys the note lacks.
    let given = options(WHAT, Some(table.clone()), &NOTE_FIELDS)?;
    let mut object = serde_json::Map::new();
    for (key, value) in given {
        let value =
            rb_lua::json::from_lua(&value).map_err(|e| fail(WHAT, format!("note.{key}: {e}")))?;
        object.insert(key, value);
    }
    let spec: NoteSpec = serde_json::from_value(serde_json::Value::Object(object))
        .map_err(|e| fail(WHAT, format!("note: {e}")))?;
    if !valid_name(&spec.key) {
        return Err(fail(
            WHAT,
            format!("note.key {:?} is not [a-z0-9_.-]{{1,64}}", spec.key),
        ));
    }
    if let Some(kind) = &spec.kind
        && !valid_name(kind)
    {
        return Err(fail(
            WHAT,
            format!("note.kind {kind:?} is not [a-z0-9_.-]{{1,64}}"),
        ));
    }
    if spec.text.trim().is_empty() {
        return Err(fail(WHAT, "note.text is empty"));
    }
    Ok(spec)
}

/// Whether the call may wake an idle session. A grant of its own will gate it
/// for plugins (`plugins.md` 6.4). Until grants exist no plugin has it, and
/// the user's and the project's own files always do.
fn may_wake(owner: &rb_lua::Owner) -> bool {
    !owner.is_plugin()
}

pub fn install(lua: &Lua, bridge: Arc<Bridge>) -> mlua::Result<()> {
    let namespace = super::child_table(&rb_lua::rb_table(lua)?, lua, "inject")?;
    let host = bridge;
    namespace.set(
        "queue",
        lua.create_function(move |lua, (note, opts): (Table, Option<Table>)| {
            let session = callback_session(lua, WHAT)?;
            let spec = parse_note(&note)?;
            let mut wake = false;
            for (key, value) in options(WHAT, opts, &["wake"])? {
                match (key.as_str(), value) {
                    ("wake", Value::Boolean(asked)) => wake = asked,
                    (key, _) => return Err(fail(WHAT, format!("option {key} must be a boolean"))),
                }
            }
            let owner = rb_lua::attribution::effective(lua).owner;
            if wake && !may_wake(&owner) {
                return Err(fail(
                    WHAT,
                    format!(
                        "wake = true needs the wake grant, which {} does not have",
                        owner.key()
                    ),
                ));
            }
            host.get(WHAT)?
                .queue_note(&session, &owner.key(), spec, wake)
                .map_err(|e| fail(WHAT, e))
        })?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.inject.queue",
            "fun(note: table, opts?: { wake: boolean })",
            "Queue a note for the model: it goes out with the next provider request of the callback's \
             session, framed as a reminder and stored in the transcript. `note` has `key` and `text`, and \
             optionally `kind`, `attach`, `lifetime` (`kept` or `cleared`), `on_compact` (`reinject`, \
             `keep` or `drop`), `priority` and `untrusted`. The host puts the plugin's name in front of \
             the key. `wake = true` starts a turn in an idle session and needs the wake grant.",
        )
        .phase(Phase::Run)
        .grant("wake")
        .vms(&[VmKind::Session]),
    )
}
