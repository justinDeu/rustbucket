//! Calls that act on what plugins register, made while the user's or the
//! project's files run.
//!
//! Those files run before any plugin (overhaul decision 3), so a call that
//! selects or edits a thing a plugin registers (`rb.ui.theme.set_theme`,
//! `rb.ui.layout.activate`, `rb.ui.statusline.patch`, `rb.ui.statusline.insert`) would find nothing. The
//! registries settle a claim by rank and so take the order of the files in
//! their stride. These calls have no rank to settle by: each names one thing
//! that must exist. So while a file runs they are recorded with their
//! arguments and the owner that made them, and the loader replays them in
//! order once every plugin has loaded. An error on the replay is the file's
//! diagnostic, as the error of any other call of that file is.

use mlua::{Function, Lua, MultiValue, Table, Value};
use std::sync::{Arc, Mutex};

/// `rb.<table>.<function>` the loader defers while a file runs.
const DEFERRED: &[(&str, &str)] = &[
    ("ui.theme", "set_theme"),
    ("ui.theme", "patch"),
    ("ui.layout", "activate"),
    ("ui.layout", "patch"),
    ("ui.layout", "clear"),
    ("ui.panel", "patch"),
    ("ui.panel", "disable"),
    ("ui.panel", "clear"),
    ("ui.renderer", "disable"),
    ("ui.command", "disable"),
    ("ui.statusline", "patch"),
    ("ui.statusline", "insert"),
    ("ui.mouse", "enable"),
    ("ui.mouse", "disable"),
    ("ui.hook", "set"),
    ("ui.hook", "del"),
    ("ui", "replace"),
    ("ui", "restore"),
    ("dictation", "setup"),
];

/// The calls that are markers.
const MARKERS: &[&str] = &[
    "rb.ui.layout.clear",
    "rb.ui.panel.clear",
    "rb.ui.panel.disable",
    "rb.ui.renderer.disable",
    "rb.ui.command.disable",
];

/// Where a `clear` or `disable` stood among the claims when it was called.
/// It removes what ranks below the caller and was claimed before it, the way
/// `rb.ui.keymap.clear` does, so what the caller or a higher rank registered
/// after the call survives, whatever order the files and plugins loaded in.
#[derive(Clone, Copy)]
struct Marker {
    rank: u8,
    seq: u64,
}

struct Call {
    name: String,
    function: Function,
    args: MultiValue,
    root: rb_lua::Root,
    project_local: bool,
    marker: Option<Marker>,
}

/// What the files recorded, and whether they are running.
#[derive(Default)]
pub struct Deferred {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    open: bool,
    calls: Vec<Call>,
}

/// A deferred call that failed on the replay.
pub struct ReplayError {
    pub name: String,
    pub file: String,
    pub error: mlua::Error,
}

impl Deferred {
    /// Start or end recording.
    pub fn set_open(&self, open: bool) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).open = open;
    }

    fn record(&self, call: Call) -> Result<(), Box<Call>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.open {
            state.calls.push(call);
            Ok(())
        } else {
            Err(Box::new(call))
        }
    }

    /// Run the recorded calls in order, each as the owner that made it.
    pub fn replay(&self, vm: &rb_lua::Vm, registries: &super::UiRegistries) -> Vec<ReplayError> {
        let calls = std::mem::take(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()).calls);
        let mut errors = Vec::new();
        for call in calls {
            let file = call.root.label.clone();
            let name = call.name.clone();
            registries
                .plugin_roots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_project_local(call.project_local);
            // A call that registers (`statusline.insert`) is the file's own,
            // so the file's window is open while it replays.
            let _window = vm.open_registration(call.root.owner.clone());
            let outcome = match call.marker {
                Some(marker) => vm.with_root(call.root, || {
                    apply_marker(&call.name, &call.args, marker, registries)
                }),
                None => vm.with_root(call.root, || call.function.call::<MultiValue>(call.args)),
            }
            .map(|_| ());
            if let Err(error) = outcome {
                errors.push(ReplayError { name, file, error });
            }
        }
        registries
            .plugin_roots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_project_local(false);
        errors
    }
}

