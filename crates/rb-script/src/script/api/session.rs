//! `rb.session` (`lua-api.md` 11): the session a callback runs for.
//!
//! A session VM serves its session and every child spawned under it, so "the
//! session" is the callback's, never the VM's (plugins 8.5). A plugin's
//! entries and state belong to the effective owner of the call, so two
//! plugins using one key do not meet, and `root = true` reaches the
//! top-level session of the callback's tree.

use super::host::{Bridge, ReadFile};
use super::{Json, callback_session, child_table, fail, wants_root};
use mlua::{Lua, Table, Value};
use rb_lua::doc::{FnDoc, Phase, VmKind};
use rb_schema::session::STATE_ENTRY_KIND;
use serde_json::json;
use std::sync::Arc;

/// Longest state key, in bytes.
const KEY_MAX: usize = 128;

/// The owner a call is attributed to, as the entries record it.
fn owner_of(lua: &Lua) -> String {
    rb_lua::attribution::effective(lua).owner.key()
}

fn check_key(what: &str, key: &str) -> mlua::Result<()> {
    if key.is_empty() || key.len() > KEY_MAX {
        return Err(fail(
            what,
            format!("the key must be 1 to {KEY_MAX} bytes, not {}", key.len()),
        ));
    }
    Ok(())
}

pub fn install(lua: &Lua, bridge: Arc<Bridge>) -> mlua::Result<()> {
    let namespace = super::super::namespace(lua, "session")?;
    id(lua, &namespace)?;
    entries(lua, &namespace, &bridge)?;
    state(lua, &namespace, &bridge)?;
    read_files(lua, &namespace, &bridge)?;
    transcript(lua, &namespace, &bridge)?;
    diag_host(lua, &bridge)?;
    set_title(lua, &namespace, &bridge)?;
    rewind(lua, &namespace, &bridge)?;
    Ok(())
}

fn id(lua: &Lua, namespace: &Table) -> mlua::Result<()> {
    namespace.set(
        "id",
        lua.create_function(|lua, ()| callback_session(lua, "rb.session.id"))?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.session.id",
            "fun(): string",
            "The session the running callback serves: the parent's or a child's.",
        )
        .phase(Phase::Run)
        .vms(&[VmKind::Session]),
    )
}

fn entries(lua: &Lua, namespace: &Table, bridge: &Arc<Bridge>) -> mlua::Result<()> {
    const APPEND: &str = "rb.session.append";
    let host = bridge.clone();
    namespace.set(
        "append",
        lua.create_function(
            move |lua, (kind, data, opts): (String, Value, Option<Table>)| {
                let session = callback_session(lua, APPEND)?;
                let root = wants_root(APPEND, opts)?;
                if !rb_agent::inject::valid_name(&kind) || kind.starts_with("__") {
                    return Err(fail(
                        APPEND,
                        format!(
                            "the kind {kind:?} is not [a-z0-9_.-]{{1,64}}, or it starts with \
                             __, which the host keeps for itself"
                        ),
                    ));
                }
                let data = rb_lua::json::from_lua(&data)
                    .map_err(|e| fail(APPEND, format!("data: {e}")))?;
                let host = host.get(APPEND)?;
                let session = if root {
                    host.root_session(&session)
                } else {
                    session
                };
                host.append(&session, &owner_of(lua), &kind, data)
                    .map_err(|e| fail(APPEND, e))
            },
        )?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.session.append",
            "fun(kind: string, data: json, opts?: { root: boolean })",
            "Keep a record in the session, anchored at the current message. It is never sent to a model, \
             and a rewind that cuts the transcript before it removes it. `root = true` writes to the \
             top-level session of the callback's tree.",
        )
        .phase(Phase::Run)
        .vms(&[VmKind::Session]),
    )?;

    const ENTRIES: &str = "rb.session.entries";
    let host = bridge.clone();
    namespace.set(
        "entries",
        lua.create_function(move |lua, (kind, opts): (Option<String>, Option<Table>)| {
            let session = callback_session(lua, ENTRIES)?;
            let root = wants_root(ENTRIES, opts)?;
            let host = host.get(ENTRIES)?;
            let session = if root {
                host.root_session(&session)
            } else {
                session
            };
            let owner = owner_of(lua);
            let rows: Vec<serde_json::Value> = host
                .entries(&session)
                .into_iter()
                .filter(|entry| entry.plugin == owner && entry.kind != STATE_ENTRY_KIND)
                .filter(|entry| kind.as_deref().is_none_or(|kind| entry.kind == kind))
                .map(|entry| {
                    json!({
                        "kind": entry.kind,
                        "at_message": entry.at_message,
                        "data": entry.data,
                    })
                })
                .collect();
            rb_lua::json::to_lua(lua, &serde_json::Value::Array(rows))
        })?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.session.entries",
            "fun(kind?: string, opts?: { root: boolean }): { kind: string, at_message: integer, data: json }[]",
            "The calling plugin's records on the active transcript, oldest first. `at_message` is how many \
             messages the transcript held when it was written.",
        )
        .phase(Phase::Run)
        .vms(&[VmKind::Session]),
    )
}

