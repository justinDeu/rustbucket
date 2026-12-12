//! What the daemon VM declared for providers: the bundled catalog, then the
//! user's global `init.lua` on top.
//!
//! The daemon VM ([`DaemonVm`](super::daemon_vm::DaemonVm)) evaluates the
//! plugins and `init.lua` once. This reads the registry it filled and the
//! `default_model` and `small_model` globals of the same evaluation, so
//! nothing evaluates a second time.

use anyhow::{Result, anyhow};
use rb_providers::config::ProviderConfig;

/// What one evaluation of the global `init.lua` yields for providers.
pub struct ProviderLoad {
    /// The bundled catalog with the user's declarations on top.
    pub providers: Vec<ProviderConfig>,
    /// The `default_model` and `small_model` globals, which feed the
    /// model-selection chain in
    /// [`rb_providers::models::merge::ModelCatalog`]. Both are optional.
    pub default_model: Option<String>,
    pub small_model: Option<String>,
    pub options: super::config_models::ModelPatches,
}

impl ProviderLoad {
    /// Read what `host`, a VM that has loaded, declared. A key function
    /// (`rb.auth.fn`) in `providers` runs in that VM, so the VM must outlive
    /// the providers.
    pub fn of(host: &crate::script::LuaHost) -> Result<Self> {
        let providers = {
            let registry = host.providers_registry();
            let locked = registry
                .lock()
                .map_err(|e| anyhow!("provider registry lock poisoned: {e}"))?;
            locked.all()
        };
        Ok(Self {
            providers,
            // Settings already contains the explicit environment selection,
            // which wins over Lua. Only the host's defaults are below it.
            default_model: if explicit_model_selection() {
                None
            } else {
                host.model_patches()
                    .selection("default", host.global_string("default_model"))
            },
            small_model: host
                .model_patches()
                .selection("small", host.global_string("small_model")),
            options: host.model_patches(),
        })
    }
}

pub(super) fn explicit_model_selection() -> bool {
    std::env::var("RUSTBUCKET_PROVIDER").is_ok() || std::env::var("RUSTBUCKET_MODEL").is_ok()
}

#[cfg(test)]
mod tests {
    use crate::script::daemon_vm::DaemonVm;

    #[test]
    fn the_daemon_vm_declares_every_builtin_provider() {
        // The providers plugin registers the catalog; a user init.lua (if
        // present) may add more, but the built-ins must always resolve.
        let dir = crate::testing::scratch_dir();
        let vm = DaemonVm::build(
            &crate::config::Paths::new(dir.clone(), dir),
            &crate::testing::bundled_plugins(),
            &rb_tools::exec::Exec::local(),
        )
        .expect("the daemon VM builds");
        let names: Vec<String> = vm.providers().iter().map(|p| p.name.clone()).collect();
        for entry in rb_providers::config::builtin_catalog() {
            let required = &entry.name;
            assert!(
                names.iter().any(|n| n == required),
                "built-in provider {required} missing after registry load"
            );
        }
    }
}
