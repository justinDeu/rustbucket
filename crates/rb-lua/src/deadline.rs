//! The CPU deadline of script code: one implementation for both hosts.
//!
//! A Lua count hook is the only way to interrupt a loop that never returns to
//! a call boundary. The hook is installed once per VM with
//! `Lua::set_global_hook`, which applies to every thread, including the
//! coroutines plugin code creates with `coroutine.create` and
//! `coroutine.wrap`. A per-thread `Lua::set_hook` drops itself from any
//! thread but the one it was set on at its first tick (mlua 0.10), so a loop
//! inside a coroutine escaped the deadline. The hook reads the deadlines of
//! the calls that are running now, the frames [`with_deadline`] pushes.
//!
//! The deadline raises a Lua error. Plugin code can `pcall` it. The
//! environment's `pcall`, `xpcall` and `coroutine.resume` raise it again when
//! the deadline is still over, so a `while true do pcall(...) end` loop ends
//! too.

use crate::shared::{Shared, lock};
use mlua::{HookTriggers, Lua, VmState};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often, in VM instructions, the hook looks at the clock. Large enough
/// that ordinary callbacks pay effectively nothing, small enough that a
/// runaway loop is cut off within microseconds.
pub const INSTRUCTION_INTERVAL: u32 = 10_000;

struct Frame {
    id: u64,
    thread: std::thread::ThreadId,
    deadline: Instant,
    exceeded: &'static str,
}

/// The deadlines of the calls running in one VM, outermost first.
#[derive(Default)]
pub struct DeadlineState {
    frames: Mutex<Vec<Frame>>,
    next_id: AtomicU64,
}

impl DeadlineState {
    /// The error text of this OS thread's outermost frame whose deadline has
    /// passed.
    pub fn exceeded(&self) -> Option<&'static str> {
        let now = Instant::now();
        let thread = std::thread::current().id();
        lock(&self.frames)
            .iter()
            .find(|frame| frame.thread == thread && now >= frame.deadline)
            .map(|frame| frame.exceeded)
    }
}

/// Removes its frame when it drops, so an error or a panic cannot leave one.
/// It removes its own frame and not the last: two threads may call into one
/// VM, and their frames then end in either order.
struct FrameGuard<'a> {
    state: &'a DeadlineState,
    id: u64,
}

impl Drop for FrameGuard<'_> {
    fn drop(&mut self) {
        lock(&self.state.frames).retain(|frame| frame.id != self.id);
    }
}

pub(crate) fn install(lua: &Lua, state: &Arc<DeadlineState>) -> mlua::Result<()> {
    let state = state.clone();
    lua.set_global_hook(
        HookTriggers::new().every_nth_instruction(INSTRUCTION_INTERVAL),
        move |_lua, _debug| match state.exceeded() {
            Some(message) => Err(mlua::Error::RuntimeError(message.to_string())),
            None => Ok(VmState::Continue),
        },
    )
}

/// Run `f` and raise `exceeded` in any Lua code it runs, on any thread, once
/// `deadline` has passed. Calls nest: the earliest deadline wins, and an
/// inner call whose outer deadline passes unwinds with the outer text.
pub fn with_deadline<R>(
    lua: &Lua,
    deadline: Instant,
    exceeded: &'static str,
    f: impl FnOnce() -> mlua::Result<R>,
) -> mlua::Result<R> {
    let shared = Shared::of(lua)?;
    if Instant::now() >= deadline {
        return Err(mlua::Error::RuntimeError(exceeded.to_string()));
    }
    let id = shared.deadline.next_id.fetch_add(1, Ordering::Relaxed);
    lock(&shared.deadline.frames).push(Frame {
        id,
        thread: std::thread::current().id(),
        deadline,
        exceeded,
    });
    let _guard = FrameGuard {
        state: &shared.deadline,
        id,
    };
    f()
}

/// [`with_deadline`] for a budget measured from now.
pub fn with_budget<R>(
    lua: &Lua,
    budget: Duration,
    exceeded: &'static str,
    f: impl FnOnce() -> mlua::Result<R>,
) -> mlua::Result<R> {
    with_deadline(lua, Instant::now() + budget, exceeded, f)
}

