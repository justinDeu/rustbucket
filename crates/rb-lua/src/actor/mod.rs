//! The actor a VM's callbacks run on (plugins 8).
//!
//! A VM that runs callbacks (hooks, tool runs, timers) gets an OS thread of
//! its own, started on the first callback. Work reaches it over a channel, in
//! the order it was sent. Every callback runs as a Lua coroutine made for that
//! call:
//!
//! - It runs until it returns, fails or waits. A waiting call
//!   ([`waiting_function`]) starts its operation on the actor's runtime and
//!   yields. The actor runs other callbacks meanwhile and resumes the waiting
//!   one when the operation ends, so a hook that sleeps holds up no one.
//! - Each resume runs under the callback's CPU budget, its root and its
//!   session. A coroutine that waits spends no budget.
//! - A host call that fires a hook of the same VM from inside a callback
//!   queues the inner callback as another coroutine: there is no lock to take
//!   twice.
//! - The watchdog ([`watchdog`]) declares the VM dead when one resume runs
//!   past its budget plus a grace, which only a C function can do. The
//!   pending callbacks fail at once, the owner hears of it
//!   ([`Actor::on_dead`]), and the stuck thread is left to end on its own.
//! - A host function that panics on the actor's thread also ends the VM: the
//!   pending callbacks fail the same way and the owner hears of it, but the
//!   thread ends at once and is never counted as stuck.
//!
//! Work that is not a callback (loading files, a permission classifier, a
//! provider's key function) still runs on the caller's thread. Lua runs one
//! thread at a time either way: the VM's lock serializes them, and the
//! deadline and the root of a call belong to the OS thread that made it.

mod scopes;
mod wait;
pub mod watchdog;

#[cfg(test)]
mod tests;

pub use scopes::{Scope, Scopes};
pub use wait::{
    AT_LOAD, cancelled, current_session, in_callback, refuse_at_load, scope_token, user_started,
    waiting_function,
};

use crate::attribution::{self, Root};
use crate::deadline;
use crate::shared::{Shared, lock};
use mlua::thread::ThreadStatus;
use mlua::{Function, Lua, MultiValue, Thread, Value, WeakLua};
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{JoinHandle, ThreadId};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// How long one resume may run past its CPU budget before the watchdog
/// declares the VM dead (plugins 8.3).
pub const WATCHDOG_GRACE: Duration = Duration::from_secs(2);

#[derive(Clone, Debug)]
pub struct ActorOptions {
    /// The name of the actor's thread.
    pub name: String,
    /// How long a resume may run past its budget.
    pub grace: Duration,
}

impl Default for ActorOptions {
    fn default() -> Self {
        Self {
            name: "rb-lua".to_string(),
            grace: WATCHDOG_GRACE,
        }
    }
}

/// What one callback is.
#[derive(Clone, Debug)]
pub struct Callback {
    /// Names the callback in logs and in a watchdog notice: the hook and its
    /// event, say.
    pub label: String,
    /// The root every call it makes is attributed to.
    pub root: Root,
    /// The session that fired it. Session-implicit calls resolve to it.
    pub session: Option<String>,
    /// The user started it: a command they ran or a request they made. A hook
    /// firing on its own never is. What changes the conversation under the
    /// user, such as a rewind, is for these callbacks only.
    pub user_started: bool,
    /// The CPU budget of one resume.
    pub budget: Duration,
    /// The error a resume past its budget raises.
    pub exceeded: &'static str,
}

/// Why a call did not return a value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallError {
    /// The VM is gone: its owner dropped it.
    Gone,
    /// The watchdog declared the VM dead. The text names the callback that
    /// hung.
    Dead(String),
    /// A host function panicked on the actor's thread, which ended the VM.
    /// The text names the callback that ran.
    Crashed(String),
    /// The callback ran past its wall timeout and was cancelled.
    Timeout(Duration),
    /// Its scope ended before it returned.
    Cancelled,
    /// It failed: a Lua error, or a value that did not convert.
    Failed(String),
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CallError::Gone => f.write_str("the Lua VM is gone"),
            CallError::Dead(label) => {
                write!(f, "the Lua VM stopped responding while running {label}")
            }
            CallError::Crashed(label) => {
                write!(
                    f,
                    "the Lua VM failed while running {label}: a host function panicked"
                )
            }
            CallError::Timeout(after) => write!(f, "timed out after {} ms", after.as_millis()),
            CallError::Cancelled => f.write_str("cancelled"),
            CallError::Failed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for CallError {}

