//! Integration tests of the Lua kit.

mod lazy;
mod sandbox;
mod vm;

use rb_lua::attribution::{check_registration, effective};
use rb_lua::doc::{FnDoc, bind};
use rb_lua::mlua::{self, FromLuaMulti};
use rb_lua::{Env, EnvSpec, Root, Vm, VmOptions, base};
use std::time::Duration;

pub const BUDGET: Duration = Duration::from_secs(5);

/// A VM with no global `rb`, the core namespaces, and two probes:
/// `rb.whoami()` returns the effective owner, `rb.register(what)` is a
/// registration that returns it.
pub struct Rig {
    pub vm: Vm,
}

impl Default for Rig {
    fn default() -> Self {
        Self::new()
    }
}

impl Rig {
    pub fn new() -> Self {
        let vm = Vm::new(VmOptions {
            global_rb: false,
            ..VmOptions::default()
        })
        .expect("vm");
        base::install(&vm).expect("base");
        let rb = vm.rb().expect("rb");
        bind(
            &vm,
            &rb,
            FnDoc::sig("rb.whoami", "fun(): string", "the effective owner"),
            |lua, ()| {
                let attribution = effective(lua);
                Ok(match attribution.also {
                    Some(also) => format!("{}+{}", attribution.owner.key(), also.key()),
                    None => attribution.owner.key(),
                })
            },
        )
        .expect("whoami");
        bind(
            &vm,
            &rb,
            FnDoc::sig("rb.register", "fun(what: string): string", "a registration"),
            |lua, what: String| Ok(check_registration(lua, &what)?.owner.key()),
        )
        .expect("register");
        Self { vm }
    }

    pub fn plugin(&self, name: &str) -> Env {
        self.vm.new_env(EnvSpec::bundled(name)).expect("plugin env")
    }

    pub fn user(&self) -> Env {
        self.vm.new_env(EnvSpec::user()).expect("user env")
    }

    pub fn project(&self) -> Env {
        self.vm.new_env(EnvSpec::project()).expect("project env")
    }

    pub fn run(&self, env: &Env, source: &str) -> mlua::Result<()> {
        self.vm.run_chunk_in(env, "test.lua", source, BUDGET)
    }

    /// Evaluate `source` in `env` as its owner's code and return the value.
    pub fn eval<T: FromLuaMulti>(&self, env: &Env, source: &str) -> mlua::Result<T> {
        let root = Root::new(env.owner().clone(), "eval");
        self.vm.with_root(root, || {
            self.vm
                .load(source)
                .set_name(env.chunk_name("eval.lua"))
                .set_environment(env.table().clone())
                .eval()
        })
    }
}
