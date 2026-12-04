# health

The checks of rustbucket, as `:checkhealth` is Neovim's. `/health` (or
`/doctor`) shows them in a window with a tab per area. `rustbucket health` prints them
and exits 1 when a check reports an error.

## Running it

- `/health` runs every check. `/health core` runs the core checks only.
  `/health format` runs the checks of one component or plugin.
- `rustbucket health [name]` opens a session in the working directory, runs the same
  checks and closes it. `--cwd PATH` picks another directory. `--json` prints
  the report as JSON. The exit status is 0 when no check reported an error, 1
  when one did, and 2 when the checks could not run or the name matches
  nothing. The UI checks do not run there, since no UI does.
- The view has the tabs Overview, Config, Plugins, Providers, UI and Types.
  Overview counts the levels, lists every error and warning with its
  section, then each section with its counts. The other tabs show their
  sections, the ones with problems first and the problems first in each. A
  tab with problems shows their count. A plugin's own check goes under
  Plugins.
- The UI tab holds what only the UI knows: its diagnostics (callbacks that
  failed, names a stronger owner took, a keymap with no way out, the last UI
  configuration error), calls that reached another VM's namespace, and
  plugins with options and no setup in their UI half.
- `Tab` and `S-Tab`, `h` and `l` or `1` to `6` switch tabs. `j` and `k` or the
  arrow keys scroll, `gg` and `G` jump, `PageUp` and `PageDown` page, `r`
  runs the checks again, `?` lists the keys, and `q` or Esc closes it.

A report is sections of lines. Each line is `OK`, `INFO`, `WARNING` or
`ERROR`, with advice under it when there is something to do.

## The core checks

| Section | What it checks |
|---|---|
| `config` | the config files that ran, the ones that failed with the error and its line, and the problems that belong to no plugin |
| `plugins` | every plugin and component: on, off with the reason, or failed with the diagnostics |
| `wrong-vm calls (session)` and `(ui)` | calls that reached a namespace of another VM and did nothing, with the file that made them |
| `plugin options` | a plugin that declares options in its manifest and registers no `rb.plugin.setup` in the half it ships |
| `project trust` | whether the project's `.rustbucket` code is trusted, changed or waiting |
| `providers` | each registered provider and whether it has a credential. A missing credential of the provider in use is an error. No secret is printed |
| `type stubs` | whether the daemon wrote its type stubs, whether they are from the build it runs, and the error of the last failed write |

## Checks of your own

A component or a plugin ships a module that returns `check(h)`. The module
is `rb.<name>.health` for a component of the runtime (a `-` in the name
becomes `_`) and `<name>.health` for a plugin. The manifest key `health`
names another module.

```lua
-- lua/mytool/health.lua
local M = {}

function M.check(h)
  h.start("mytool")
  if rb.process.which("mytool") then
    h.ok("mytool is installed")
  else
    h.warn("mytool is not on PATH", "Install mytool, or turn the plugin off.")
  end
end

return M
```

`h` has `start(section)`, `ok(msg)`, `info(msg)`, `warn(msg, advice?)` and
`error(msg, advice?)`. `advice` is a string or a list of strings. A check that
raises costs only itself: it shows as an error and the run goes on.

A check runs with the capabilities of its plugin. The `health` component
declares `process` and `fs` so that it does not stop a check, and it adds
nothing to the plugin: a call must pass both the plugin's capabilities and
the component's. A plugin without `process` cannot run a program in its
check.

The report's data is in `rb.health.run(name?)`, which returns the sections.
`rb.health.format_text(report)` renders it as the text `rustbucket health` prints.

## What the host reports

The checks read `rb.diag`: `inert()` (calls into the namespaces of another
VM), `setups()` (plugins that registered a setup), `facts()` (the config
files, their errors, the plugins and the project trust the loader recorded)
and `host()` (the providers, the stubs and the daemon's build). The host
reports. What counts as a problem is Lua, in `rb.health.core`, and a file of
the same module path in your config directory replaces it.

## Options

`rb.opt.health.enabled = false` turns the component off, `/health` with it.
