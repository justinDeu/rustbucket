//! `rb.env` (`lua-api.md` 1.2): the environment variables a plugin may read.
//!
//! A plugin sees the variables its manifest lists under `capabilities.env`,
//! or every one when it declares `true`. The user's files see them all. The
//! value is the daemon's: no client sends a snapshot of its own environment
//! yet.

use super::access::env_visible;
use super::authority::Caller;
use mlua::Lua;
use rb_lua::doc::{FnDoc, bind};

pub fn install(lua: &Lua) -> mlua::Result<()> {
    let ns = super::child_table(&rb_lua::rb_table(lua)?, lua, "env")?;
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.env.get",
            "fun(name: string): string?",
            "The value of an environment variable, or `nil` when it is not set or the plugin may not see it. Needs the `env` capability.",
        )
        .capability("env"),
        |lua, name: String| {
            let caller = Caller::now(lua);
            if !env_visible(lua, &caller, "rb.env.get", &name)? {
                return Ok(None);
            }
            Ok(std::env::var_os(&name).and_then(|value| value.into_string().ok()))
        },
    )?;
    Ok(())
}