/// Why a VM ended.
#[derive(Clone, Debug)]
pub struct Death {
    /// The callback that did not return to the actor.
    pub label: String,
    /// How long it had run when the VM was given up on.
    pub ran_for: Duration,
    /// The panic's message, when a host function panicked. `None` when the
    /// watchdog found the callback stuck.
    pub panic: Option<String>,
}

impl Death {
    /// What happened, for a notice: "stopped responding while running ...".
    pub fn summary(&self) -> String {
        match &self.panic {
            None => format!("stopped responding while running {}", self.label),
            Some(_) => format!("failed while running {}", self.label),
        }
    }
}

type Prepare = Box<dyn FnOnce(&Lua) -> mlua::Result<(Function, MultiValue)> + Send>;
type Finish = Box<dyn FnOnce(&Lua, mlua::Result<MultiValue>) + Send>;
/// The values a parked coroutine is resumed with, made on the actor.
pub(crate) type Outcome = Box<dyn FnOnce(&Lua) -> mlua::Result<MultiValue> + Send>;

pub(crate) enum Msg {
    Start(Box<Start>),
    Resume { task: u64, outcome: Outcome },
    Shutdown,
}

pub(crate) struct Start {
    spec: Callback,
    token: CancellationToken,
    prepare: Prepare,
    finish: Finish,
}

/// What the watchdog and the callers share with the actor's thread.
pub(crate) struct ActorState {
    /// The resume running now: since when, and how long it may run.
    busy: Mutex<Option<Busy>>,
    dead: CancellationToken,
    death: Mutex<Option<Death>>,
    /// The watchdog gave up on the thread: nobody joins it.
    detached: AtomicBool,
    on_dead: Mutex<Vec<DeathHandler>>,
}

type DeathHandler = Arc<dyn Fn(&Death) + Send + Sync>;

struct Busy {
    since: Instant,
    limit: Duration,
    label: String,
}

impl ActorState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            busy: Mutex::new(None),
            dead: CancellationToken::new(),
            death: Mutex::new(None),
            detached: AtomicBool::new(false),
            on_dead: Mutex::new(Vec::new()),
        })
    }

    /// Declare the VM dead when the running resume is past its limit.
    pub(crate) fn check(&self, now: Instant) {
        let death = {
            // The thread is detached and counted while `busy` is held: the
            // actor clears `busy` under the same lock before it can end, so
            // a thread that ends is either never counted or sees `detached`
            // and takes its count back.
            let busy = lock(&self.busy);
            let death = match busy.as_ref() {
                Some(busy) if now.duration_since(busy.since) > busy.limit => Death {
                    label: busy.label.clone(),
                    ran_for: now.duration_since(busy.since),
                    panic: None,
                },
                _ => return,
            };
            if self.dead.is_cancelled() {
                return;
            }
            self.detached.store(true, Ordering::SeqCst);
            watchdog::count_stuck(1);
            death
        };
        tracing::error!(
            callback = %death.label,
            ran_for_ms = death.ran_for.as_millis() as u64,
            "a Lua VM stopped responding; its thread is detached"
        );
        self.declare(death);
    }

    /// End the VM for `death`: pending and later callbacks fail, and the
    /// owner hears of it. Only the first death counts.
    fn declare(&self, death: Death) {
        {
            let mut slot = lock(&self.death);
            if slot.is_some() {
                return;
            }
            *slot = Some(death.clone());
        }
        self.dead.cancel();
        let handlers = lock(&self.on_dead).clone();
        for handler in handlers {
            handler(&death);
        }
    }

    fn dead_error(&self) -> CallError {
        match lock(&self.death).as_ref() {
            Some(Death {
                label,
                panic: Some(_),
                ..
            }) => CallError::Crashed(label.clone()),
            Some(death) => CallError::Dead(death.label.clone()),
            None => CallError::Dead("a callback".to_string()),
        }
    }
}

