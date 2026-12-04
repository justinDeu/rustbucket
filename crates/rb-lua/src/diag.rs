//! `rb.diag`: what the host knows about the state of the VM, for the health
//! checks of the `health` runtime component. The bindings only report. What
//! counts as a problem is the checks' business, written in Lua.
//!
//! - `rb.diag.inert()`: the calls the VM's inert namespaces took
//!   ([`crate::inert`]). Each is code that ran in the wrong VM.
//! - `rb.diag.setups()`: the plugins that registered `rb.plugin.setup` in
//!   this VM.
//! - `rb.diag.facts()`: what the host that built the VM recorded when the
//!   load ended: the config files that ran, the ones that failed, the project
//!   trust. A VM whose host recorded nothing answers an empty table.

use crate::doc::{FnDoc, Phase, bind};
use crate::inert::InertCalls;
use crate::json;
use crate::plugin_api::PluginApi;
use crate::shared::lock;
use mlua::{Lua, Table};
use serde_json::Value as Json;
use std::sync::{Arc, Mutex};

/// The record a host leaves in the VM at the end of a load.
#[derive(Clone, Default)]
struct Facts(Arc<Mutex<Json>>);

/// Record `facts` for `rb.diag.facts()`. A later call replaces the earlier.
pub fn set_facts(lua: &Lua, facts: Json) {
    match lua.app_data_ref::<Facts>() {
        Some(held) => *lock(&held.0) = facts,
        None => {
            lua.set_app_data(Facts(Arc::new(Mutex::new(facts))));
        }
    }
}

pub(crate) fn install(lua: &Lua, rb: &Table) -> mlua::Result<()> {
    let diag = lua.create_table()?;
    bind(
        lua,
        &diag,
        FnDoc::sig(
            "rb.diag.inert",
            "fun(): { path: string, vm: string, owner: string, source: string }[]",
            "The calls this VM's inert namespaces took, oldest first. A namespace of another VM \
             (`rb.ui` in a session) takes any call and does nothing, so a call here is code that \
             ran in the wrong VM. `source` is the file that made it.",
        )
        .phase(Phase::Run),
        |lua, ()| {
            let rows = lua.create_table()?;
            for (index, call) in InertCalls::of(lua).list().into_iter().enumerate() {
                let row = lua.create_table()?;
                row.set("path", call.path)?;
                row.set("vm", call.vm)?;
                row.set("owner", call.owner)?;
                row.set("source", call.source)?;
                rows.set(index + 1, row)?;
            }
            Ok(rows)
        },
    )?;
    bind(
        lua,
        &diag,
        FnDoc::sig(
            "rb.diag.setups",
            "fun(): table<string, boolean>",
            "The plugins that called `rb.plugin.setup` in this VM, by name.",
        )
        .phase(Phase::Run),
        |lua, ()| {
            let names = lua.create_table()?;
            for name in PluginApi::of(lua).registered_setups() {
                names.set(name, true)?;
            }
            Ok(names)
        },
    )?;
    bind(
        lua,
        &diag,
        FnDoc::sig(
            "rb.diag.facts",
            "fun(): table",
            "What the host recorded when the load ended. In a session: `files` (the config files \
             that ran, in order), `errors` (`{ path, message }` for the ones that failed), \
             `diagnostics` (problems that belong to no plugin, each with `severity`, `phase`, \
             `file`, `line`, `message`), `plugins` (`{ name, declares_config, halves }`) and \
             `trust` (`{ state, root, items }`). Empty when the host recorded nothing.",
        )
        .phase(Phase::Run),
        |lua, ()| {
            let facts = lua
                .app_data_ref::<Facts>()
                .map(|held| lock(&held.0).clone())
                .unwrap_or(Json::Null);
            match facts {
                Json::Null => lua.create_table().map(mlua::Value::Table),
                facts => json::to_lua_plain(lua, &facts),
            }
        },
    )?;
    rb.set("diag", diag)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Owner, Root};
    use std::time::Duration;

    fn vm() -> crate::Vm {
        let vm = crate::Vm::new(crate::VmOptions::default()).unwrap();
        crate::base::install(vm.lua()).unwrap();
        vm
    }

    fn run(vm: &crate::Vm, source: &str) {
        vm.with_root(Root::new(Owner::User, "init.lua".to_string()), || {
            vm.run_chunk("init.lua", source, Duration::from_secs(5))
        })
        .unwrap();
    }

    #[test]
    fn inert_calls_are_listed_with_their_file_and_owner() {
        let vm = vm();
        crate::inert::install(vm.lua(), "ui", "ui").unwrap();
        run(
            &vm,
            r#"rb.ui.keymap.set("insert", "<C-x>", "input.clear")
               local calls = rb.diag.inert()
               assert(#calls == 1, #calls)
               assert(calls[1].path == "rb.ui.keymap.set")
               assert(calls[1].vm == "ui")
               assert(calls[1].owner == "user")
               assert(calls[1].source == "init.lua")"#,
        );
    }

    #[test]
    fn a_vm_with_no_inert_call_answers_an_empty_list() {
        let vm = vm();
        run(&vm, "assert(#rb.diag.inert() == 0)");
    }

    #[test]
    fn facts_are_what_the_host_recorded_and_empty_before() {
        let vm = vm();
        run(&vm, "assert(next(rb.diag.facts()) == nil)");
        set_facts(
            vm.lua(),
            serde_json::json!({ "files": ["a.lua"], "trust": { "state": "Trusted" }, "n": null }),
        );
        run(
            &vm,
            r#"local facts = rb.diag.facts()
               assert(facts.files[1] == "a.lua")
               assert(facts.trust.state == "Trusted")
               assert(facts.n == nil, "null is nil for the host's own data")"#,
        );
        set_facts(vm.lua(), serde_json::json!({ "files": [] }));
        run(&vm, "assert(#rb.diag.facts().files == 0)");
    }

    #[test]
    fn setups_start_empty() {
        let vm = vm();
        run(&vm, "assert(next(rb.diag.setups()) == nil)");
    }
}
