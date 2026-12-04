//! Bindings only tests install, for what no real binding does yet. This
//! crate's own tests get them always; a test of a crate above asks with
//! [`enable`] before it builds a VM. A production process never calls
//! [`enable`], so it never gets them.

use mlua::Lua;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Install the test bindings in every VM this process builds from now on.
pub fn enable() {
    ENABLED.store(true, Ordering::Release);
}

/// A gate a Lua function blocks on until the test opens it, in place of a
/// wall-clock spin: the test knows the function has entered, proves what it
/// wants while it is held, then lets it finish.
struct Gate {
    /// Signals that the function reached the gate. The test holds the
    /// receiving half from [`open_gate`], so no signal is lost.
    entered: mpsc::Sender<()>,
    released: Mutex<bool>,
    opened: Condvar,
}

fn gates() -> &'static Mutex<HashMap<String, Arc<Gate>>> {
    static GATES: OnceLock<Mutex<HashMap<String, Arc<Gate>>>> = OnceLock::new();
    GATES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Register the gate `name` and return the receiver its entry is signalled
/// on. Call before the Lua function can run, so the gate exists first.
pub fn open_gate(name: &str) -> mpsc::Receiver<()> {
    let (entered, signal) = mpsc::channel();
    gates().lock().unwrap_or_else(|e| e.into_inner()).insert(
        name.to_string(),
        Arc::new(Gate {
            entered,
            released: Mutex::new(false),
            opened: Condvar::new(),
        }),
    );
    signal
}

/// Let a Lua function blocked in `__wait_gate(name)` go on.
pub fn release_gate(name: &str) {
    let gate = gates()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(name)
        .cloned();
    let Some(gate) = gate else { return };
    *gate.released.lock().unwrap() = true;
    gate.opened.notify_all();
}

/// `__block_ms(ms)`: hold the actor's thread in Rust, the way a stuck C
/// function does, where the deadline cannot reach.
///
/// `__signal_gate(name)`: signal that this gate was reached and go on, for a
/// function that then waits on something else (an async sleep).
///
/// `__wait_gate(name)`: signal that this gate was reached (once per
/// [`open_gate`] receiver) and block until [`release_gate`] opens it.
pub fn install(lua: &Lua) -> mlua::Result<()> {
    if !cfg!(test) && !ENABLED.load(Ordering::Acquire) {
        return Ok(());
    }
    lua.globals().set(
        "__block_ms",
        lua.create_function(|_, ms: u64| {
            #[expect(clippy::disallowed_methods, reason = "blocks the thread on purpose: this binding stands in for a script that never yields")]
            std::thread::sleep(Duration::from_millis(ms));
            Ok(())
        })?,
    )?;
    lua.globals().set(
        "__signal_gate",
        lua.create_function(|_, name: String| {
            let gate = gates()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&name)
                .cloned()
                .ok_or_else(|| mlua::Error::RuntimeError(format!("no gate named {name:?}")))?;
            let _ = gate.entered.send(());
            Ok(())
        })?,
    )?;
    lua.globals().set(
        "__wait_gate",
        lua.create_function(|_, name: String| {
            let gate = gates()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&name)
                .cloned()
                .ok_or_else(|| mlua::Error::RuntimeError(format!("no gate named {name:?}")))?;
            let _ = gate.entered.send(());
            let mut released = gate.released.lock().unwrap();
            while !*released {
                released = gate
                    .opened
                    .wait(released)
                    .unwrap_or_else(|e| e.into_inner());
            }
            Ok(())
        })?,
    )
}
