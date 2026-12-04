//! Waiting calls (plugins 8.2): a host function that starts an operation and
//! yields the callback's coroutine until it ends.
//!
//! A Rust function cannot yield, so a waiting function is a small Lua wrapper
//! around a Rust `begin`. `begin` checks that it runs on a host coroutine,
//! starts the operation on the actor's runtime and returns. The wrapper then
//! yields a mark only the host can make. The actor sees the mark, parks the
//! coroutine, and resumes it with the operation's result once it ends.

use super::{Current, Msg, Outcome, Scope};
use crate::attribution::BOOTSTRAP_CHUNK;
use crate::shared::{Shared, lock};
use mlua::{
    FromLuaMulti, Function, IntoLuaMulti, LightUserData, Lua, MetaMethod, MultiValue, UserData,
    UserDataMethods, Value,
};
use std::future::Future;
use std::os::raw::c_void;
use tokio_util::sync::CancellationToken;

/// The values only the host makes: the mark a waiting call yields, and the
/// token the host resumes it with. Each is the address of its own static.
static MARK: u8 = 1;
static TOKEN: u8 = 2;

fn mark() -> LightUserData {
    LightUserData(&MARK as *const u8 as *mut c_void)
}

fn token() -> LightUserData {
    LightUserData(&TOKEN as *const u8 as *mut c_void)
}

pub(crate) fn is_mark(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::LightUserData(data)) if *data == mark())
}

/// `rb.Cancelled`: the error value a callback gets at its next wait once its
/// scope has ended.
struct CancelledValue;

impl UserData for CancelledValue {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::ToString, |_, _, ()| Ok("rb.Cancelled"));
    }
}

const CANCELLED_TEXT: &str = "rb.Cancelled";

/// The wrapper every waiting function shares. It runs as the bootstrap's
/// chunk, so attribution looks past its frame to the caller's.
const FACTORY: &str = r#"
local MARK, TOKEN, CANCELLED = ...
local yield, error = coroutine.yield, error
local function settle(token, ok, ...)
  if token ~= TOKEN then error("a host coroutine was resumed by script code", 0) end
  if ok then return ... end
  error((...), 0)
end
return function(begin)
  return function(...)
    if begin(...) == false then error(CANCELLED, 0) end
    return settle(yield(MARK))
  end
end
"#;

/// Set up waiting functions and `rb.Cancelled` in `lua`.
pub(crate) fn install(lua: &Lua) -> mlua::Result<()> {
    let shared = Shared::of(lua)?;
    if lock(&shared.wait_factory).is_some() {
        return Ok(());
    }
    let cancelled = lua.create_userdata(CancelledValue)?;
    let factory: Function =
        lua.load(FACTORY)
            .set_name(BOOTSTRAP_CHUNK)
            .call((mark(), token(), cancelled.clone()))?;
    crate::vm::rb_table(lua)?.set("Cancelled", cancelled.clone())?;
    *lock(&shared.cancelled) = Some(lua.create_registry_value(cancelled)?);
    *lock(&shared.wait_factory) = Some(lua.create_registry_value(factory)?);
    Ok(())
}

/// The value `rb.Cancelled`.
pub fn cancelled(lua: &Lua) -> mlua::Result<Value> {
    let shared = Shared::of(lua)?;
    let key = lock(&shared.cancelled);
    match key.as_ref() {
        Some(key) => lua.registry_value(key),
        None => Err(mlua::Error::RuntimeError(
            "this VM has no actor, so nothing is ever cancelled".to_string(),
        )),
    }
}

pub(crate) fn cancelled_error() -> mlua::Error {
    mlua::Error::RuntimeError(CANCELLED_TEXT.to_string())
}

/// Whether a callback failed because its scope ended: it raised
/// `rb.Cancelled`, or never started.
pub(crate) fn is_cancelled_error(error: &mlua::Error) -> bool {
    let text = error.to_string();
    text == CANCELLED_TEXT
        || text.starts_with(&format!("runtime error: {CANCELLED_TEXT}"))
        || text.starts_with(CANCELLED_TEXT)
}

/// The values that resume a parked coroutine with an error.
pub(crate) fn failure(lua: &Lua, message: &str) -> mlua::Result<MultiValue> {
    (token(), false, message).into_lua_multi(lua)
}

fn cancelled_outcome(lua: &Lua) -> mlua::Result<MultiValue> {
    (token(), false, cancelled(lua)?).into_lua_multi(lua)
}

/// The host coroutine that runs now, if the caller is one.
fn current(lua: &Lua) -> Option<Current> {
    let shared = Shared::of(lua).ok()?;
    let current = super::current(&shared)?;
    (lua.current_thread().to_pointer() as usize == current.thread).then_some(current)
}