/// The running actor thread.
struct Running {
    tx: mpsc::UnboundedSender<Msg>,
    thread: ThreadId,
    join: Option<JoinHandle<()>>,
}

pub(crate) struct Slot {
    lua: WeakLua,
    options: ActorOptions,
    scopes: Scopes,
    state: Arc<ActorState>,
    running: Mutex<Option<Running>>,
}

/// Owns a VM's actor: the thread ends when the owner drops. The owner lives
/// beside the VM, never in it, so the thread's handle on the VM is no cycle.
pub struct Actor {
    link: ActorLink,
}

/// A handle on a VM's actor that callers hold: the hook backends, the
/// bindings. It does not keep the thread alive.
#[derive(Clone)]
pub struct ActorLink {
    slot: Arc<Slot>,
}

/// A weak health probe stays usable after a dead VM is replaced, without
/// keeping its Lua state alive.
#[derive(Clone)]
pub struct ActorHealth(std::sync::Weak<ActorState>);

impl ActorHealth {
    pub fn is_stuck(&self) -> bool {
        self.0
            .upgrade()
            .is_some_and(|state| state.detached.load(Ordering::SeqCst))
    }
}

impl Actor {
    /// The actor of `lua`. Its thread starts on the first callback. `lua`
    /// gets `rb.Cancelled`, and its waiting functions find the actor through
    /// [`ActorLink::of`].
    pub fn new(lua: &Lua, options: ActorOptions) -> mlua::Result<Self> {
        let shared = Shared::of(lua)?;
        let slot = Arc::new(Slot {
            lua: lua.weak(),
            options,
            scopes: Scopes::new(),
            state: ActorState::new(),
            running: Mutex::new(None),
        });
        let link = ActorLink { slot };
        wait::install(lua)?;
        *lock(&shared.actor) = Some(link.clone());
        Ok(Self { link })
    }

    pub fn link(&self) -> ActorLink {
        self.link.clone()
    }

    /// Call `handler` when the watchdog declares the VM dead. It runs on the
    /// watchdog's thread and must not block.
    pub fn on_dead(&self, handler: impl Fn(&Death) + Send + Sync + 'static) {
        lock(&self.link.slot.state.on_dead).push(Arc::new(handler));
    }
}

