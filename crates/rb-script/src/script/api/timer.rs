//! `rb.timer` (`lua-api.md` 1.10): callbacks that run later.
//!
//! A timer is a task of the plugin's scope: a coroutine that sleeps and then
//! calls the function, so the function may wait like any callback. It has the
//! owner and the session of the code that made it. One made while the files
//! load is held until the load ends (`LuaHost::start_timers`) and belongs to
//! the VM's top-level session. A repeating timer skips the ticks it was too
//! slow for and never runs two ticks at once.

use super::r#async::{AsyncApi, plain_message};
use super::context::ContextCell;
use super::fail;
use crate::script::actor::ActorLink;
use mlua::{Function, Lua, MultiValue, RegistryKey, UserData, UserDataMethods, Value};
use rb_lua::actor::{Callback, Scope};
use rb_lua::attribution::{Root, current_root};
use rb_lua::doc::{FnDoc, Phase, VmKind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio_util::sync::CancellationToken;

/// The shortest period of `every`, in milliseconds.
pub const MIN_EVERY_MS: u64 = 100;

const BODY_KEY: &str = "rb.timer.body";

/// The coroutine of a timer, in Lua so that it waits the way any callback
/// does.
const BODY: &str = r#"
local sleep, now, report, enter, leave = ...
return function(fn, ms, every)
  return function()
    if not every then
      sleep(ms)
      local lease = enter()
      local ok, err = pcall(fn)
      leave(lease)
      if not ok then error(err) end
      return
    end
    local at = now() + ms
    while true do
      local delay = at - now()
      if delay > 0 then sleep(delay) end
      local lease = enter()
      local ok, err = pcall(fn)
      leave(lease)
      if not ok then report(err) end
      at = at + ms
      local t = now()
      if at <= t then at = at + ms * ((t - at) // ms + 1) end
    end
  end
end
"#;

struct Tick(Option<crate::admission::Operation>);
impl UserData for Tick {}

/// The handle `rb.timer.after` and `every` return.
struct Timer(CancellationToken);

impl UserData for Timer {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("cancel", |_, timer, ()| {
            timer.0.cancel();
            Ok(())
        });
    }
}

/// A timer ready to start.
struct Launch {
    function: RegistryKey,
    ms: u64,
    every: bool,
    root: Root,
    session: Option<String>,
    token: CancellationToken,
}

/// The timers of one VM.
pub struct TimerApi {
    pending: Mutex<Vec<Launch>>,
    started: AtomicBool,
    context: ContextCell,
    asynchronous: AsyncApi,
}

impl TimerApi {
    pub fn new(context: ContextCell, asynchronous: AsyncApi) -> Self {
        Self {
            pending: Mutex::new(Vec::new()),
            started: AtomicBool::new(false),
            context,
            asynchronous,
        }
    }

    fn launch(&self, actor: &ActorLink, launch: Launch) {
        let Launch {
            function,
            ms,
            every,
            root,
            session,
            token,
        } = launch;
        let owner = root.owner.key();
        let spec = Callback {
            label: format!("timer of {}", root.label),
            root,
            session,
            user_started: false,
            budget: self.asynchronous.budget(),
            exceeded: "timer budget exceeded",
        };
        let started = actor.raw().start(
            spec,
            token,
            move |lua| {
                let body: Function = lua.named_registry_value(BODY_KEY)?;
                let function: Function = lua.registry_value(&function)?;
                let run: Function = body.call((function, ms, every))?;
                Ok((run, MultiValue::new()))
            },
            move |_, result| {
                if let Err(e) = result {
                    let message = plain_message(&e);
                    if !message.starts_with("rb.Cancelled") {
                        tracing::warn!(target: "rustbucket::plugin", %owner, "a timer failed: {message}");
                    }
                }
            },
        );
        if let Err(e) = started {
            tracing::warn!(error = %e, "a timer could not start");
        }
    }

    /// Start the timers made while the files loaded. Later ones start when
    /// they are made.
    pub fn start(&self, actor: &ActorLink) {
        self.started.store(true, Ordering::SeqCst);
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        for mut launch in std::mem::take(&mut *pending) {
            launch.session = self.context.get().session_id;
            self.launch(actor, launch);
        }
    }
}

fn make(
    lua: &Lua,
    api: &std::sync::Arc<TimerApi>,
    what: &'static str,
    ms: i64,
    function: Function,
    every: bool,
) -> mlua::Result<Timer> {
    let _lease = super::admit_effect(lua, what)?;
    let ms = u64::try_from(ms).map_err(|_| fail(what, "ms must not be negative"))?;
    if every && ms < MIN_EVERY_MS {
        return Err(fail(what, format!("ms must be at least {MIN_EVERY_MS}")));
    }
    let actor = ActorLink::of(lua).ok_or_else(|| fail(what, "this VM has no actor"))?;
    let key = lua.create_registry_value(function)?;
    let root = current_root(lua);
    if rb_lua::actor::in_callback(lua) {
        let token = rb_lua::actor::scope_token(lua, Scope::Plugin)?;
        api.launch(
            &actor,
            Launch {
                function: key,
                ms,
                every,
                root,
                session: rb_lua::actor::current_session(lua),
                token: token.clone(),
            },
        );
        return Ok(Timer(token));
    }
    if api.started.load(Ordering::SeqCst) {
        return Err(fail(what, "no callback is running"));
    }
    let token = actor.scopes().token(Scope::Plugin, None).child_token();
    api.pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Launch {
            function: key,
            ms,
            every,
            root,
            session: None,
            token: token.clone(),
        });
    Ok(Timer(token))
}

