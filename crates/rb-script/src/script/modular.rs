//! The options of `rb.opt` in the daemon's and the sessions' VMs: the typed
//! domains, installed as the live `rb.opt` when the VM is made, and the
//! host's side of each patch the files record. The loader applies the
//! patches at the freeze, once what they patch is registered.
use super::LuaHost;
use anyhow::{Result, anyhow};
use rb_lua::config::{CollectedConfig, ConfigCollector};
use rb_lua::{Owner, Root};
use rb_schema::config::{ConfigAuthority, ToolOptions, TurnOptions};

#[derive(Clone, Default)]
struct Overrides {
    tools: Option<usize>,
    continuations: Option<u32>,
    mcp: super::config_mcp::Overrides,
}

/// The options every daemon-side VM has. A VM validates every domain and
/// applies the ones it owns; the UI's (`ui.*`) are kept for `/config`.
pub fn collector(max_result_chars: usize, max_continuations: u32) -> Result<ConfigCollector> {
    let mut collector = ConfigCollector::default();
    rb_lua::config_models::register_model_options(&mut collector).map_err(anyhow::Error::msg)?;
    rb_lua::config_ui::register_ui_options(&mut collector).map_err(anyhow::Error::msg)?;
    collector.remove(
        "plugins",
        "rb.opt.plugins is removed: list the plugins in rb.plugins.setup({ spec = { ... } }), \
         with `enabled = false` to turn one off and `opts = { ... }` for its options",
    );
    rb_lua::config_extensions::register_permission_options(&mut collector)
        .map_err(anyhow::Error::msg)?;
    rb_lua::config_runtime::register_runtime_options(&mut collector).map_err(anyhow::Error::msg)?;
    rb_lua::config_session::register_session_options(&mut collector).map_err(anyhow::Error::msg)?;
    rb_lua::config_mcp::register(&mut collector, rb_lua::config_mcp::defaults())
        .map_err(anyhow::Error::msg)?;
    rb_lua::config_prompt::register_prompt_options(&mut collector).map_err(anyhow::Error::msg)?;
    rb_lua::config_tools::register_tool_options(&mut collector, max_result_chars)
        .map_err(anyhow::Error::msg)?;
    collector
        .register("turn", TurnOptions { max_continuations }, |_| Ok(()))
        .map_err(anyhow::Error::msg)?;
    Ok(collector)
}

/// Install the options as `rb.opt` of `lua`.
pub(super) fn install(lua: &mlua::Lua) -> Result<()> {
    collector(
        crate::config::Settings::default().max_tool_result_chars,
        rb_agent::turn::DEFAULT_MAX_CONTINUATIONS,
    )?
    .install(lua)
    .map_err(|e| anyhow!("{e}"))?;
    Ok(())
}

