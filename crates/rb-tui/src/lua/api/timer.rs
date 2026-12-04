//! `rb.ui.defer` and `rb.ui.schedule`: run a function later, from the loop.
//!
//! A call puts the timer in the [`TimerTable`] unarmed. The runtime arms it on
//! its clock when it next takes up effects, wakes for the earliest one through
//! `next_wake`, and runs each that is due. Nothing polls.

use super::super::*;
use super::spec;
use super::statusline::ui_doc;
use mlua::{UserData, UserDataMethods};
use rb_lua::doc::bind;

/// The most timers pending at once.
pub const MAX_TIMERS: usize = 1024;
/// The longest a timer may wait: a day.
const MAX_DELAY_MS: u64 = 86_400_000;

#[derive(Clone, Debug)]
pub struct Timer {
    pub delay_ms: u64,
    /// Set when the runtime takes the timer up, on its own clock.
    pub due: Option<Instant>,
    pub callback: String,
    /// Who asked for it, as the diagnostics name them.
    pub owner: String,
}

#[derive(Default)]
pub struct TimerTable {
    pub pending: BTreeMap<u64, Timer>,
}

impl TimerTable {
    /// Arm every timer not yet on the clock, from `now`, none sooner than
    /// `floor` from now. A timer a timer callback started gets a frame's
    /// pace as its floor, so `rb.ui.schedule` that schedules itself runs
    /// once a frame instead of spinning the loop.
    pub fn arm(&mut self, now: Instant, floor: std::time::Duration) {
        for timer in self.pending.values_mut() {
            if timer.due.is_none() {
                let delay = std::time::Duration::from_millis(timer.delay_ms).max(floor);
                timer.due = Some(now + delay);
            }
        }
    }

    /// The earliest armed timer.
    pub fn next_due(&self) -> Option<Instant> {
        self.pending.values().filter_map(|t| t.due).min()
    }

    /// Take out the timers due at `now`, oldest first.
    pub fn take_due(&mut self, now: Instant) -> Vec<Timer> {
        let due: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, t)| t.due.is_some_and(|at| at <= now))
            .map(|(id, _)| *id)
            .collect();
        due.into_iter()
            .filter_map(|id| self.pending.remove(&id))
            .collect()
    }
}

/// The handle `rb.ui.defer` returns.
struct TimerHandle {
    id: u64,
    timers: Arc<Mutex<TimerTable>>,
    callbacks: Arc<Mutex<CallbackTable>>,
}

impl UserData for TimerHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("cancel", |_, this, ()| {
            let gone = this
                .timers
                .lock()
                .map_err(lock_err)?
                .pending
                .remove(&this.id);
            if let Some(timer) = &gone {
                this.callbacks
                    .lock()
                    .map_err(lock_err)?
                    .remove(&timer.callback);
            }
            Ok(gone.is_some())
        });
        methods.add_method("pending", |_, this, ()| {
            Ok(this
                .timers
                .lock()
                .map_err(lock_err)?
                .pending
                .contains_key(&this.id))
        });
    }
}

fn defer(
    lua: &Lua,
    registries: &UiRegistries,
    who: &str,
    ms: u64,
    f: mlua::Function,
) -> mlua::Result<TimerHandle> {
    let mut timers = registries.timers.lock().map_err(lock_err)?;
    if timers.pending.len() >= MAX_TIMERS {
        return Err(spec::error(
            who,
            format!("{MAX_TIMERS} timers are pending already"),
        ));
    }
    let id = registries.effects.next_id();
    let callback = format!("timer.{id}");
    registries
        .callbacks
        .lock()
        .map_err(lock_err)?
        .register(lua, callback.clone(), f)?;
    timers.pending.insert(
        id,
        Timer {
            delay_ms: ms,
            due: None,
            callback,
            owner: rb_lua::attribution::effective(lua).owner.key(),
        },
    );
    Ok(TimerHandle {
        id,
        timers: registries.timers.clone(),
        callbacks: registries.callbacks.clone(),
    })
}

pub(in crate::lua) fn register(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let regs = registries.clone();
    bind(
        lua,
        ui,
        ui_doc(
            "rb.ui.defer",
            "fun(ms: integer, fn: fun()): { cancel: fun(self): boolean, pending: fun(self): boolean }",
            "Run `fn()` once, `ms` (0..86400000) milliseconds from now, from the UI loop. The loop wakes for it; nothing polls. `:cancel()` stops it and returns true when it was still pending; `:pending()` says whether it is. A failure shows in the UI tab of /health. At most 1024 timers pending. A rebuilt UI drops them all.",
        ),
        move |lua, (ms, f): (i64, mlua::Function)| {
            let who = "rb.ui.defer";
            let ms = u64::try_from(ms)
                .ok()
                .filter(|ms| *ms <= MAX_DELAY_MS)
                .ok_or_else(|| {
                    spec::error(who, format!("ms is {ms}, expected 0 to {MAX_DELAY_MS}"))
                })?;
            defer(lua, &regs, who, ms, f)
        },
    )?;

    let regs = registries.clone();
    bind(
        lua,
        ui,
        ui_doc(
            "rb.ui.schedule",
            "fun(fn: fun()): { cancel: fun(self): boolean, pending: fun(self): boolean }",
            "Run `fn()` once the current callback returned, before the next frame: `rb.ui.defer(0, fn)`.",
        ),
        move |lua, f: mlua::Function| defer(lua, &regs, "rb.ui.schedule", 0, f),
    )
}
