//! How the engine behaves: the settings the host built it with as `init.lua`
//! patched them.
//!
//! [`EngineSettings`] owns them behind private fields. Callers take a copy or
//! read a field through [`EngineSettings::read`], and never hold the lock
//! across an await. Where the engine reads and writes (`Paths`) is fixed at
//! build and stays a plain `Engine` field.

use crate::config::Settings;
use crate::script::provider_load::ProviderLoad;
use tokio::sync::RwLock;

/// The engine's settings. See the module docs.
pub(crate) struct EngineSettings {
    /// The settings in effect: the host's, with what `init.lua` set on top.
    current: RwLock<Settings>,
    /// The host's settings before `init.lua` patched them. A daemon reload
    /// starts again from these, so a patch the new `init.lua` dropped goes.
    before_lua: Settings,
}

impl EngineSettings {
    /// `before_lua` is what the host built the engine with, `current` that
    /// with the daemon VM's patches applied.
    pub(crate) fn new(before_lua: Settings, current: Settings) -> Self {
        Self {
            current: RwLock::new(current),
            before_lua,
        }
    }

    /// A copy of the settings in effect.
    pub(crate) async fn get(&self) -> Settings {
        self.current.read().await.clone()
    }

    /// What `f` reads of the settings in effect. `f` runs under the read
    /// lock, so it does not wait on anything.
    pub(crate) async fn read<R>(&self, f: impl FnOnce(&Settings) -> R) -> R {
        f(&*self.current.read().await)
    }

    /// The settings in effect with the patches of `load` in place of those
    /// of the `init.lua` evaluated before: what a daemon reload switches to
    /// with [`EngineSettings::replace`]. Nothing changes until then.
    pub(crate) async fn repatched(&self, load: &ProviderLoad) -> Settings {
        let mut settings = self.get().await;
        load.options
            .restore_baseline(&mut settings, &self.before_lua);
        load.options.apply(&mut settings);
        settings
    }

    pub(crate) async fn replace(&self, settings: Settings) {
        *self.current.write().await = settings;
    }
}
