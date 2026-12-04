//! The session VM's `rb` namespaces, one file each (`lua-api.md`).

pub mod access;
mod agents;
#[cfg(test)]
mod agents_tests;
pub mod ask;
pub mod r#async;
#[cfg(test)]
mod async_tests;
pub mod authority;
mod commands;
#[cfg(test)]
mod commands_tests;
pub mod context;
#[cfg(test)]
mod data_tests;
pub mod decide;
mod development;
mod emit;
mod env;
pub mod exec;
#[cfg(test)]
mod exec_tests;
mod fs;
#[cfg(test)]
mod fs_tests;
pub mod host;
#[cfg(test)]
mod host_calls_tests;
mod http;
#[cfg(test)]
mod http_tests;
mod inject;
mod model;
mod notify;
mod path;
mod permission_view;
pub mod permissions;
pub mod problems;
pub mod process;
#[cfg(test)]
mod process_tests;
pub mod prompt;
pub mod rpc;
mod session;
mod sessions;
mod skills;
pub mod spawn;
mod store;
/// Helpers for tests here and in the crates above; compiled always because
/// a dependency is never built with `cfg(test)`.
#[doc(hidden)]
pub mod test_support;
mod text;
pub mod timer;
pub mod tools;
pub mod trust;

use mlua::{IntoLua, Lua, Table, Value};
use rb_lua::doc::VmKind;
use std::sync::Arc;

pub use agents::AgentsApi;
pub use commands::{CommandsApi, RunRequest};
pub use context::{ContextCell, HostContext, SessionDir};
pub use skills::SkillsApi;

/// What the namespaces share with the host.
#[derive(Clone)]
pub struct ApiState {
    pub agents: AgentsApi,
    pub commands: CommandsApi,
    /// The handlers `rb.rpc.register` recorded.
    pub rpc: Arc<rpc::RpcApi>,
    pub skills: SkillsApi,
    pub tools: Arc<tools::ToolsApi>,
    /// The directories and the session the bindings run in.
    pub context: ContextCell,
    /// Where `rb.process` starts programs and what `rb.exec` wraps them in.
    pub process: process::ProcessApi,
    pub exec: Arc<exec::ExecApi>,
    pub spawn: Arc<spawn::SpawnApi>,
    pub timers: Arc<timer::TimerApi>,
    pub asynchronous: r#async::AsyncApi,
    /// The sections `rb.prompt` and the plugins' `prompts/` files register.
    pub prompt: Arc<prompt::PromptApi>,
}

/// Install every namespace in this directory. They reach the daemon's
/// sessions through `bridge`, and the daemon VM's `rb.sessions` reaches them
/// through `daemon`.
pub fn install(
    lua: &Lua,
    kind: VmKind,
    state: &ApiState,
    bridge: Arc<host::Bridge>,
    daemon: Arc<host::DaemonBridge>,
) -> mlua::Result<()> {
    ask::install(lua)?;
    trust::install(lua)?;
    r#async::install(lua, state.asynchronous.clone())?;
    timer::install(lua, state.timers.clone())?;
    env::install(lua)?;
    path::install(lua, state.context.clone())?;
    text::install(lua)?;
    fs::install(lua, state.context.clone())?;
    store::install(lua, state.context.clone())?;
    process::install(lua, state.process.clone())?;
    exec::install(lua, state.exec.clone())?;
    http::install(lua, state.context.clone())?;
    development::install(lua, bridge.clone())?;
    permission_view::install(lua, bridge.clone())?;
    notify::install(lua, bridge.clone())?;
    model::install(lua, bridge.clone())?;
    spawn::install(lua, state.spawn.clone(), bridge.clone())?;
    session::install(lua, bridge.clone())?;
    inject::install(lua, bridge.clone())?;
    emit::install(lua, bridge.clone())?;
    rpc::install(lua, state.rpc.clone())?;
    skills::install(lua, &state.skills)?;
    commands::install(lua, &state.commands)?;
    agents::install(lua, &state.agents)?;
    tools::install(lua, state.tools.clone())?;
    prompt::install(lua, state.prompt.clone())?;
    prompt::install_report(lua, bridge)?;
    if kind == VmKind::Daemon {
        sessions::install(lua, daemon)?;
    }
    Ok(())
}

/// `rb.vm` (`lua-api.md` 1.1): which VM the script runs in.
pub fn install_vm(lua: &Lua, kind: VmKind) -> mlua::Result<()> {
    let vm = lua.create_table()?;
    vm.set(
        "kind",
        match kind {
            VmKind::Session => "session",
            VmKind::Daemon => "daemon",
            VmKind::Ui => "ui",
        },
    )?;
    vm.set("scratch", false)?;
    rb_lua::rb_table(lua)?.set("vm", vm)
}