/// The session of the callback that runs now: the session-implicit calls of
/// plugins 8.5 resolve to it. A coroutine the script made runs on behalf of
/// the callback that resumes it, so it has the same session.
pub fn current_session(lua: &Lua) -> Option<String> {
    let shared = Shared::of(lua).ok()?;
    super::current(&shared).and_then(|current| current.session)
}

/// Whether the callback that runs now was started by the user (a command or
/// a request of theirs), not by an event.
pub fn user_started(lua: &Lua) -> bool {
    Shared::of(lua)
        .ok()
        .and_then(|shared| super::current(&shared))
        .is_some_and(|current| current.user_started)
}

/// What an effectful call says when it runs while the files load.
pub const AT_LOAD: &str = "runs in a callback, not while the files load";

/// Refuse an effect while the files load: it has a place in a callback (an
/// event handler, a command, a tool, a timer), never at the top level of a
/// file, so a load is free of side effects (overhaul decision 2).
pub fn refuse_at_load(lua: &Lua, what: &str) -> mlua::Result<()> {
    let loading = Shared::of(lua).is_ok_and(|shared| shared.is_loading());
    if loading && !in_callback(lua) {
        return Err(mlua::Error::RuntimeError(format!("{what}: {AT_LOAD}")));
    }
    Ok(())
}

/// Whether a callback runs now: false while loading and in sync contexts,
/// and on any thread but the actor's.
pub fn in_callback(lua: &Lua) -> bool {
    Shared::of(lua)
        .map(|shared| super::current(&shared).is_some())
        .unwrap_or(false)
}

/// The token of `scope` for a task the running callback starts: a callback
/// task ends with the callback, the others with the callback's turn, session
/// or VM (plugins 8.6).
pub fn scope_token(lua: &Lua, scope: Scope) -> mlua::Result<CancellationToken> {
    let shared = Shared::of(lua)?;
    let current =
        super::current(&shared).ok_or_else(|| mlua::Error::RuntimeError(AT_LOAD.to_string()))?;
    if scope == Scope::Callback {
        return Ok(current.token.child_token());
    }
    let link = lock(&shared.actor)
        .clone()
        .ok_or_else(|| mlua::Error::RuntimeError("this VM has no actor".to_string()))?;
    Ok(link
        .scopes()
        .token(scope, current.session.as_deref())
        .child_token())
}

/// A Lua function that waits (plugins 8.2). When Lua calls it, `start` runs on
/// the actor with the arguments and returns the operation, a future the
/// actor's runtime drives. The calling coroutine yields until it ends and
/// then returns its value, or raises its error text. `name` is the Lua name,
/// for errors.
///
/// It raises [`AT_LOAD`] during load, `cannot wait here`
/// in a sync context, and `cannot wait here: use rb.async.run` in a coroutine
/// the script made. When the callback's scope ends, the operation is dropped
/// and the call raises `rb.Cancelled`.
pub fn waiting_function<A, F, Fut, T>(
    lua: &Lua,
    name: &'static str,
    start: F,
) -> mlua::Result<Function>
where
    A: FromLuaMulti,
    F: Fn(&Lua, A) -> mlua::Result<Fut> + Send + 'static,
    Fut: Future<Output = Result<T, String>> + Send + 'static,
    T: IntoLuaMulti + Send + 'static,
{
    let begin = lua.create_function(move |lua, args: A| {
        let Some(current) = current(lua) else {
            let shared = Shared::of(lua)?;
            let reason = if super::current(&shared).is_some() {
                "cannot wait here: use rb.async.run"
            } else if shared.is_loading() {
                AT_LOAD
            } else {
                "cannot wait here"
            };
            return Err(mlua::Error::RuntimeError(format!("{name}: {reason}")));
        };
        if current.token.is_cancelled() {
            return Ok(false);
        }
        let operation = start(lua, args)?;
        let Current {
            id,
            token: scope,
            tx,
            runtime,
            ..
        } = current;
        runtime.spawn(async move {
            let outcome: Outcome = tokio::select! {
                biased;
                _ = scope.cancelled() => Box::new(cancelled_outcome),
                result = operation => match result {
                    Ok(value) => Box::new(move |lua: &Lua| {
                        let mut values = value.into_lua_multi(lua)?;
                        values.push_front(Value::Boolean(true));
                        values.push_front(Value::LightUserData(token()));
                        Ok(values)
                    }),
                    Err(message) => Box::new(move |lua: &Lua| failure(lua, &message)),
                },
            };
            let _ = tx.send(Msg::Resume { task: id, outcome });
        });
        Ok(true)
    })?;
    let shared = Shared::of(lua)?;
    let factory: Function = {
        let key = lock(&shared.wait_factory);
        let key = key
            .as_ref()
            .ok_or_else(|| mlua::Error::RuntimeError(format!("{name}: this VM has no actor")))?;
        lua.registry_value(key)?
    };
    factory.call(begin)
}
