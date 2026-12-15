# Settings follow-up

Keep `/settings` and `/plugins` as entry points to one window. Reuse
[`M.sections`](runtime/ui/lua/rb/ui/settings.lua) for general preferences
and the [plugin catalog](crates/rb-engine/src/user_settings/plugins.rs)
for plugin options. Save user overrides through `SetSettings`. A reset
should reveal the effective value from the other configuration layers.

## Plugin configuration

The `config` object in [plugin.json](plugins/git/plugin.json) declares the
fields even when the plugin is off. The [schema parser](crates/rb-lua/src/plugin_options.rs)
checks types, choices, bounds and defaults. Lua code receives the merged
options in `rb.plugin.setup(function(opts) … end)` or reads them through
[`rb.plugin.opts()`](crates/rb-lua/src/plugin_api.rs).

- [x] Let any plugin request the model picker with `"editor": "model"` on a
  string option. Validate the metadata and pass it through the catalog
  to [the editor](runtime/ui/lua/rb/ui/plugin_manager.lua). Editing the
  suggestion model before activation keeps the plugin off.
- [ ] Show declared bounds and the source of each displayed value.
  Start with [Git's diff size limit](plugins/git/plugin.json) and
  [Vim's start mode](plugins/vim/plugin.json). Test an out-of-range
  value and a project override. Keep sensitive fields out of replies.
- [ ] Separate plugin activation from recording availability in
  [dictation](plugins/dictation/ui/dictation.lua). Explain when
  `rb.opt.ui.dictation` overrides a saved plugin option.

## General settings

- [ ] Add mouse capture and the initial thinking fold state to Appearance.
  Reuse the [existing actions](runtime/ui/lua/rb/ui/commands.lua).
  Keep temporary changes local and test saved defaults in a fresh TUI.
- [ ] Expose [checklist visibility, nudge interval and usage warnings](crates/rb-lua/src/config_runtime.rs).
  Verify that hiding the checklist leaves the tool and saved items intact.
- [ ] Add the [small model](crates/rb-engine/src/small_model.rs) and
  [transport retry limit](crates/rb-lua/src/config_models.rs). Show which
  model `small` resolves to. Label the [auto reviewer’s retry budget](runtime/doc/permissions.md)
  separately and verify that setting transport retries to zero works.
