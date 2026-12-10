---
name: configure
description: Change how Rustbucket looks or behaves by editing the user's Lua config. Use when the user asks to change keymaps, the status line, themes or colors, layouts and panels, providers and models, permissions, plugins, the prompt or any rb.opt option.
argument-hint: "[what to change]"
---

# Configure Rustbucket

You change the user's Rustbucket config. The config is Lua, in the Neovim
style. Rustbucket's defaults are the runtime: Lua components embedded in the
binary, which always load first. Your edits go in the user's files and
change what the runtime does.

## Find your bearings

Run `rustbucket doc` first. It prints the user's config directory, the
directory of the Lua API stubs, and the doc topics. Then read what applies:

- `rustbucket doc <topic>` prints a component's doc (`ui`, `surfaces`,
  `themes`, `permissions`, `providers`) or a bundled plugin's (`git`, `vim`).
- `rustbucket doc runtime/<path>` prints a shipped file, and a directory
  lists its files. Read the defaults there, such as
  `runtime/ui/lua/rb/ui/keymaps.lua` or `runtime/ui/options/statusline.json`.
- The stubs directory holds one LuaCATS file per namespace, with every
  function and its description, and every `rb.opt` option in `opt.lua`.
  Search it for the exact name before you write a call.
- Read the user's `init.lua` and the modules it requires before you change
  anything.

The docs and stubs match the installed build, so trust them over memory.
When the stubs directory is missing, `rustbucket types --out <dir>` writes
the stubs there.

## Files and load order

The config directory is `~/.config/rustbucket`, or `$RUSTBUCKET_CONFIG_DIR`:

- `init.lua`: the entry point. `require("config.keys")` loads
  `lua/config/keys.lua`.
- `lua/`: the user's modules. A file at a runtime module's path, such as
  `lua/rb/ui/welcome.lua`, replaces that module.
- `lua/plugins/*.lua`: each returns a plugin spec when `init.lua` calls
  `rb.plugins.setup("plugins")`.
- `after/init.lua`: runs after every plugin loaded.
- `plugins/<name>/`: the user's plugins. One named after a runtime component
  replaces it.
- `skills/<name>/SKILL.md`, `AGENTS.md`, `SYSTEM.md`, `APPEND_SYSTEM.md`,
  `mcp.json`.

A project can have `.rustbucket/init.lua`, `.rustbucket/init.local.lua` and
`.rustbucket/after/init.lua`. They run after the user's files, and only once
the user trusts the project (`rustbucket trust`).