/// The error text if a running call's deadline has passed.
pub fn exceeded(lua: &Lua) -> Option<&'static str> {
    Shared::of(lua).ok()?.deadline.exceeded()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(lua: &Lua, source: &str, budget: Duration) -> mlua::Result<()> {
        with_budget(lua, budget, "over budget", || lua.load(source).exec())
    }

    #[test]
    fn a_loop_ends_at_the_deadline() {
        for source in [
            "while true do end",
            "coroutine.wrap(function() while true do end end)()",
            r#"
            local outer = coroutine.wrap(function()
                local inner = coroutine.wrap(function() while true do end end)
                inner()
            end)
            outer()
            "#,
        ] {
            // A hook that does not fire leaves the loop running for good, so
            // each script runs on its own thread and the test names the one
            // that never stopped.
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let lua = Lua::new();
                let outcome = run(&lua, source, Duration::from_millis(30));
                let _ = tx.send(outcome.map_err(|e| e.to_string()));
            });
            let outcome = rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|_| panic!("{source} did not stop at the deadline"));
            let err = outcome.unwrap_err();
            assert!(err.contains("over budget"), "{source}: {err}");
        }
    }

    #[test]
    fn a_coroutine_made_before_the_call_ends_at_the_deadline() {
        // A VM has the hook from its start. A bare `Lua` gets it on first use
        // of this crate, and only threads made after that inherit it.
        let lua = Lua::new();
        Shared::of(&lua).unwrap();
        lua.load("co = coroutine.create(function() while true do end end)")
            .exec()
            .unwrap();
        let err = run(
            &lua,
            "local ok, e = coroutine.resume(co); if not ok then error(e, 0) end",
            Duration::from_millis(30),
        )
        .unwrap_err();
        assert!(err.to_string().contains("over budget"), "{err}");
    }

    #[test]
    fn the_outer_deadline_wins_over_a_longer_inner_one() {
        let lua = Lua::new();
        let err = with_budget(&lua, Duration::from_millis(30), "outer", || {
            with_budget(&lua, Duration::from_secs(60), "inner", || {
                lua.load("while true do end").exec()
            })
        })
        .unwrap_err();
        assert!(err.to_string().contains("outer"), "{err}");
    }

    #[test]
    fn a_passed_deadline_refuses_the_call() {
        let lua = Lua::new();
        let err = with_deadline(&lua, Instant::now(), "late", || Ok(())).unwrap_err();
        assert!(err.to_string().contains("late"));
    }

    /// A thread that waits for the VM has pushed its frame already. Its
    /// deadline is not the running call's.
    #[test]
    fn another_threads_deadline_does_not_stop_this_one() {
        let lua = Lua::new();
        Shared::of(&lua).unwrap();
        let (entered, release) = (
            std::sync::Arc::new(std::sync::Barrier::new(2)),
            std::sync::Arc::new(std::sync::Barrier::new(2)),
        );
        let other = {
            let lua = lua.clone();
            let (entered, release) = (entered.clone(), release.clone());
            std::thread::spawn(move || {
                with_budget(&lua, Duration::from_millis(1), "other", || {
                    entered.wait();
                    release.wait();
                    Ok(())
                })
            })
        };
        entered.wait();
        #[expect(
            clippy::disallowed_methods,
            reason = "ratchet: a test sleeps instead of waiting on a signal"
        )]
        std::thread::sleep(Duration::from_millis(5));
        let sum = with_budget(&lua, Duration::from_secs(5), "mine", || {
            lua.load("local n = 0 for i = 1, 300000 do n = n + i end return n")
                .eval::<i64>()
        });
        release.wait();
        other.join().unwrap().unwrap();
        assert_eq!(sum.unwrap(), 45_000_150_000);
    }

    #[test]
    fn frames_are_gone_after_an_error() {
        let lua = Lua::new();
        let _ = run(&lua, "error('x')", Duration::from_secs(5));
        let _ = run(&lua, "while true do end", Duration::from_millis(20));
        assert!(exceeded(&lua).is_none());
        // Unbudgeted code runs on to its end afterwards.
        lua.load("local n = 0 for i = 1, 200000 do n = n + i end")
            .exec()
            .unwrap();
    }
}
