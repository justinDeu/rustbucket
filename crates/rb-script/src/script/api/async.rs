//! `rb.async` (`lua-api.md` 1.9): waiting inside a callback, and tasks.
//!
//! A callback that sleeps or waits yields its coroutine, so the VM runs other
//! callbacks meanwhile (plugins 8.2). `run` starts another coroutine, a task,
//! with the root, the owner and the session of the code that started it
//! (plugins 8.5). A task belongs to a scope (plugins 8.6): by default the
//! callback that started it, so it ends when the callback does.

use super::{callback_session, fail};
use crate::script::actor::ActorLink;
use mlua::{
    AnyUserData, Function, IntoLuaMulti, Lua, MultiValue, RegistryKey, Table, UserData,
    UserDataFields, UserDataMethods, Value,
};
use rb_lua::actor::{CallError, Callback, Scope};
use rb_lua::attribution::current_root;
use rb_lua::doc::{FnDoc, Phase, VmKind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// How a task ended.
enum Ended {
    /// What its function returned.
    Values(Vec<RegistryKey>),
    Failed(String),
    Cancelled,
}

/// The one thing a task shares with its handle and its waiters.
pub struct TaskCell {
    ended: Mutex<Option<Ended>>,
    done: watch::Sender<bool>,
    cancel: CancellationToken,
}

impl TaskCell {
    fn new(cancel: CancellationToken) -> Arc<Self> {
        Arc::new(Self {
            ended: Mutex::new(None),
            done: watch::channel(false).0,
            cancel,
        })
    }

    fn finish(&self, ended: Ended) {
        *self.ended.lock().unwrap_or_else(|e| e.into_inner()) = Some(ended);
        self.done.send_replace(true);
    }

    /// Wait for the task to end. The text of its error, when it failed.
    async fn wait(self: Arc<Self>) -> Result<Returned, String> {
        let mut done = self.done.subscribe();
        done.wait_for(|done| *done)
            .await
            .map_err(|_| "the task was dropped".to_string())?;
        match self
            .ended
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            Some(Ended::Failed(message)) => Err(message.clone()),
            Some(Ended::Cancelled) => Err("rb.Cancelled".to_string()),
            _ => Ok(Returned(self.clone())),
        }
    }
}

/// What a finished task returned, made into Lua values on the VM's thread.
struct Returned(Arc<TaskCell>);

impl IntoLuaMulti for Returned {
    fn into_lua_multi(self, lua: &Lua) -> mlua::Result<MultiValue> {
        let ended = self.0.ended.lock().unwrap_or_else(|e| e.into_inner());
        let mut values = Vec::new();
        if let Some(Ended::Values(keys)) = ended.as_ref() {
            for key in keys {
                values.push(lua.registry_value::<Value>(key)?);
            }
        }
        Ok(MultiValue::from_vec(values))
    }
}

/// A task's first value, for `rb.async.all`.
struct First(Returned);

impl IntoLuaMulti for First {
    fn into_lua_multi(self, lua: &Lua) -> mlua::Result<MultiValue> {
        let values = self.0.into_lua_multi(lua)?;
        Ok(MultiValue::from_vec(
            values.into_iter().take(1).collect::<Vec<_>>(),
        ))
    }
}

/// The values of several tasks, one first value each, as a list.
struct Collected(Vec<Returned>);

impl IntoLuaMulti for Collected {
    fn into_lua_multi(self, lua: &Lua) -> mlua::Result<MultiValue> {
        let list = lua.create_table()?;
        for (index, task) in self.0.into_iter().enumerate() {
            let first = First(task).into_lua_multi(lua)?.into_iter().next();
            list.raw_set(index + 1, first.unwrap_or(Value::Nil))?;
        }
        Ok(MultiValue::from_vec(vec![Value::Table(list)]))
    }
}

/// The handle `rb.async.run` returns.
struct Task(Arc<TaskCell>);

impl UserData for Task {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        // `task:wait()` waits, which a Rust method cannot do: the getter
        // hands out the waiting function, and `task:wait()` calls it with
        // the task.
        fields.add_field_function_get("wait", |lua, _| {
            lua.named_registry_value::<Function>(WAIT_KEY)
        });
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("cancel", |_, task, ()| {
            task.0.cancel.cancel();
            Ok(())
        });
        methods.add_method("done", |_, task, ()| {
            Ok(task
                .0
                .ended
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some())
        });
    }
}

const WAIT_KEY: &str = "rb.async.Task.wait";

fn cell_of(what: &str, value: &AnyUserData) -> mlua::Result<Arc<TaskCell>> {
    value
        .borrow::<Task>()
        .map(|task| task.0.clone())
        .map_err(|_| fail(what, "expected a task"))
}

/// What the callbacks of tasks and timers need from the host.
#[derive(Clone)]
pub struct AsyncApi {
    pub budget_ms: Arc<AtomicU64>,
}

impl AsyncApi {
    pub fn new(budget_ms: Arc<AtomicU64>) -> Self {
        Self { budget_ms }
    }

    pub fn budget(&self) -> Duration {
        Duration::from_millis(self.budget_ms.load(Ordering::Relaxed))
    }
}