/// Set a string field of `rb.vm`.
pub fn set_vm_field(lua: &Lua, name: &str, value: &str) {
    if let Ok(vm) = rb_lua::rb_table(lua).and_then(|rb| rb.get::<Table>("vm")) {
        let _ = vm.set(name, value);
    }
}

/// Set `rb.vm.scratch`.
pub fn set_vm_scratch(lua: &Lua, scratch: bool) {
    if let Ok(vm) = rb_lua::rb_table(lua).and_then(|rb| rb.get::<Table>("vm")) {
        let _ = vm.set("scratch", scratch);
    }
}

/// What the plugin channel calls the owner of a call: the plugin's name, or
/// `user` and `project` for those files' own calls. No plugin may take either
/// name (`manifest::channel_owner_name`), or it would share their payloads and
/// rpc methods. Rust and the Lua the host ships (the owner `host`) have no
/// name, and core code never uses the channel.
fn channel_name(owner: &rb_lua::Owner) -> Option<String> {
    match owner {
        rb_lua::Owner::Plugin(name) => Some(name.clone()),
        rb_lua::Owner::User => Some("user".to_string()),
        rb_lua::Owner::Project => Some("project".to_string()),
        rb_lua::Owner::Host => None,
    }
}

/// Admit an effect before touching the outside world, including during bootstrap.
pub fn admit_effect(lua: &Lua, what: &str) -> mlua::Result<crate::admission::Operation> {
    crate::script::actor::ActorLink::of(lua)
        .expect("engine VM actor")
        .admit()
        .map_err(|error| fail(what, error))
}

/// An error in the form of `lua-api.md` 0.2: `<module>.<fn>: <reason>`.
fn fail(what: &str, reason: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::RuntimeError(format!("{what}: {reason}"))
}

/// The session the running callback serves, for a function that acts on "the
/// session" (plugins 8.5).
fn callback_session(lua: &Lua, what: &str) -> mlua::Result<String> {
    if let Some(session) = rb_lua::actor::current_session(lua) {
        return Ok(session);
    }
    if rb_lua::actor::in_callback(lua) {
        Err(fail(what, "no callback is running for a session"))
    } else {
        Err(fail(what, rb_lua::actor::AT_LOAD))
    }
}

/// JSON a waiting call hands back to Lua, `null` as `rb.json.null`.
struct Json(serde_json::Value);

impl IntoLua for Json {
    fn into_lua(self, lua: &Lua) -> mlua::Result<Value> {
        rb_lua::json::to_lua(lua, &self.0)
    }
}

/// The `rb.<name>` table, made when missing.
fn child_table(parent: &Table, lua: &Lua, name: &str) -> mlua::Result<Table> {
    match parent.get::<Option<Table>>(name)? {
        Some(table) => Ok(table),
        None => {
            let table = lua.create_table()?;
            parent.set(name, table.clone())?;
            Ok(table)
        }
    }
}

/// The options table of a call: its keys must be among `known`, and each
/// value is checked by the caller. `None` is no options.
fn options(what: &str, table: Option<Table>, known: &[&str]) -> mlua::Result<Vec<(String, Value)>> {
    let Some(table) = table else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair?;
        let Value::String(key) = key else {
            return Err(fail(what, "the options table has a key that is not a name"));
        };
        let key = key.to_str()?.to_string();
        if !known.contains(&key.as_str()) {
            return Err(fail(what, format!("unknown option {key:?}")));
        }
        found.push((key, value));
    }
    Ok(found)
}

/// Whether the options ask for the tree's top-level session (`root = true`).
fn wants_root(what: &str, table: Option<Table>) -> mlua::Result<bool> {
    match options(what, table, &["root"])?.pop() {
        None => Ok(false),
        Some((_, Value::Boolean(root))) => Ok(root),
        Some((key, _)) => Err(fail(what, format!("option {key} must be a boolean"))),
    }
}

#[cfg(test)]
mod vm_stub_tests {
    use super::*;

    /// The `rb.vm` stub names every field the table has and every kind.
    #[test]
    fn the_vm_stub_covers_the_real_rb_vm() {
        let stub = rb_lua::types::opt::VM_STUB;
        for kind in [VmKind::Session, VmKind::Daemon, VmKind::Ui] {
            let lua = Lua::new();
            install_vm(&lua, kind).expect("rb.vm");
            set_vm_field(&lua, "session_id", "s");
            let vm: Table = rb_lua::rb_table(&lua).unwrap().get("vm").unwrap();
            for pair in vm.pairs::<String, mlua::Value>() {
                let (key, _) = pair.unwrap();
                assert!(stub.contains(&format!("---@field {key} ")), "{key}");
            }
            let name: String = vm.get("kind").unwrap();
            assert!(stub.contains(&format!("\"{name}\"")), "{name}");
        }
    }
}
