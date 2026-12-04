//! `rb.notify` (`lua-api.md` 2.5): a status line for the clients of the
//! callback's session.
//!
//! The owner of the call is the notice's source, so the user sees which
//! plugin spoke. It is a line on the screen and nothing the model reads.

use super::host::{Bridge, Notice};
use super::{callback_session, fail, options};
use mlua::{Lua, Table, Value};
use rb_lua::attribution::effective;
use rb_lua::doc::{FnDoc, Phase, VmKind};
use rb_schema::ipc::NoticeLevel;
use std::sync::Arc;

const WHAT: &str = "rb.notify";
/// The longest text or title.
const MAX_BYTES: usize = 4096;

fn text(key: &str, value: &Value) -> mlua::Result<String> {
    match value {
        Value::String(text) => Ok(text.to_str()?.to_string()),
        _ => Err(fail(WHAT, format!("{key} must be a string"))),
    }
}

fn parse(table: Table) -> mlua::Result<Notice> {
    let mut notice = None;
    let mut title = None;
    let mut level = NoticeLevel::Info;
    let mut desktop = false;
    for (key, value) in options(WHAT, Some(table), &["text", "title", "level", "desktop"])? {
        match key.as_str() {
            "text" => notice = Some(text(&key, &value)?),
            "title" => title = Some(text(&key, &value)?),
            "level" => {
                level = match text(&key, &value)?.as_str() {
                    "info" => NoticeLevel::Info,
                    "warn" => NoticeLevel::Warn,
                    "error" => NoticeLevel::Error,
                    other => {
                        return Err(fail(
                            WHAT,
                            format!("level is {other:?}, expected info, warn or error"),
                        ));
                    }
                }
            }
            _ => match value {
                Value::Boolean(flag) => desktop = flag,
                _ => return Err(fail(WHAT, "desktop must be a boolean")),
            },
        }
    }
    let text = notice.ok_or_else(|| fail(WHAT, "text is required"))?;
    if text.trim().is_empty() {
        return Err(fail(WHAT, "text is empty"));
    }
    if text.len() > MAX_BYTES || title.as_ref().is_some_and(|t| t.len() > MAX_BYTES) {
        return Err(fail(
            WHAT,
            format!("text and title are at most {MAX_BYTES} bytes"),
        ));
    }
    Ok(Notice {
        text,
        title: title.filter(|title| !title.trim().is_empty()),
        level,
        desktop,
    })
}

pub fn install(lua: &Lua, bridge: Arc<Bridge>) -> mlua::Result<()> {
    let notify = lua.create_function(move |lua, table: Table| {
        let session = callback_session(lua, WHAT)?;
        let notice = parse(table)?;
        let source = match effective(lua).owner {
            rb_lua::Owner::Host => "user".to_string(),
            owner => owner.key(),
        };
        bridge
            .get(WHAT)?
            .notify(&session, &source, notice)
            .map_err(|e| fail(WHAT, e))
    })?;
    rb_lua::rb_table(lua)?.set("notify", notify)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            WHAT,
            "fun(n: { text: string, title: string?, level: string?, desktop: boolean? })",
            "Show a line to the clients of the callback's session, from the calling plugin. `level` is `info` (default), `warn` or `error`. `desktop = true` asks a client to raise a notification of the desktop's too, if it can. Only inside a callback.",
        )
        .phase(Phase::Run)
        .vms(&[VmKind::Session]),
    )
}
