//! What a test of a crate above the engine needs from inside it, to put a
//! session on an engine it built. `rb-engine-testing` calls these; a
//! production caller has no use for them. They are public, not behind a
//! feature, because a feature only tests turn on builds the engine twice
//! (once for `cargo build`, once for `cargo test`). The linker drops them from
//! a binary that never calls them.

use crate::config::Paths;
use crate::{Engine, SessionPlugins, SessionRuntime};
use rb_agent::hooks::Hooks;
use rb_tools::exec::Exec;
use std::path::Path;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

impl Engine {
    /// Hold `session_id`'s turn slot with `token`, as a turn would, with no
    /// guard: [`Engine::free_turn_for_test`] lets go of it and starts
    /// nothing.
    #[doc(hidden)]
    pub fn hold_turn_for_test(&self, session_id: &str, token: CancellationToken) {
        self.turn_slots.hold_raw(session_id, token);
    }

    /// Take `session_id`'s turn slot from whatever holds it, scheduling
    /// nothing. Returns its token.
    #[doc(hidden)]
    pub fn free_turn_for_test(&self, session_id: &str) -> Option<CancellationToken> {
        self.turn_slots.free_raw(session_id)
    }

    /// The token of what holds `session_id`'s turn slot.
    #[doc(hidden)]
    pub fn turn_token_for_test(&self, session_id: &str) -> Option<CancellationToken> {
        self.turn_slots.token(session_id)
    }

    /// The engine's paths.
    #[doc(hidden)]
    pub fn paths_for_test(&self) -> &Paths {
        &self.paths
    }

    /// Give a cancelled tool call `grace` to wind down, in place of the
    /// executor's two seconds.
    #[doc(hidden)]
    pub fn set_cancel_grace_for_test(&self, grace: std::time::Duration) {
        self.cancel_grace_ms.store(
            grace.as_millis() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// The `Exec` the engine starts its programs through.
    #[doc(hidden)]
    pub fn exec_for_test(&self) -> Exec {
        self.exec.clone()
    }

    /// The hooks a session opened with no plugin directories of its own runs
    /// before its Lua handlers: the engine's and the command hooks of the
    /// config, started through `exec`.
    #[doc(hidden)]
    pub fn session_hooks_for_test(&self, exec: &Exec) -> Vec<Arc<dyn Hooks>> {
        self.session_hooks_for(
            &SessionPlugins {
                skill_roots: self.paths.skill_roots(),
                ..Default::default()
            },
            exec,
        )
    }

    /// Let the watchdog's handler reach this engine.
    #[doc(hidden)]
    pub fn adopt_vm_watch_for_test(self: &Arc<Self>) {
        self.adopt_vm_watch();
    }

    /// Wire `runtime`, built outside the engine, to session `id` as the
    /// session open path does: its plan file, its session API, and the
    /// directories its plugins' `$cwd` covers.
    #[doc(hidden)]
    pub fn wire_runtime_for_test(&self, runtime: &mut SessionRuntime, id: &str, work: &Path) {
        self.install_plan_file(runtime, id);
        self.bind_session_api(&runtime.host, id);
        runtime.host.set_session_dirs(
            id,
            crate::workspace::session_dirs(Some(work.to_string_lossy().as_ref()), &[]),
        );
    }
}
