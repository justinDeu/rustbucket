# dictation

The `<C-S-d>` binding that toggles dictation (a `keys` entry of `plugin.json`, so
a spec's `keys` replaces it and `keys = false` drops it), the `dictation` statusline
segment and the `/dictation` command (`/dict`, `/dictate`). The recorder, the
speech engine and the refinement are Rust in the TUI. `rb.dictation.setup{}`
configures them.

`/dictation` is Lua in this plugin, over the host API `rb.dictation`:
`enable`, `disable`, `enabled`, `set_model`, `refine_enable`, `refine_disable`,
`doctor`, `install_help` and `available` (false in the headless driver, which
has no microphone). `/dictation off` also runs the UI action
`dictation.cancel`, which aborts a recording in flight. The subcommands are
`on`, `off`, `toggle` (also the default), `setup`, `doctor`, `model [name]`
and `refine on|off`. Rename the command, add a subcommand or remove it with
`rb.ui.command.replace('dictation', ...)` or `rb.ui.command.disable('dictation')`
in `init.lua`. With the plugin disabled the command does not exist.

This is an optional plugin that ships in `plugins/`. It is off until a spec
names it: `rb.plugins.setup({ spec = { "dictation" } })`. It depends on `ui`:
the segment goes into its statusline. Only its Lua half is the plugin. The
capture and speech-to-text pipeline stays in Rust.

## Options

Set them in the plugin spec of `init.lua`:
`rb.plugins.setup({ spec = { { "dictation", opts = { ... } } } })`. When any is set, the plugin
passes the set to `rb.dictation.setup`.

| Key | Type | Meaning |
|---|---|---|
| `enabled` | boolean | whether dictation is on |
| `mode` | `hold` or `toggle` | hold a key to record, or tap to start and stop |
| `hold_key` | string | the key held in `hold` mode |
| `tap_threshold_ms` | integer | the silence gap that counts as a release |
| `hold_requires_empty_input` | boolean | hold the key only when the input is empty |

The nested tables (`stt`, `capture`, `refine`) are not options. Configure them
with `rb.opt.ui.dictation = { ... }` in `init.lua`. Explicit UI options
apply after plugin setup.