/// Wrap the deferred functions of `rb`. Called once the namespaces exist.
pub fn install(
    lua: &Lua,
    deferred: &Arc<Deferred>,
    registries: &super::UiRegistries,
) -> mlua::Result<()> {
    let rb = rb_lua::rb_table(lua)?;
    for (path, function) in DEFERRED {
        let mut table = rb.clone();
        for part in path.split('.') {
            table = table.get::<Table>(part)?;
        }
        let Value::Function(inner) = table.raw_get::<Value>(*function)? else {
            continue;
        };
        let name = format!("rb.{path}.{function}");
        let deferred = deferred.clone();
        let roots = registries.plugin_roots.clone();
        let regs = registries.clone();
        let target = inner.clone();
        let wrapper = lua.create_function(move |lua, args: MultiValue| {
            let project_local = roots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_project_local();
            let marker = MARKERS.contains(&name.as_str()).then(|| {
                let claims = regs.claims.lock().unwrap_or_else(|e| e.into_inner());
                Marker {
                    rank: crate::claims::ClaimOwner::of_call(lua, &regs.plugin_roots).rank(),
                    seq: claims.next_seq(),
                }
            });
            let call = Call {
                name: name.clone(),
                function: target.clone(),
                args,
                root: rb_lua::attribution::current_root(lua),
                project_local,
                marker,
            };
            match deferred.record(call) {
                Ok(()) => Ok(MultiValue::new()),
                Err(call) => call.function.call::<MultiValue>(call.args),
            }
        })?;
        table.raw_set(*function, wrapper)?;
    }
    Ok(())
}

/// Apply a marker: remove or disable what ranks below its caller and was
/// claimed before it.
fn apply_marker(
    name: &str,
    args: &MultiValue,
    marker: Marker,
    regs: &super::UiRegistries,
) -> mlua::Result<MultiValue> {
    let lock_err = |e: String| mlua::Error::RuntimeError(e);
    let id = match args.front() {
        Some(Value::String(id)) => Some(id.to_str()?.to_string()),
        _ => None,
    };
    let mut claims = regs.claims.lock().map_err(|e| lock_err(e.to_string()))?;
    let below = |claims: &crate::claims::SlotClaims, kind: &'static str, id: &str| {
        // A slot nobody claimed was not made by a file: leave it.
        claims.holder_is_below(kind, id, marker.rank, marker.seq)
    };
    match name {
        "rb.ui.layout.clear" => {
            let mut layouts = regs.layouts.lock().map_err(|e| lock_err(e.to_string()))?;
            for id in claims.ids_below("layout", marker.rank, marker.seq) {
                layouts.remove(&id);
                claims.release("layout", &id);
            }
        }
        "rb.ui.panel.clear" => {
            let mut panels = regs.panels.lock().map_err(|e| lock_err(e.to_string()))?;
            for id in claims.ids_below("panel", marker.rank, marker.seq) {
                panels.remove(&id);
                claims.release("panel", &id);
            }
        }
        "rb.ui.panel.disable" => {
            if let Some(id) = id.filter(|id| below(&claims, "panel", id)) {
                regs.panels
                    .lock()
                    .map_err(|e| lock_err(e.to_string()))?
                    .disable(&id);
            }
        }
        "rb.ui.renderer.disable" => {
            if let Some(id) = id.filter(|id| below(&claims, "renderer", id)) {
                regs.renderers
                    .lock()
                    .map_err(|e| lock_err(e.to_string()))?
                    .disable(&id);
            }
        }
        "rb.ui.command.disable" => {
            if let Some(id) = id {
                let held = regs
                    .commands
                    .lock()
                    .map_err(|e| lock_err(e.to_string()))?
                    .resolve_canonical(&id)
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                if below(&claims, "command", &held) {
                    regs.commands
                        .lock()
                        .map_err(|e| lock_err(e.to_string()))?
                        .disable(&held)
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                }
            }
        }
        _ => {}
    }
    Ok(MultiValue::new())
}