impl Drop for Actor {
    fn drop(&mut self) {
        let slot = &self.link.slot;
        slot.scopes.end_all();
        let Some(mut running) = lock(&slot.running).take() else {
            return;
        };
        let _ = running.tx.send(Msg::Shutdown);
        if std::thread::current().id() == running.thread {
            return;
        }
        let Some(join) = running.join.take() else {
            return;
        };
        // The thread finishes the resume it is in, which the deadline keeps
        // short, unless a C function holds it: then the watchdog detaches it
        // and nobody waits for it.
        loop {
            if join.is_finished() {
                let _ = join.join();
                return;
            }
            if slot.state.detached.load(Ordering::SeqCst) {
                return;
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "ratchet: drop spins on a 2 ms sleep until the VM thread ends"
            )]
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

impl ActorLink {
    /// The actor of `lua`, when it has one.
    pub fn of(lua: &Lua) -> Option<ActorLink> {
        let shared = Shared::of(lua).ok()?;
        lock(&shared.actor).clone()
    }

    /// The scopes callbacks and tasks belong to (plugins 8.6).
    pub fn scopes(&self) -> &Scopes {
        &self.slot.scopes
    }

    /// The health of this actor's thread, including a detached thread.
    pub fn health(&self) -> ActorHealth {
        ActorHealth(Arc::downgrade(&self.slot.state))
    }

    /// Whether the watchdog declared the VM dead.
    pub fn is_dead(&self) -> bool {
        self.slot.state.dead.is_cancelled()
    }

    /// Whether the calling thread is the actor's own.
    pub fn on_actor_thread(&self) -> bool {
        lock(&self.slot.running)
            .as_ref()
            .is_some_and(|running| running.thread == std::thread::current().id())
    }

    /// Whether `self` and `other` are the same actor.
    pub fn same(&self, other: &ActorLink) -> bool {
        Arc::ptr_eq(&self.slot, &other.slot)
    }

    /// Queue a callback: `prepare` makes the function and its arguments on
    /// the actor, and `finish` gets what the coroutine returned. Callbacks
    /// start in the order they were queued. `token` is the callback's scope:
    /// cancelling it raises `rb.Cancelled` at the callback's next wait, or
    /// keeps it from starting.
    pub fn start(
        &self,
        spec: Callback,
        token: CancellationToken,
        prepare: impl FnOnce(&Lua) -> mlua::Result<(Function, MultiValue)> + Send + 'static,
        finish: impl FnOnce(&Lua, mlua::Result<MultiValue>) + Send + 'static,
    ) -> Result<(), CallError> {
        let tx = self.sender()?;
        tx.send(Msg::Start(Box::new(Start {
            spec,
            token,
            prepare: Box::new(prepare),
            finish: Box::new(finish),
        })))
        .map_err(|_| self.closed())
    }

    /// Run a callback and wait for what `convert` makes of its return
    /// values, at most `timeout`. The callback is queued before this returns,
    /// so callbacks start in the order their calls were made, not the order
    /// they are awaited. Dropping the future cancels the callback.
    pub fn call<T, P, C>(
        &self,
        spec: Callback,
        token: CancellationToken,
        timeout: Duration,
        prepare: P,
        convert: C,
    ) -> impl Future<Output = Result<T, CallError>> + Send + 'static + use<T, P, C>
    where
        T: Send + 'static,
        P: FnOnce(&Lua) -> mlua::Result<(Function, MultiValue)> + Send + 'static,
        C: FnOnce(&Lua, MultiValue) -> mlua::Result<T> + Send + 'static,
    {
        let (reply, answer) = oneshot::channel();
        let sent = self.start(spec, token.clone(), prepare, move |lua, result| {
            let result = match result {
                Ok(values) => convert(lua, values).map_err(|e| CallError::Failed(e.to_string())),
                Err(error) if wait::is_cancelled_error(&error) => Err(CallError::Cancelled),
                Err(error) => Err(CallError::Failed(error.to_string())),
            };
            let _ = reply.send(result);
        });
        let state = self.slot.state.clone();
        // The wall clock starts with the call, not when the future is first
        // polled: a passive handler's queue may poll it late.
        let deadline = tokio::time::Instant::now() + timeout;
        async move {
            sent?;
            // The callback's scope ends when it returns, times out or is
            // given up on.
            let _end = token.drop_guard();
            tokio::select! {
                answer = answer => match answer {
                    Ok(result) => result,
                    Err(_) if state.dead.is_cancelled() => Err(state.dead_error()),
                    Err(_) => Err(CallError::Gone),
                },
                _ = state.dead.cancelled() => Err(state.dead_error()),
                _ = tokio::time::sleep_until(deadline) => Err(CallError::Timeout(timeout)),
            }
        }
    }

    /// The channel to the actor's thread, which starts now if it has not.
    fn sender(&self) -> Result<mpsc::UnboundedSender<Msg>, CallError> {
        let slot = &self.slot;
        if slot.state.dead.is_cancelled() {
            return Err(slot.state.dead_error());
        }
        let mut running = lock(&slot.running);
        if let Some(running) = running.as_ref() {
            return Ok(running.tx.clone());
        }
        let lua = slot.lua.try_upgrade().ok_or(CallError::Gone)?;
        let (tx, rx) = mpsc::unbounded_channel();
        let state = slot.state.clone();
        let grace = slot.options.grace;
        let own = tx.clone();
        let join = std::thread::Builder::new()
            .name(slot.options.name.clone())
            .spawn(move || run(lua, rx, own, state, grace))
            .map_err(|e| CallError::Failed(format!("starting the Lua actor: {e}")))?;
        watchdog::watch(Arc::downgrade(&slot.state));
        *running = Some(Running {
            tx: tx.clone(),
            thread: join.thread().id(),
            join: Some(join),
        });
        Ok(tx)
    }

    fn closed(&self) -> CallError {
        if self.slot.state.dead.is_cancelled() {
            self.slot.state.dead_error()
        } else {
            CallError::Gone
        }
    }
}

/// The host coroutine running now on the actor: what waiting functions and
/// session-implicit calls read. Only the actor's own thread sees it: Lua that
/// another thread runs (loading, a provider's key function) is no callback.
#[derive(Clone)]
pub(crate) struct Current {
    /// The actor's OS thread.
    pub os_thread: ThreadId,
    pub id: u64,
    /// The coroutine, by address.
    pub thread: usize,
    pub session: Option<String>,
    pub user_started: bool,
    pub token: CancellationToken,
    pub tx: mpsc::UnboundedSender<Msg>,
    pub runtime: tokio::runtime::Handle,
}

/// The callback the actor runs now, when the caller is the actor's thread.
pub(crate) fn current(shared: &Shared) -> Option<Current> {
    lock(&shared.current)
        .as_ref()
        .filter(|current| current.os_thread == std::thread::current().id())
        .cloned()
}

struct Task {
    thread: Thread,
    spec: Callback,
    token: CancellationToken,
    finish: Finish,
}

struct Worker {
    lua: Lua,
    shared: Arc<Shared>,
    tasks: HashMap<u64, Task>,
    next: u64,
    tx: mpsc::UnboundedSender<Msg>,
    state: Arc<ActorState>,
    grace: Duration,
    runtime: tokio::runtime::Handle,
}

/// The actor's thread: a single-threaded runtime for the operations waiting
/// calls start, and the loop that runs callbacks.
fn run(
    lua: Lua,
    mut rx: mpsc::UnboundedReceiver<Msg>,
    tx: mpsc::UnboundedSender<Msg>,
    state: Arc<ActorState>,
    grace: Duration,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(%error, "the Lua actor could not build its runtime");
            return;
        }
    };
    /// Takes back the thread's count as stuck once it ends, however it ends.
    struct Ended(Arc<ActorState>);
    impl Drop for Ended {
        fn drop(&mut self) {
            if self.0.detached.swap(false, Ordering::SeqCst) {
                watchdog::count_stuck(-1);
            }
        }
    }
    let _ended = Ended(state.clone());
    let Ok(shared) = Shared::of(&lua) else {
        return;
    };
    let mut actor = Worker {
        lua,
        shared,
        tasks: HashMap::new(),
        next: 1,
        tx,
        state: state.clone(),
        grace,
        runtime: runtime.handle().clone(),
    };
    runtime.block_on(async {
        while let Some(msg) = rx.recv().await {
            // A panic in a host function comes back out of the resume. The
            // VM's state is not to be trusted after it: the VM ends here, the
            // way a stuck one does, and the thread with it.
            let go_on = match catch_unwind(AssertUnwindSafe(|| actor.handle(msg))) {
                Ok(go_on) => go_on,
                Err(payload) => {
                    actor.crashed(panic_text(payload.as_ref()));
                    false
                }
            };
            if !go_on || state.dead.is_cancelled() {
                break;
            }
        }
    });
    // What is still queued or parked fails: dropping a callback's `finish`
    // closes its caller's reply.
    for (_, task) in actor.tasks.drain() {
        task.token.cancel();
    }
    drop(actor);
    drop(runtime);
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|text| text.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic".to_string())
}