Each VM (the daemon's, each session's and the UI's) loads in this order: the
runtime, the user's `init.lua`, the project's files, the plugin spec, each
plugin, the `after/` files, then the `rb.opt` patches. The same files run in
every VM. `rb.opt` options work in each of them. A call to a namespace
another VM owns does nothing there, and `rustbucket health` warns about it,
so wrap `rb.ui.*` calls in `if rb.vm.kind == "ui" then ... end`.
`rb.vm.kind` is `"daemon"`, `"session"` or `"ui"`.

## Rules

- Edit the user's files only. The runtime is inside the binary. To change
  it, set an option, call the API or register a hook from the user's files.
- Prefer, in order: an `rb.opt` option, a documented call (`patch`, `set`,
  `insert`) or hook, then replacing one module. Copy runtime code only when
  the user wants to replace it whole.
- Put one concern in one module (`lua/config/statusline.lua`), required
  from `init.lua`. Follow the structure the user already has.
- Assign an option a table at its path: `rb.opt.compaction = { threshold =
  0.8 }`. Tables merge, lists replace. A wrong name or type raises at the
  line that assigns it.
- Turn a runtime component off with `rb.opt.<name> = { enabled = false }`
  (`-` becomes `_`: `rb.opt.usage_status`).
- Never write a secret into a file. Use `rb.auth.env("VAR")`, or tell the
  user to store the key with `/providers`.
- A file outside the working directory asks the user before you write it.

## Apply and check

- Run `rustbucket health`. It loads the config as a session does and reports
  each error with its file and line. Fix every error and warning you caused.
- Tell the user to type `/reload` for daemon and session changes: providers,
  models, permissions, agents, tools, the prompt.
- UI changes need a client restart: `rb.ui.*`, `rb.opt.ui.*`, themes,
  keymaps, the status line. `rustbucket health` cannot check them. The
  user's `/health` shows them in its UI tab.

## Where things live

| The user wants to change | Use | Doc |
|---|---|---|
| keys | `rb.ui.keymap.set(mode, key, action, { desc })`, `rb.ui.keymap.unset` | `runtime/ui/lua/rb/ui/keymaps.lua` |
| the status line | `rb.opt.ui.statusline`, the `statusline.segment` hook, `rb.ui.statusline.segment` and `insert` for a new segment; never a copied panel | `ui` ("Customizing the status line"), `surfaces` |
| colors and themes | `rb.opt.themes = { default = ... }`, `rb.ui.hl.set(group, spec)` | `themes` |
| layout and panels | `rb.ui.layout.replace`, `rb.opt.ui.panels` | `ui` |
| the input box, spinner, cards | `rb.opt.ui.<surface>`, `rb.ui.hook.set` | `surfaces`, `runtime/ui/options/` |
| notices and messages | `rb.opt.ui.messages` | `msg` |
| providers and models | `rb.providers.register`, `rb.providers.add`, `rb.opt.models` | `providers` |
| permissions | `rb.opt.permissions`, `rb.permissions.allow`, `ask`, `deny` | `permissions` |
| the system prompt | `rb.opt.prompt`, `SYSTEM.md`, `APPEND_SYSTEM.md`, `AGENTS.md` | `prompt` |
| agents | `rb.agents.patch`, `rb.agents.register` | `agents` |
| reminders, todo, formatters | `rb.opt.reminders`, `rb.opt.todo`, `rb.opt.format` | `reminders`, `todo`, `format` |
| plugins | a spec in `lua/plugins/<name>.lua`, `rb.plugins.setup` | the plugin's topic |
| commands, tools, events | `rb.commands`, `rb.opt.tools`, `rb.on(event, fn)` | the stubs |

## Examples

Format status line segments. Options change a segment's look. A hook
changes its text, and `ctx.default()` is the segment as it would draw:

```lua
-- lua/config/statusline.lua
rb.opt.ui.statusline = {
  segments = { cost = { prefix = "spent " }, cwd = { hide = true } },
}
if rb.vm.kind == "ui" then
  rb.ui.hook.set("statusline.segment", function(state, ctx)
    local node = ctx.default()
    if not node then return nil end
    node.text = node.text:gsub("^[^/]+/", "") -- drop the provider: "glm-4.7"
    return node
  end, { key = "model" })
end
```

Bind keys. The action is an action id or a slash command. A taken key is no
error: the user's binding wins.

```lua
-- lua/config/keys.lua
if rb.vm.kind == "ui" then
  rb.ui.keymap.set("insert", "<C-b>", "toggle_panel.sidebar", { desc = "Toggle the side column" })
  rb.ui.keymap.set("normal", "gh", "/health", { desc = "Open the health report" })
  rb.ui.keymap.unset("insert", "<C-g>")
end
```

Add a provider and make it the default. A catalog entry needs only its
name. An endpoint of your own needs a kind and a base URL:

```lua
-- lua/config/providers.lua
rb.providers.register("anthropic", { auth = rb.auth.env("ANTHROPIC_API_KEY") })
rb.providers.add({
  name = "local",
  kind = "openai-compat",
  base_url = "http://127.0.0.1:8080/v1",
  default_model = "qwen3-coder",
  models = { "qwen3-coder" },
})
rb.opt.models = { provider = "local", default = "local/qwen3-coder" }
```