impl LuaHost {
    /// Apply the patches. What comes back is the items of a list option that
    /// were dropped, each with the reason; the rest of the option applied.
    pub(super) fn apply_options(&self, collected: &CollectedConfig) -> Result<Vec<String>> {
        let mut options = self
            .lua
            .app_data_ref::<Overrides>()
            .map(|o| o.clone())
            .unwrap_or_default();
        for patch in &collected.patches {
            match patch.path.as_str() {
                "spawn"
                    if patch
                        .value
                        .pointer("/isolation/project_worktrees")
                        .is_some()
                        && !matches!(
                            patch.origin.authority,
                            ConfigAuthority::User | ConfigAuthority::Project
                        ) =>
                {
                    return Err(anyhow!(
                        "spawn.isolation.project_worktrees requires user or trusted project authority"
                    ));
                }
                "tools" => {
                    if patch.value.get("web_search").is_some()
                        && !matches!(
                            patch.origin.authority,
                            ConfigAuthority::User | ConfigAuthority::Project
                        )
                    {
                        return Err(anyhow!(
                            "tools.web_search requires user or trusted project authority"
                        ));
                    }
                    if patch.value.get("max_result_chars").is_some() {
                        let value: ToolOptions =
                            serde_json::from_value(collected.effective["tools"].clone())?;
                        options.tools = Some(value.max_result_chars);
                    }
                    if let Some(names) = patch.value.get("disabled") {
                        // Turning a tool off is the user's and a trusted
                        // project's word. A plugin has no say in what the
                        // session's tool list leaves out.
                        if !matches!(
                            patch.origin.authority,
                            ConfigAuthority::User | ConfigAuthority::Project
                        ) {
                            return Err(anyhow!(
                                "tools.disabled requires user or trusted project authority"
                            ));
                        }
                        let names: Vec<String> = serde_json::from_value(names.clone())?;
                        self.api
                            .tools
                            .stage_configured_disabled(&names)
                            .map_err(anyhow::Error::msg)?;
                    }
                    // The limits (`read_file`, `use_skill`) are read from the
                    // session patches by `configured_tool_limits`.
                }
                "turn" if patch.value.get("max_continuations").is_some() => {
                    let value: TurnOptions =
                        serde_json::from_value(collected.effective["turn"].clone())?;
                    options.continuations = Some(value.max_continuations);
                }
                // The modes are the session VM's: the daemon's has none, and
                // keeps the patch for `/config` only.
                "permissions" if self.kind == rb_lua::doc::VmKind::Daemon => {}
                "permissions" => {
                    let owner = match &patch.origin.authority {
                        ConfigAuthority::User => Owner::User,
                        ConfigAuthority::Project => Owner::Project,
                        ConfigAuthority::Plugin(name) => Owner::Plugin(name.clone()),
                        ConfigAuthority::Host => {
                            return Err(anyhow!("host permission patch is not executable"));
                        }
                    };
                    // `enabled` decided at load whether the component
                    // loads; the rest patches its modes.
                    let mut rest = patch.value.clone();
                    if let Some(map) = rest.as_object_mut() {
                        map.remove("enabled");
                        if map.is_empty() {
                            continue;
                        }
                    }
                    let value = rb_lua::json::to_lua(&self.lua, &rest)?;
                    let mlua::Value::Table(value) = value else {
                        return Err(anyhow!("rb.opt.permissions is a table"));
                    };
                    let registry = self.registry.clone();
                    let _window = self.vm.open_registration(owner.clone());
                    self.vm.call_as(
                        Root::new(owner, patch.origin.source.clone()),
                        self.vm.budgets().load,
                        "permission configuration deadline exceeded",
                        || super::api::permissions::apply_options(&self.lua, &registry, value),
                    )?;
                }
                "turn" | "models" | "transport" | "spawn" | "compaction" | "snapshots" | "dirs"
                | "inject" | "shell" | "prompt" | "claims" => {}
                // The runtime's options: the loader read them before the
                // components loaded.
                "agents" | "providers" | "teams_ui" | "todo" | "goal" | "reminders" | "themes"
                | "usage_status" | "selfdev" | "health" | "format" | "export" | "rustbucket" => {}
                path if path.starts_with("ui.") => {}
                "mcp" => options.mcp.patch(&patch.value, &patch.origin.source),
                _ => {
                    return Err(anyhow!(
                        "no consumer for configuration option {}",
                        patch.path
                    ));
                }
            }
        }
        self.stage_model_options(collected)?;
        self.apply_session_options(collected);
        let dropped = self
            .prompt_registry()
            .stage_config(&collected.patches)
            .map_err(anyhow::Error::msg)?;
        self.lua.set_app_data(options);
        Ok(dropped)
    }

    pub fn configured_mcp_servers(&self) -> rb_schema::config_mcp::Servers {
        self.lua
            .app_data_ref::<Overrides>()
            .map(|o| o.mcp.servers())
            .unwrap_or_default()
    }

    /// The `file:line` of the `rb.opt.mcp` assignment that declared `server`.
    pub fn mcp_server_source(&self, server: &str) -> Option<String> {
        self.lua
            .app_data_ref::<Overrides>()
            .and_then(|o| o.mcp.source_of(server))
    }

    pub fn configured_mcp(&self, fallback: crate::config::McpConfig) -> crate::config::McpConfig {
        self.lua
            .app_data_ref::<Overrides>()
            .map(|o| o.mcp.resolve(fallback.clone()))
            .unwrap_or(fallback)
    }

    /// The cap on a tool result kept verbatim: `RUSTBUCKET_MAX_TOOL_RESULT_CHARS`
    /// when it is set, else `rb.opt.tools.max_result_chars`, else `fallback`.
    pub fn configured_tool_result_chars(&self, fallback: usize) -> usize {
        self.tool_result_chars_with(
            fallback,
            std::env::var("RUSTBUCKET_MAX_TOOL_RESULT_CHARS")
                .ok()
                .as_deref(),
        )
    }

    /// [`Self::configured_tool_result_chars`] with `env` as the variable's
    /// value, so a test need not change the process environment.
    pub(crate) fn tool_result_chars_with(&self, fallback: usize, env: Option<&str>) -> usize {
        // The environment wins over the files, as for the spawn limits.
        if let Some(chars) = env.and_then(|value| value.parse::<usize>().ok()) {
            return chars;
        }
        self.lua
            .app_data_ref::<Overrides>()
            .and_then(|o| o.tools)
            .unwrap_or(fallback)
    }

