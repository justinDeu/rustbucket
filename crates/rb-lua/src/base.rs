//! The core `rb` namespaces every VM kind has (`lua-api.md` section 1):
//! `rb.api_level`, `rb.has`, `rb.log`, `rb.json`, `rb.rtp` and
//! `rb.plugin` (`name` and `root` here, the rest in `plugin_api`).
//!
//! Log lines go to `tracing`. A tracing target is a constant, so the three
//! targets are `rustbucket::plugin` with a `plugin` field for plugin code, and
//! `rustbucket::lua::user` and `rustbucket::lua::project` for the user's and the project's
//! files. Lua the host ships logs to `rustbucket::lua::host`.

use crate::API_LEVEL;
use crate::attribution::{Owner, effective};
use crate::doc::{FnDoc, bind};
use crate::json;
use crate::runtime_path;
use crate::shared::{Shared, lock};
use crate::vm::rb_table;
use mlua::{Lua, LuaSerdeExt, Table, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

macro_rules! level_fn {
    ($name:ident, $level:ident) => {
        fn $name(owner: &Owner, message: &str, fields: &str) {
            match owner {
                Owner::User => {
                    tracing::$level!(target: "rustbucket::lua::user", fields = %fields, "{message}")
                }
                Owner::Project => {
                    tracing::$level!(target: "rustbucket::lua::project", fields = %fields, "{message}")
                }
                Owner::Host => {
                    tracing::$level!(target: "rustbucket::lua::host", fields = %fields, "{message}")
                }
                Owner::Plugin(name) => {
                    tracing::$level!(target: "rustbucket::plugin", plugin = %name, fields = %fields, "{message}")
                }
            }
        }
    };
}

level_fn!(trace_line, trace);
level_fn!(debug_line, debug);
level_fn!(info_line, info);
level_fn!(warn_line, warn);
level_fn!(error_line, error);

/// Write one log line as `owner`. `fields` is JSON text, or empty.
pub fn emit(level: Level, owner: &Owner, message: &str, fields: &str) {
    match level {
        Level::Trace => trace_line(owner, message, fields),
        Level::Debug => debug_line(owner, message, fields),
        Level::Info => info_line(owner, message, fields),
        Level::Warn => warn_line(owner, message, fields),
        Level::Error => error_line(owner, message, fields),
    }
}

fn err(function: &str, reason: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::RuntimeError(format!("{function}: {reason}"))
}

/// Install the core namespaces on the table of bindings.
pub fn install(lua: &Lua) -> mlua::Result<()> {
    let rb = rb_table(lua)?;
    rb.set("api_level", API_LEVEL)?;
    register_has(lua, &rb)?;
    register_log(lua, &rb)?;
    register_json(lua, &rb)?;
    register_rtp(lua, &rb)?;
    register_plugin(lua, &rb)?;
    crate::diag::install(lua, &rb)?;
    Ok(())
}

fn register_has(lua: &Lua, rb: &Table) -> mlua::Result<()> {
    bind(
        lua,
        rb,
        FnDoc::sig(
            "rb.has",
            "fun(feature: string): boolean",
            "Whether the VM has a feature, such as `\"mcp\"` or `\"ui\"`.",
        ),
        |lua, feature: String| Ok(lock(&Shared::of(lua)?.features).contains(&feature)),
    )
}

fn register_log(lua: &Lua, rb: &Table) -> mlua::Result<()> {
    let log = lua.create_table()?;
    for (name, level) in [
        ("trace", Level::Trace),
        ("debug", Level::Debug),
        ("info", Level::Info),
        ("warn", Level::Warn),
        ("error", Level::Error),
    ] {
        bind(
            lua,
            &log,
            FnDoc::sig(
                &format!("rb.log.{name}"),
                "fun(msg: string, fields: table<string, json>?)",
                &format!("Write a {name} line to the log, as the calling owner."),
            ),
            move |lua, (message, fields): (String, Option<Value>)| {
                let fields = match fields {
                    Some(value) => json::from_lua(&value)
                        .map_err(|e| err(&format!("rb.log.{name}"), e))?
                        .to_string(),
                    None => String::new(),
                };
                emit(level, &effective(lua).owner, &message, &fields);
                Ok(())
            },
        )?;
    }
    rb.set("log", log)
}

fn register_json(lua: &Lua, rb: &Table) -> mlua::Result<()> {
    let table = lua.create_table()?;
    table.set("null", lua.null())?;
    bind(
        lua,
        &table,
        FnDoc::sig(
            "rb.json.encode",
            "fun(value: json, opts: { pretty: boolean?, sort_keys: boolean? }?): string",
            "Encode a value as JSON text. An empty table is `{}`. Use `rb.json.array` for `[]`.",
        ),
        |_, (value, opts): (Value, Option<Table>)| {
            let pretty = match &opts {
                Some(opts) => opts.get::<Option<bool>>("pretty")?.unwrap_or(false),
                None => false,
            };
            let value = json::from_lua(&value).map_err(|e| err("rb.json.encode", e))?;
            let text = if pretty {
                serde_json::to_string_pretty(&value)
            } else {
                serde_json::to_string(&value)
            };
            text.map_err(|e| err("rb.json.encode", e))
        },
    )?;
    bind(
        lua,
        &table,
        FnDoc::sig(
            "rb.json.decode",
            "fun(text: string): json",
            "Decode JSON text. `null` becomes `rb.json.null`.",
        ),
        |lua, text: String| {
            let value: serde_json::Value =
                serde_json::from_str(&text).map_err(|e| err("rb.json.decode", e))?;
            json::to_lua(lua, &value)
        },
    )?;
    bind(
        lua,
        &table,
        FnDoc::sig(
            "rb.json.array",
            "fun(t: table): table",
            "Mark a table as an array, so `encode` writes `[]` for an empty one.",
        ),
        |lua, table: Table| {
            table.set_metatable(Some(lua.array_metatable()))?;
            Ok(table)
        },
    )?;
    rb.set("json", table)
}

fn register_rtp(lua: &Lua, rb: &Table) -> mlua::Result<()> {
    let rtp = lua.create_table()?;
    bind(
        lua,
        &rtp,
        FnDoc::sig(
            "rb.rtp.list",
            "fun(): { root: string, origin: string, plugin: string? }[]",
            "The module roots, highest priority first.",
        ),
        |lua, ()| {
            let out = lua.create_table()?;
            for (index, root) in runtime_path::module_roots(lua)?.iter().enumerate() {
                let row = lua.create_table()?;
                row.set("root", root.path())?;
                row.set("origin", root.origin.as_str())?;
                row.set("plugin", root.plugin.as_deref())?;
                out.set(index + 1, row)?;
            }
            Ok(out)
        },
    )?;
    bind(
        lua,
        &rtp,
        FnDoc::sig(
            "rb.rtp.find",
            "fun(rel: string): string?",
            "The first file at a relative path across the roots.",
        ),
        |lua, rel: String| {
            let roots = runtime_path::module_roots(lua)?;
            Ok(runtime_path::find_all(&roots, &rel).into_iter().next())
        },
    )?;
    bind(
        lua,
        &rtp,
        FnDoc::sig(
            "rb.rtp.find_all",
            "fun(rel: string): string[]",
            "Every file at a relative path across the roots, highest first.",
        ),
        |lua, rel: String| {
            let roots = runtime_path::module_roots(lua)?;
            Ok(runtime_path::find_all(&roots, &rel))
        },
    )?;
    rb.set("rtp", rtp)
}

fn register_plugin(lua: &Lua, rb: &Table) -> mlua::Result<()> {
    let plugin = lua.create_table()?;
    bind(
        lua,
        &plugin,
        FnDoc::sig(
            "rb.plugin.name",
            "fun(): string?",
            "The effective owner's plugin name, `nil` for the user's and the project's files.",
        ),
        |lua, ()| Ok(effective(lua).owner.plugin().map(str::to_string)),
    )?;
    bind(
        lua,
        &plugin,
        FnDoc::sig(
            "rb.plugin.root",
            "fun(): string",
            "The effective owner's root: a path, or `bundled:<name>`.",
        ),
        |lua, ()| {
            let owner = effective(lua).owner;
            let Some(name) = owner.plugin() else {
                return Err(err("rb.plugin.root", "not called by a plugin"));
            };
            runtime_path::module_roots(lua)?
                .iter()
                .find(|root| root.plugin.as_deref() == Some(name))
                .map(|root| root.path())
                .ok_or_else(|| err("rb.plugin.root", format!("plugin {name} has no root")))
        },
    )?;
    crate::plugin_api::install(lua, &plugin)?;
    crate::plugin_spec::install(lua, rb)?;
    rb.set("plugin", plugin)
}
