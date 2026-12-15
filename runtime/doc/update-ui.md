# update-ui

How the TUI shows a daemon swap and an update. The daemon decides and runs
all of it and tells its clients with events; this component only draws them.

This is a runtime component. It needs `ui` and goes off, quietly, when `ui` is
off. Turn it off with `rb.opt.update_ui = { enabled = false }`.

## What it draws

- A compatible server running a different build opens a dialog. Esc, Enter
  or a click dismisses it. Reconnecting to the same build leaves it closed.
  The `daemon.build_changed` event carries `daemon` and `client` build IDs.

- The block of a parked `selfdev_reload` call: what the swap waits for (each
  turn, child agent, monitor or job with its age), the switch, the reconnect,
  then the outcome the new daemon wrote.
- The `swap` segment: `swap waits for 2`, `switching to 1412`,
  `reconnecting to 1412…`, `update staged`, `update 1412`. Empty otherwise.
- The `selfdev` segment: `self-dev` while the session has self-dev rights.
- A notice when an update is available, staged or installed, and when a swap
  is committed, rolled back or cancelled.

Both segments go to the left group of the default status line. A layout or
a `rb.ui.statusline.patch` of your own places them by id.

## Replacing it

The module is `rb.ui.update`. A file `lua/rb/ui/update.lua` in your config dir
replaces it. It keeps these functions, which the tool renderer and the specs
call:

| Function | |
|---|---|
| `reload_card(display, output)` | the parked call's block, a UI node |
| `swap_segment(state)`, `selfdev_segment(state)` | the segments |
| `describe(event)` | a swap event as one line |
| `short_build(build)` | `0.1.0-main.1412+b077d665` as `1412` |

Or keep the module and handle the events yourself with `rb.ui.on`:
`daemon.swap.requested`, `daemon.swap.waiting`, `daemon.swap.switching`,
`daemon.swap.committed`, `daemon.swap.rolled_back`, `daemon.swap.cancelled`,
`update.available`, `update.staged`, `update.installed`.