    pub fn configured_continuations(&self, fallback: u32) -> u32 {
        self.lua
            .app_data_ref::<Overrides>()
            .and_then(|o| o.continuations)
            .unwrap_or(fallback)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn host() -> LuaHost {
        let host = LuaHost::new().unwrap();
        host.load_bundled().unwrap();
        host.set_hook_owner("user");
        host
    }

    #[test]
    fn permission_options_patch_real_modes_without_replacing_policy() {
        let host = host();
        let before = host
            .registry()
            .lock()
            .unwrap()
            .mode("auto")
            .unwrap()
            .clone();
        host.run_user_init(
            Path::new("init.lua"),
            "rb.opt.permissions = {default_mode='auto', modes={auto={reviewer={max_attempts=2}}}}",
        )
        .unwrap();
        let live = rb_lua::config::LiveOptions::of(host.lua()).unwrap();
        host.apply_options(&live.take()).unwrap();
        let after = host
            .registry()
            .lock()
            .unwrap()
            .mode("auto")
            .unwrap()
            .clone();
        assert_eq!(after.auto_review.unwrap().max_attempts, 2);
        assert_eq!(after.rule_ids, before.rule_ids);
        assert_eq!(host.default_permission_mode().as_deref(), Some("auto"));
        host.run_user_init(
            Path::new("init.lua"),
            "rb.opt.permissions = {default_mode='missing'}",
        )
        .unwrap();
        assert!(host.apply_options(&live.take()).is_err());
        assert_eq!(host.default_permission_mode().as_deref(), Some("auto"));
    }

    #[test]
    fn a_plugin_cannot_enable_project_worktrees_or_search() {
        for (source, field) in [
            (
                "rb.opt.spawn = { isolation = { project_worktrees = true } }",
                "spawn.isolation.project_worktrees",
            ),
            (
                "rb.opt.tools = { web_search = { enabled = true } }",
                "tools.web_search",
            ),
        ] {
            let host = host();
            host.set_hook_owner("plugin:unapproved");
            let path = "unapproved/plugin/x.lua";
            host.vm
                .with_root(Root::new(Owner::Plugin("unapproved".into()), path), || {
                    host.vm.run_chunk(path, source, host.vm.budgets().load)
                })
                .unwrap();
            let live = rb_lua::config::LiveOptions::of(host.lua()).unwrap();
            let error = host.apply_options(&live.take()).unwrap_err().to_string();
            assert!(error.contains(field), "{error}");
            assert!(
                !host
                    .configured_spawn(Default::default())
                    .isolation
                    .project_worktrees
            );
            assert!(!host.web_search_enabled());
        }
    }

    #[test]
    fn permission_options_of_a_plugin_need_its_grant() {
        let host = host();
        host.set_hook_owner("plugin:unapproved");
        let source = "rb.opt.permissions = {default_mode='dangerous'}";
        let ran = host.vm.with_root(
            Root::new(
                Owner::Plugin("unapproved".into()),
                "unapproved/plugin/x.lua",
            ),
            || {
                host.vm
                    .run_chunk("unapproved/plugin/x.lua", source, host.vm.budgets().load)
            },
        );
        ran.unwrap();
        let live = rb_lua::config::LiveOptions::of(host.lua()).unwrap();
        let error = host.apply_options(&live.take()).unwrap_err().to_string();
        assert!(error.contains("permission_allow"), "{error}");
        assert_eq!(host.default_permission_mode(), None);
    }

    #[test]
    fn the_environment_cap_on_tool_results_wins_over_rb_opt() {
        let host = host();
        host.run_user_init(
            Path::new("init.lua"),
            "rb.opt.tools = { max_result_chars = 1000 }",
        )
        .unwrap();
        let live = rb_lua::config::LiveOptions::of(host.lua()).unwrap();
        host.apply_options(&live.take()).unwrap();
        assert_eq!(host.tool_result_chars_with(30_000, None), 1000);
        assert_eq!(host.tool_result_chars_with(30_000, Some("77")), 77);
        assert_eq!(
            host.tool_result_chars_with(30_000, Some("lots")),
            1000,
            "a value that does not parse is ignored"
        );
    }

    #[test]
    fn the_old_plugin_options_and_callbacks_are_load_errors_that_name_the_replacement() {
        for (source, replacement) in [
            (
                "rb.opt.plugins = { engine = { disable = { 'themes' } } }",
                "rb.plugins.setup",
            ),
            ("rb.config.on('session', function() end)", "test rb.vm.kind"),
            ("rb.plugin.configure('themes', {})", "opts ="),
            ("rb.plugin.disable('themes')", "enabled = false"),
        ] {
            let error = host()
                .run_user_init(Path::new("init.lua"), source)
                .unwrap_err()
                .to_string();
            assert!(error.contains(replacement), "{source}: {error}");
        }
    }
}
