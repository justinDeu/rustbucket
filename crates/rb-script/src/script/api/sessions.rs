//! `rb.sessions` (`lua-api.md` 18): the daemon VM's view of the sessions.
//!
//! A bridge or a notifier asks which sessions exist and who is attached. The
//! calls read what the engine holds and change nothing.

use super::host::{DaemonBridge, ListedSession};
use super::{Json, fail, options};
use mlua::{Lua, Table, Value};
use rb_lua::doc::{FnDoc, Phase, VmKind};
use serde_json::json;
use std::sync::Arc;

fn row(listed: ListedSession) -> serde_json::Value {
    let summary = listed.summary;
    json!({
        "id": summary.id,
        "title": summary.title.map(|title| title.text),
        "cwd": summary.working_dir,
        "updated_at": summary.updated_at,
        "active": listed.active,
        "message_count": summary.message_count,
        "clients": summary.clients,
    })
}

pub fn install(lua: &Lua, bridge: Arc<DaemonBridge>) -> mlua::Result<()> {
    let namespace = super::super::namespace(lua, "sessions")?;

    const LIST: &str = "rb.sessions.list";
    let host = bridge.clone();
    let list = rb_lua::actor::waiting_function(lua, LIST, move |_, filter: Option<Table>| {
        let mut cwd = None;
        let mut active = None;
        for (key, value) in options(LIST, filter, &["cwd", "active"])? {
            match (key.as_str(), value) {
                ("cwd", Value::String(text)) => cwd = Some(text.to_str()?.to_string()),
                ("active", Value::Boolean(flag)) => active = Some(flag),
                (key, _) => {
                    return Err(fail(LIST, format!("the option {key} has the wrong type")));
                }
            }
        }
        let rows = host.get(LIST)?.list(cwd, active);
        Ok(async move {
            let rows = rows.await.map_err(|e| format!("{LIST}: {e}"))?;
            Ok::<_, String>(Json(serde_json::Value::Array(
                rows.into_iter().map(row).collect(),
            )))
        })
    })?;
    namespace.set("list", list)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            LIST,
            "fun(filter: { cwd: string?, active: boolean? }?): { id: string, title: string?, cwd: string?, updated_at: integer, active: boolean, message_count: integer, clients: integer }[]",
            "The sessions the daemon can resume, newest first. `active` is whether the daemon has the \
             session open, and `clients` how many interactive clients are attached to it now.",
        )
        .phase(Phase::Run)
        .is_async()
        .vms(&[VmKind::Daemon]),
    )?;

    const INFO: &str = "rb.sessions.info";
    let host = bridge;
    let info = rb_lua::actor::waiting_function(lua, INFO, move |_, id: String| {
        let info = host.get(INFO)?.info(&id);
        Ok(async move {
            let info = info.await.map_err(|e| format!("{INFO}: {e}"))?;
            // No session is nil, not `rb.json.null`.
            info.map(|info| {
                serde_json::to_value(info)
                    .map(Json)
                    .map_err(|e| format!("{INFO}: {e}"))
            })
            .transpose()
        })
    })?;
    namespace.set("info", info)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            INFO,
            "fun(id: string): SessionInfo?",
            "One session as `SessionInfo` (`lua-api.md` 21.3), or nil when no session has the id.",
        )
        .phase(Phase::Run)
        .is_async()
        .vms(&[VmKind::Daemon]),
    )
}