fn state(lua: &Lua, namespace: &Table, bridge: &Arc<Bridge>) -> mlua::Result<()> {
    let state = child_table(namespace, lua, "state")?;

    const GET: &str = "rb.session.state.get";
    let host = bridge.clone();
    state.set(
        "get",
        lua.create_function(move |lua, (key, opts): (String, Option<Table>)| {
            let session = callback_session(lua, GET)?;
            let root = wants_root(GET, opts)?;
            check_key(GET, &key)?;
            let host = host.get(GET)?;
            let session = if root {
                host.root_session(&session)
            } else {
                session
            };
            // A value of nil clears a key, so null reads back as absent.
            match host
                .state_get(&session, &owner_of(lua), &key)
                .filter(|value| !value.is_null())
            {
                Some(value) => rb_lua::json::to_lua(lua, &value),
                None => Ok(Value::Nil),
            }
        })?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.session.state.get",
            "fun(key: string, opts?: { root: boolean }): json",
            "The value the calling plugin last set for `key` in the session, or nil. A rewind brings back \
             the value the kept messages had.",
        )
        .phase(Phase::Run)
        .vms(&[VmKind::Session]),
    )?;

    const SET: &str = "rb.session.state.set";
    let host = bridge.clone();
    state.set(
        "set",
        lua.create_function(
            move |lua, (key, value, opts): (String, Value, Option<Table>)| {
                let session = callback_session(lua, SET)?;
                let root = wants_root(SET, opts)?;
                check_key(SET, &key)?;
                let value =
                    rb_lua::json::from_lua(&value).map_err(|e| fail(SET, format!("value: {e}")))?;
                let host = host.get(SET)?;
                let session = if root {
                    host.root_session(&session)
                } else {
                    session
                };
                host.state_set(&session, &owner_of(lua), &key, value)
                    .map_err(|e| fail(SET, e))
            },
        )?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.session.state.set",
            "fun(key: string, value: json, opts?: { root: boolean })",
            "Set `key` for the calling plugin in the session. Writes for one key within one message leave \
             the last value, and setting nil clears the key. Stored with the session, so a rewind brings \
             back older values.",
        )
        .phase(Phase::Run)
        .vms(&[VmKind::Session]),
    )
}

fn read_file_json(file: ReadFile) -> serde_json::Value {
    json!({
        "path": file.path,
        "read_at": file.read_at,
        "mtime": file.mtime,
        "mtime_ns": file.mtime_ns,
        "sha256": file.sha256,
        "bytes": file.bytes,
    })
}

fn read_files(lua: &Lua, namespace: &Table, bridge: &Arc<Bridge>) -> mlua::Result<()> {
    const WHAT: &str = "rb.session.read_files";
    let host = bridge.clone();
    let function = rb_lua::actor::waiting_function(lua, WHAT, move |lua, ()| {
        let session = callback_session(lua, WHAT)?;
        let files = host.get(WHAT)?.read_files(&session);
        Ok(async move {
            let files = files.await.map_err(|e| format!("{WHAT}: {e}"))?;
            Ok::<_, String>(Json(serde_json::Value::Array(
                files.into_iter().map(read_file_json).collect(),
            )))
        })
    })?;
    namespace.set("read_files", function)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.session.read_files",
            "fun(): { path: string, read_at: number, mtime: number, mtime_ns: integer, sha256: string, bytes: integer }[]",
            "The files the session's file tools read or wrote, as the read cache holds them: when, the \
             modification time then, and the length and SHA-256 of the content. A rewind clears the \
             cache.",
        )
        .phase(Phase::Run)
        .is_async()
        .vms(&[VmKind::Session]),
    )
}