impl Worker {
    /// Handle one message. False ends the actor.
    ///
    /// It runs holding the VM's lock, which Lua on other threads (loading, a
    /// provider's key function) takes too, so the watchdog's clock starts
    /// once the actor has the VM, not while it waits for it. The watchdog
    /// watches all of it, not only the resumes: making a callback's
    /// arguments and reading its answer run Lua's code too.
    fn handle(&mut self, msg: Msg) -> bool {
        let lua = self.lua.clone();
        lua.exec_raw_lua(|_| self.handle_locked(msg))
    }

    fn handle_locked(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Shutdown => false,
            Msg::Start(start) => {
                self.busy(Some(&start.spec));
                self.begin(*start);
                self.busy(None);
                true
            }
            Msg::Resume { task, outcome } => {
                if let Some(spec) = self.tasks.get(&task).map(|task| task.spec.clone()) {
                    self.busy(Some(&spec));
                    let values = match outcome(&self.lua) {
                        Ok(values) => values,
                        Err(error) => match wait::failure(&self.lua, &error.to_string()) {
                            Ok(values) => values,
                            Err(error) => {
                                self.end(task, Err(error));
                                self.busy(None);
                                return true;
                            }
                        },
                    };
                    self.step(task, values);
                    self.busy(None);
                }
                true
            }
        }
    }

    /// A host function panicked while a callback ran: the VM ends.
    fn crashed(&mut self, message: String) {
        let label = lock(&self.state.busy)
            .take()
            .map(|busy| busy.label)
            .unwrap_or_else(|| "a callback".to_string());
        *lock(&self.shared.current) = None;
        tracing::error!(callback = %label, panic = %message, "a Lua VM ended: a host function panicked");
        self.state.declare(Death {
            label,
            ran_for: Duration::ZERO,
            panic: Some(message),
        });
    }

    /// Tell the watchdog what runs now, or that nothing does.
    fn busy(&self, spec: Option<&Callback>) {
        *lock(&self.state.busy) = spec.map(|spec| Busy {
            since: Instant::now(),
            limit: spec.budget + self.grace,
            label: spec.label.clone(),
        });
    }

    fn begin(&mut self, start: Start) {
        let Start {
            spec,
            token,
            prepare,
            finish,
        } = start;
        if token.is_cancelled() {
            finish(&self.lua, Err(wait::cancelled_error()));
            return;
        }
        let made = prepare(&self.lua)
            .and_then(|(function, args)| Ok((self.lua.create_thread(function)?, args)));
        let (thread, args) = match made {
            Ok(made) => made,
            Err(error) => {
                finish(&self.lua, Err(error));
                return;
            }
        };
        let id = self.next;
        self.next += 1;
        self.tasks.insert(
            id,
            Task {
                thread,
                spec,
                token,
                finish,
            },
        );
        self.step(id, args);
    }

    /// Resume task `id` with `input` until it returns, fails or waits.
    fn step(&mut self, id: u64, input: MultiValue) {
        let Some(task) = self.tasks.get(&id) else {
            return;
        };
        let thread = task.thread.clone();
        let spec = task.spec.clone();
        if thread.status() != ThreadStatus::Resumable {
            // Script code got hold of the coroutine and resumed it.
            self.end(
                id,
                Err(mlua::Error::RuntimeError(format!(
                    "{}: its coroutine was resumed by script code",
                    spec.label
                ))),
            );
            return;
        }
        *lock(&self.shared.current) = Some(Current {
            os_thread: std::thread::current().id(),
            id,
            thread: thread.to_pointer() as usize,
            session: spec.session.clone(),
            user_started: spec.user_started,
            token: task.token.clone(),
            tx: self.tx.clone(),
            runtime: self.runtime.clone(),
        });
        let result = attribution::with_root(&self.lua, spec.root.clone(), || {
            deadline::with_budget(&self.lua, spec.budget, spec.exceeded, || {
                thread.resume::<MultiValue>(input)
            })
        });
        *lock(&self.shared.current) = None;
        if self.state.dead.is_cancelled() {
            return;
        }
        match result {
            Ok(values) if thread.status() == ThreadStatus::Resumable => {
                if !wait::is_mark(values.front()) {
                    self.end(
                        id,
                        Err(mlua::Error::RuntimeError(format!(
                            "{}: a callback may yield only inside a waiting call",
                            spec.label
                        ))),
                    );
                }
                // Parked: the waiting call's operation resumes it.
            }
            Ok(values) => self.end(id, Ok(values)),
            Err(error) => self.end(id, Err(error)),
        }
    }

    fn end(&mut self, id: u64, result: mlua::Result<MultiValue>) {
        if let Some(task) = self.tasks.remove(&id) {
            task.token.cancel();
            (task.finish)(&self.lua, result);
        }
    }
}

/// The first value a callback returned, or nil.
pub fn first(values: MultiValue) -> Value {
    values.into_iter().next().unwrap_or(Value::Nil)
}