pub fn install(lua: &Lua, api: std::sync::Arc<TimerApi>) -> mlua::Result<()> {
    let ns = super::child_table(&rb_lua::rb_table(lua)?, lua, "timer")?;
    let sleep: Function =
        super::child_table(&rb_lua::rb_table(lua)?, lua, "async")?.get("sleep")?;
    let base = Instant::now();
    let now = lua.create_function(move |_, ()| Ok(base.elapsed().as_millis() as i64))?;
    let report = lua.create_function(|lua, error: Value| {
        let message = match &error {
            Value::String(text) => text.to_str()?.to_string(),
            other => other.to_string()?,
        };
        tracing::warn!(
            target: "rustbucket::plugin",
            owner = %rb_lua::attribution::effective(lua).owner.key(),
            "a timer tick failed: {message}"
        );
        Ok(())
    })?;
    let gate = ActorLink::of(lua).expect("timer actor");
    let enter = rb_lua::actor::waiting_function(lua, "timer admission", move |_, ()| {
        let gate = gate.clone();
        Ok(async move {
            loop {
                gate.lifecycle.wait_open().await;
                if let Ok(lease) = gate.admit() {
                    return Ok::<_, String>(Tick(Some(lease)));
                }
            }
        })
    })?;
    let leave = lua.create_function(|_, lease: mlua::AnyUserData| {
        lease.borrow_mut::<Tick>()?.0.take();
        Ok(())
    })?;
    let body: Function = lua
        .load(BODY)
        .set_name("rb-engine:timer")
        .call((sleep, now, report, enter, leave))?;
    lua.set_named_registry_value(BODY_KEY, body)?;

    let timers = api.clone();
    let after = lua.create_function(move |lua, (ms, function): (i64, Function)| {
        make(lua, &timers, "rb.timer.after", ms, function, false)
    })?;
    ns.set("after", after)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.timer.after",
            "fun(ms: integer, fn: fun()): Timer",
            "Call `fn` once after `ms` milliseconds, as a callback that may wait. A timer made while the files load starts when the load ends and belongs to the top-level session. `timer:cancel()` stops it.",
        )
        .phase(Phase::Load)
        .phase(Phase::Run)
        .vms(&[VmKind::Session]),
    )?;

    let every = lua.create_function(move |lua, (ms, function): (i64, Function)| {
        make(lua, &api, "rb.timer.every", ms, function, true)
    })?;
    ns.set("every", every)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.timer.every",
            "fun(ms: integer, fn: fun()): Timer",
            "Call `fn` every `ms` milliseconds (at least 100). A tick that comes while the previous one still runs is skipped, and a tick that raises is logged and does not stop the timer. `timer:cancel()` stops it.",
        )
        .phase(Phase::Load)
        .phase(Phase::Run)
        .vms(&[VmKind::Session]),
    )?;
    Ok(())
}
