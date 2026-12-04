//! The hooks the engine assembles for a session: its own and the command
//! hooks of the plugins, ahead of the Lua handlers.

use crate::hooks::command_hooks;
use rb_agent::hooks::Hooks;
use std::sync::Arc;

impl crate::Engine {
    /// The hooks a new session with `plugins` runs before its Lua handlers:
    /// the engine's Rust hooks, then the command hooks of the plugins'
    /// `hooks.json`. The user's and the project's command hooks are
    /// registered by their `init.lua` (`rb.hooks.register_command`), after
    /// the plugins', as a plugin's Lua handlers run before the user's.
    ///
    /// `exec` starts the command hooks' programs: the session's, so the
    /// wrappers its scripts registered (`rb.exec`) apply to them.
    pub(crate) fn session_hooks_for(
        &self,
        plugins: &crate::SessionPlugins,
        exec: &rb_tools::exec::Exec,
    ) -> Vec<Arc<dyn Hooks>> {
        let commands = plugins.set.command_hooks();
        // The harness's own notes come first: core leads the order of a
        // delivery.
        let mut hooks = vec![self.core_notes(plugins.skill_roots.clone())];
        hooks.extend(self.rust_hooks.clone());
        hooks.extend(command_hooks(&commands, exec));
        hooks
    }
}
