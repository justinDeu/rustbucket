//! The VM supervisor (plugins 8.3).
//!
//! The deadline is a count hook, and a count hook cannot interrupt a C
//! function: a pathological pattern in `string.find` or a Rust binding that
//! blocks runs on. One thread per process looks at every running actor and
//! declares a VM dead when a resume has not returned within its CPU budget
//! plus the grace. The thread runs only while some actor runs.

use super::ActorState;
use crate::shared::lock;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Mutex, Weak};
use std::time::{Duration, Instant};

/// How often the supervisor looks.
const TICK: Duration = Duration::from_millis(50);

struct Supervisor {
    actors: Vec<Weak<ActorState>>,
    running: bool,
}

static SUPERVISOR: Mutex<Supervisor> = Mutex::new(Supervisor {
    actors: Vec::new(),
    running: false,
});

/// Actor threads the watchdog gave up on that have not ended yet.
static STUCK: AtomicIsize = AtomicIsize::new(0);

/// How many actor threads are detached and still stuck in the process. The
/// engine stops rebuilding a session's VM past a few of them.
pub fn stuck_threads() -> usize {
    usize::try_from(STUCK.load(Ordering::SeqCst)).unwrap_or(0)
}

pub(crate) fn count_stuck(change: isize) {
    STUCK.fetch_add(change, Ordering::SeqCst);
}

/// Watch `actor` until it is gone.
pub(crate) fn watch(actor: Weak<ActorState>) {
    let mut supervisor = lock(&SUPERVISOR);
    supervisor.actors.push(actor);
    if supervisor.running {
        return;
    }
    let started = std::thread::Builder::new()
        .name("rb-lua-watchdog".to_string())
        .spawn(supervise);
    match started {
        Ok(_) => supervisor.running = true,
        Err(error) => tracing::error!(%error, "the Lua watchdog could not start"),
    }
}

fn supervise() {
    loop {
        #[expect(
            clippy::disallowed_methods,
            reason = "the watchdog thread is the clock: it wakes on a fixed tick to check the actors"
        )]
        std::thread::sleep(TICK);
        let actors = {
            let mut supervisor = lock(&SUPERVISOR);
            supervisor.actors.retain(|actor| actor.strong_count() > 0);
            if supervisor.actors.is_empty() {
                supervisor.running = false;
                return;
            }
            supervisor.actors.clone()
        };
        let now = Instant::now();
        for actor in actors {
            if let Some(actor) = actor.upgrade() {
                actor.check(now);
            }
        }
    }
}