/// The text of an error a callback ended with, without the traceback.
pub fn plain_message(error: &mlua::Error) -> String {
    match error {
        // The traceback mlua appends to a script's error is not the error.
        mlua::Error::RuntimeError(message) => message
            .split("\nstack traceback:")
            .next()
            .unwrap_or(message)
            .to_string(),
        mlua::Error::CallbackError { cause, .. } => plain_message(cause),
        mlua::Error::WithContext { cause, .. } => plain_message(cause),
        other => other.to_string(),
    }
}

fn is_cancel(error: &mlua::Error) -> bool {
    plain_message(error).starts_with("rb.Cancelled")
}

pub fn install(lua: &Lua, api: AsyncApi) -> mlua::Result<()> {
    let namespace = super::super::namespace(lua, "async")?;

    let sleep = rb_lua::actor::waiting_function(lua, "rb.async.sleep", |_, ms: u64| {
        Ok(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            Ok::<_, String>(())
        })
    })?;
    namespace.set("sleep", sleep)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.async.sleep",
            "fun(ms: integer)",
            "Wait `ms` milliseconds. Other callbacks of the VM run meanwhile. Only inside a callback.",
        )
        .phase(Phase::Run)
        .is_async()
        .vms(&[VmKind::Session]),
    )?;

    let wait = rb_lua::actor::waiting_function(lua, "Task:wait", |_, task: AnyUserData| {
        let cell = cell_of("Task:wait", &task)?;
        Ok(cell.wait())
    })?;
    lua.set_named_registry_value(WAIT_KEY, wait)?;

    let all = rb_lua::actor::waiting_function(lua, "rb.async.all", |_, tasks: Table| {
        let mut cells = Vec::new();
        for value in tasks.sequence_values::<AnyUserData>() {
            let value = value.map_err(|_| fail("rb.async.all", "expected a list of tasks"))?;
            cells.push(cell_of("rb.async.all", &value)?);
        }
        Ok(async move {
            futures_util::future::try_join_all(cells.into_iter().map(TaskCell::wait))
                .await
                .map(Collected)
        })
    })?;
    namespace.set("all", all)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.async.all",
            "fun(tasks: Task[]): any[]",
            "Wait for every task and return the first value each returned, in order. Raises the first error. Only inside a callback.",
        )
        .phase(Phase::Run)
        .is_async()
        .vms(&[VmKind::Session]),
    )?;

    let run = lua.create_function(move |lua, (function, opts): (Function, Option<Table>)| {
        let what = "rb.async.run";
        let session = callback_session(lua, what)?;
        let mut scope = Scope::Callback;
        for (key, value) in super::options(what, opts, &["scope"])? {
            scope = match &value {
                Value::String(text) => Scope::parse(&text.to_str()?)
                    .ok_or_else(|| fail(what, "scope must be callback, turn, session or plugin"))?,
                _ => return Err(fail(what, format!("option {key} must be a string"))),
            };
        }
        let token = rb_lua::actor::scope_token(lua, scope)?;
        let actor = ActorLink::of(lua).ok_or_else(|| fail(what, "this VM has no actor"))?;
        let root = current_root(lua);
        let cell = TaskCell::new(token.clone());
        let key = lua.create_registry_value(function)?;
        let spec = Callback {
            label: format!("task of {}", root.label),
            root: root.clone(),
            session: Some(session),
            user_started: rb_lua::actor::user_started(lua),
            budget: api.budget(),
            exceeded: "task budget exceeded",
        };
        let ended = cell.clone();
        actor
            .start(
                spec,
                token,
                move |lua| Ok((lua.registry_value::<Function>(&key)?, MultiValue::new())),
                move |lua, result| match result {
                    Ok(values) => {
                        let keys: mlua::Result<Vec<RegistryKey>> = values
                            .into_iter()
                            .map(|value| lua.create_registry_value(value))
                            .collect();
                        match keys {
                            Ok(keys) => ended.finish(Ended::Values(keys)),
                            Err(e) => ended.finish(Ended::Failed(plain_message(&e))),
                        }
                    }
                    Err(e) if is_cancel(&e) => ended.finish(Ended::Cancelled),
                    Err(e) => {
                        let message = plain_message(&e);
                        tracing::warn!(
                            target: "rustbucket::plugin",
                            owner = %root.owner.key(),
                            "a task failed: {message}"
                        );
                        ended.finish(Ended::Failed(message));
                    }
                },
            )
            .map_err(|e: CallError| fail(what, e))?;
        lua.create_userdata(Task(cell))
    })?;
    namespace.set("run", run)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.async.run",
            "fun(fn: fun(), opts: { scope: string? }?): Task",
            "Start `fn` as a task: another coroutine, which may wait, with the caller's owner and session. `scope` is `callback` (default: the task ends with the callback), `turn`, `session` or `plugin`. The task has `wait()`, which returns what `fn` returned or raises its error, `cancel()` and `done()`. Only inside a callback.",
        )
        .phase(Phase::Run)
        .vms(&[VmKind::Session]),
    )?;
    Ok(())
}