fn transcript(lua: &Lua, namespace: &Table, bridge: &Arc<Bridge>) -> mlua::Result<()> {
    const WHAT: &str = "rb.session.transcript";
    let host = bridge.clone();
    let function = rb_lua::actor::waiting_function(lua, WHAT, move |lua, ()| {
        let session = callback_session(lua, WHAT)?;
        let transcript = host.get(WHAT)?.transcript(&session);
        Ok(async move {
            let transcript = transcript.await.map_err(|e| format!("{WHAT}: {e}"))?;
            Ok::<_, String>(Json(transcript))
        })
    })?;
    namespace.set("transcript", function)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.session.transcript",
            "fun(): { id: string, title: string, working_dir: string?, provider_name: string, model_name: string, created_at: integer, updated_at: integer, messages: table[] }",
            "The session as saved: its header fields and every message with its content blocks, \
             the transcript types of the JSON lines export (`type` names the block: `text`, \
             `tool_use`, `tool_result`, ...). `title` is the name to show. A turn in progress has \
             not saved its newest messages yet. This is what `rb.export.markdown.render` takes.",
        )
        .phase(Phase::Run)
        .is_async()
        .vms(&[VmKind::Session]),
    )
}

/// `rb.diag.host()`: the daemon's side of the health checks. The `rb.diag`
/// table comes from `rb-lua`, which every VM has.
fn diag_host(lua: &Lua, bridge: &Arc<Bridge>) -> mlua::Result<()> {
    const WHAT: &str = "rb.diag.host";
    let host = bridge.clone();
    let function = rb_lua::actor::waiting_function(lua, WHAT, move |lua, ()| {
        let session = callback_session(lua, WHAT)?;
        let report = host.get(WHAT)?.health_report(&session);
        Ok(async move {
            let report = report.await.map_err(|e| format!("{WHAT}: {e}"))?;
            Ok::<_, String>(Json(report))
        })
    })?;
    let diag: Table = rb_lua::rb_table(lua)?.get("diag")?;
    diag.set("host", function)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.diag.host",
            "fun(): { version: string?, providers: { name: string, kind: string, source: string, auth: string, detail: string?, ok: boolean }[], current: string, types: { dir: string, present: boolean, files: integer, version: string?, error: string? } }",
            "What the daemon knows for the health checks: the registered providers with how each \
             authenticates and whether a credential is there (`ok`; never the credential), the \
             type stubs in the cache directory with the build that wrote them (and the error of the last failed write), and the \
             build the daemon runs (`version`).",
        )
        .phase(Phase::Run)
        .is_async()
        .vms(&[VmKind::Session]),
    )
}

fn set_title(lua: &Lua, namespace: &Table, bridge: &Arc<Bridge>) -> mlua::Result<()> {
    const WHAT: &str = "rb.session.set_title";
    let host = bridge.clone();
    let function = rb_lua::actor::waiting_function(lua, WHAT, move |lua, text: String| {
        let session = callback_session(lua, WHAT)?;
        if text.trim().is_empty() {
            return Err(fail(WHAT, "the title is empty"));
        }
        let owner = owner_of(lua);
        let title = host.get(WHAT)?.set_title(&session, &owner, &text);
        Ok(async move { title.await.map(|_| ()).map_err(|e| format!("{WHAT}: {e}")) })
    })?;
    namespace.set("set_title", function)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.session.set_title",
            "fun(text: string)",
            "Name the session. The name is marked as automatic: a title the user set stands, and this call \
             is then ignored with a note in the log.",
        )
        .phase(Phase::Run)
        .is_async()
        .vms(&[VmKind::Session]),
    )
}

fn rewind(lua: &Lua, namespace: &Table, bridge: &Arc<Bridge>) -> mlua::Result<()> {
    const WHAT: &str = "rb.session.rewind";
    let host = bridge.clone();
    let function = rb_lua::actor::waiting_function(lua, WHAT, move |lua, index: i64| {
        let session = callback_session(lua, WHAT)?;
        if !rb_lua::actor::user_started(lua) {
            return Err(fail(
                WHAT,
                "only a command or a request the user started may rewind the session, not a hook",
            ));
        }
        let keep = usize::try_from(index)
            .map_err(|_| fail(WHAT, format!("the message index {index} is negative")))?;
        let done = host.get(WHAT)?.rewind(&session, keep);
        Ok(async move { done.await.map_err(|e| format!("{WHAT}: {e}")) })
    })?;
    namespace.set("rewind", function)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.session.rewind",
            "fun(message_index: integer)",
            "Cut the session back to its first `message_index` messages, and the plugin entries written \
             after them. The next message must start a user turn. Only a command or request the user \
             started may call it.",
        )
        .phase(Phase::Run)
        .is_async()
        .vms(&[VmKind::Session]),
    )
}
