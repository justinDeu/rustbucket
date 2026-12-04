//! The shipped permission policy for a host that runs no engine
//! (architecture 9.3).

use super::LuaHost;
use crate::plugins::{ResolveInputs, resolve, scan};
use anyhow::{Result, anyhow};
use rb_lua::PluginRoot;
use rb_schema::plugin::PluginOrigin;
use rb_tools::permissions::PermissionRegistry;

/// Run the `permissions` component found under `roots` in a throwaway VM and
/// return the registry it filled: the modes, rules and read-only catalog an
/// engine's session starts with. It drives an agent loop with no engine
/// running. The cost is linking this crate and Lua.
///
/// Each root holds component directories, as `runtime/` of the repository
/// does, or is the bundle table of the binary. A later root's plugin of the same
/// name replaces an earlier one's. No user file runs, so the registry is the
/// policy as shipped.
pub fn load_policy(roots: &[PluginRoot]) -> Result<PermissionRegistry> {
    let mut candidates = Vec::new();
    for (index, root) in roots.iter().enumerate() {
        match root {
            PluginRoot::Dir(dir) | PluginRoot::Config(dir) => candidates.extend(scan(
                &PluginOrigin::Runtime,
                u32::try_from(index).unwrap_or(u32::MAX),
                dir,
            )),
            PluginRoot::Embedded { files, prefix } if prefix.is_empty() => {
                candidates.extend(crate::plugins::bundled(files));
            }
            PluginRoot::Embedded { .. } => {
                return Err(anyhow!(
                    "a bundle root names the directory that holds the plugins, not one inside it"
                ));
            }
            PluginRoot::Owned(_) => {
                return Err(anyhow!("a policy is not loaded from files held in memory"));
            }
        }
    }
    candidates.retain(|candidate| candidate.dir_name == "permissions");
    if candidates.is_empty() {
        return Err(anyhow!("no `permissions` plugin under the given roots"));
    }
    let set = resolve(&ResolveInputs {
        candidates,
        layers: Vec::new(),
        approvals: Vec::new(),
        api_level: rb_lua::API_LEVEL,
        now: rb_schema::time::rfc3339_now(),
    });
    if let Some(first) = set.all_diagnostics().into_iter().find(|d| d.is_error()) {
        return Err(anyhow!("permissions plugin: {}", first.message));
    }
    let host = LuaHost::new()?;
    host.load_set(&set)?;
    let registry = host
        .registry()
        .lock()
        .map_err(|e| anyhow!("permission registry lock poisoned: {e}"))?
        .clone();
    Ok(registry)
}
