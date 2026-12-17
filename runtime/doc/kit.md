# kit

`rb.ui.kit` is the component library of the UI: windows, layouts, scroll
views, lists, menus, trees, tabs, tables, text fields, pickers,
confirmations, Markdown, key hints, gauges and spinners. `/health` and
`/status` are built on
it, and your `init.lua` and plugins can build the same windows.

`rb.ui.select`, `rb.ui.prompt` and `rb.ui.confirm` are the flat entry points
over it, as Neovim's `vim.ui.select` and `vim.ui.input`
([Asking the user](#asking-the-user)).

The kit is Lua over the window host `rb.ui.win`.
The host keeps a window's geometry, chrome, focus and keys and caches what it
drew. The kit adds components, kit actions, presets and the footer. Width,
wrapping and cutting of text are in Rust (`rb.ui.text`), so wide characters
line up and long text stays fast.

The component has no switch: other components build on it. It is a UI half
only, so it exists in the UI VM.

## A first window

```lua
local kit = rb.ui.kit

local view = kit.Scroll.new({ rows = { "first line", { { text = "warning", style = "ui.warn" } } } })
local win = kit.Win.new({
  style = "dialog",
  title = "notes",
  child = view,
  keys = { r = { function() view:set_rows({ "reloaded" }) end, desc = "reload" } },
})
win:mount()
```

`j`/`k` scroll, `q` and Esc close, and the footer lists `j/k move  r reload
? keys  q close`. `?` shows every key the window takes.

## Loading

Each field of `rb.ui.kit` loads its module on first use: a UI that opens no
kit window pays for none of it. `require("rb.ui.kit.list")` and
`rb.ui.kit.List` are the same table.

## Classes

Every component is a class made with `extend`. Classes are plain tables, so
you change every instance by patching a method, as you would a Neovim
plugin's:

```lua
local Badge = rb.ui.kit.Component:extend("Badge")
function Badge:init(opts) Badge.super.init(self, opts) self.label = opts.label end
function Badge:render(ctx) return rb.ui.kit.text.line({ rb.ui.kit.text.badge(self.label, "warn") }) end

rb.ui.kit.List.render_item = function(self, item, ctx) ... end  -- every list
```

A component has:

| Method | Does |
| --- | --- |
| `render(ctx)` | The node for `ctx.area` (`width`, `height`). Build nodes for what is in view only. |
| `children()`, `focused_child()` | The components inside it, and the one that takes actions first. |
| `keys()` | Keys it adds to its window, in the `keys` shape below. |
| `actions()` | The kit actions it handles: `Class.ACTIONS`, functions of `(self, ctx)` that return `false` when they did nothing. Patch `rb.ui.kit.List.ACTIONS.next` to change every list. |
| `action(name, ctx)` | Run a kit action: the focused child first, then itself. Returns whether something handled it and the command result the action returned. |
| `on(event, fn)`, `emit(event, ...)` | Events. They bubble to the components that hold this one, so the window hears the list inside it. `on` returns a handle with `remove()`. A handler that returns `false` stops the bubbling. A handler that returns a table stops it too: the table is a command result, `emit` returns it, and the key that caused the event hands it to the host. |
| `redraw()` | Render the window that holds it again. |
| `style(part, default)` | The theme style for a part: the instance's `styles` table, else `default`. |

## Windows: `kit.Win`

`kit.Win.new(opts)` takes every field of `rb.ui.win.open` plus:

| Field | Meaning |
| --- | --- |
| `style` | A preset: `float`, `dialog`, `help`, `split`, `sidebar`, `dropdown`, `notification`. |
| `child` | The component it shows. |
| `render(self, ctx)` | Instead of `child`: returns a node or a component. |
| `keys` | Kit keys (below). They add to the default keys. |
| `default_keys` | `false` starts from no keys. |
| `footer = "keys"` | The footer lists the keys that have a `desc`. Presets that take keys set it. |
| `on_input(ctx, ev)` | Events of the window's input fields, after the `kit.Input` they belong to has heard them. |

| Method | Does |
| --- | --- |
| `mount()` | Open it. Fires `mount`. |
| `unmount()`, `close()` | Close it. Fires `unmount`, then `close` once whatever closed it (a key, Esc, Ctrl-c, `close`). |
| `is_mounted()` | Whether it is open. A closed window mounts again with the same spec. |
| `update(patch)` | Change fields while it is open: title, geometry, keys. New keys rebuild the footer. |
| `redraw()`, `show()`, `hide()`, `focus()`, `info()` | As `rb.ui.win.*`. |

Events: `mount`, `unmount`, `close`, `show`, `hide`, `focus`, `blur`,
`resize`, `key` (a key nothing bound: `key`, `char`), `cancel`, and every
event of the components inside it.

### Presets

`rb.ui.kit.styles.presets` holds them; add or change one in `init.lua`.

| Preset | Shape |
| --- | --- |
| `float` | 80% by 80%, centered, dims what is under it. `/health`. |
| `dialog` | 76 cells wide, as tall as its content up to 85%, dims what is under it. `/status`. |
| `help` | 64 wide, as tall as its content. |
| `split` | Docked at the bottom, 30% high, a horizontal border. Does not take the focus. |
| `sidebar` | Docked at the right, 42 wide, no border. Does not take the focus. |
| `dropdown` | Under the input cursor, as large as its content, at most 60 by 12. |
| `notification` | Top right, 48 wide, takes no keys, over other windows. |

A window takes `blend` (0 to 100, 0 by default) from `rb.ui.win.open`, and
`update({ blend = n })` changes it while the window is open: its colors move
that far toward what is under it, and at 100 it shows what is under it. The
toast view fades a toast out with it. It needs RGB colors in the window and
under it: a screen on the terminal's own background has nothing to move
toward, and the window stays as it is until it closes.

### `rb.opt.ui.kit`

How kit windows look unless a window or its preset says otherwise:

```lua
rb.opt.ui.kit = {
  border = "rounded",    -- none, plain, rounded, double, thick, horizontal, or 8 characters
  title_pos = "left",    -- left, center, right
  footer_pos = "right",
  padding = { 0, 1 },    -- n, { v, h } or { top, right, bottom, left }, each 0 to 8
  backdrop = nil,        -- false, a dim percent 1 to 100 or a theme style; nil leaves it to the preset
}
```

A value out of range is a load error that names the field. A `backdrop` you
set wins over a preset's.

## Keys

A kit keys table maps key strings (keymap notation, sequences allowed:
`gg`, `<C-w>l`) to:

- a kit action name (`"next"`), run on the window's components,
- `"close"` or a UI action name (`"input.clear"`), run by the host,
- a function of `ctx`,
- `{ action, desc = "..." }`, the same with a footer entry,
- `false`, which drops a default.

```lua
keys = {
  ["<C-d>"] = { "scroll_half_down", desc = "half page" },
  gg = { function(ctx) list:select(1) end, desc = "top" },
  ["<Esc>"] = false,
}
```

The default keys are `rb.ui.kit.defaults.keys`; patch them in `init.lua`. A
default key whose action nothing in the window handles is left out, so a
scroll view takes no Enter.

| Keys | Action |
| --- | --- |
| `j` `<Down>` `<C-n>` / `k` `<Up>` `<C-p>` | `next` / `prev` |
| `gg` `<Home>` / `G` `<End>` | `first` / `last` |
| `<PageDown>` `<C-f>` / `<PageUp>` `<C-b>` | `page_down` / `page_up` |
| `<C-d>` / `<C-u>` | `scroll_half_down` / `scroll_half_up` |
| `<C-e>` / `<C-y>` | `scroll_down` / `scroll_up` |
| `<CR>` | `submit` |
| `<Space>` | `toggle_mark` (multi lists) |
| `<Tab>` `l` / `<S-Tab>` `h` | `tab_next` / `tab_prev` |
| `1` .. `9` | `tab_1` .. `tab_9` |
| `<C-w>w` / `<C-w>W` | `focus_next` / `focus_prev` (layouts) |
| `?` | `toggle_help`: the list of keys |
| `q` | `close` |

Esc closes a window unless a key binds it, and Ctrl-c always does.

### Command results

A key function's return value is a command result, as a command's `run`:
return `ctx.ipc.request(...)` to send a request. The same holds for a kit
action and for the events it causes. A `submit` handler on a list gets the
item and `ctx`, and what it returns reaches the host:

```lua
list:on("submit", function(_, item, ctx)
  return ctx.ipc.request("KillJob", { session_id = ctx.session_id, job_id = item.id })
end)
```

## Components

### `kit.text`

| Function | Does |
| --- | --- |
| `width(s)` | Cells `s` takes. |
| `pad(s, width, align?)` | Pads to `width` cells (`left`, `right`, `center`), cutting with `…` when wider. |
| `ellipsize(s, width, from_start?)` | Cuts to `width` cells with `…`. |
| `span(text, style)` | `{ text, style }`. |
| `line(spans, opts?)` | A `Line`: a `line` node with `append(text, style)`, `text()`, `width()`, `truncate(width)`, `pad(width, style)`. |
| `wrap(content, width, opts?)` | The `Line` rows of a string or spans. `hang` indents continued rows. |
| `rule(width, { text, align, char, style })` | `── Title ─────`. |
| `badge(text, level)` | A span in `ui.badge.<level>`: `ok`, `info`, `warn`, `err`. |
| `kv(rows, opts)` / `kv_lines(rows, opts)` | Keys in a column, values after them; with `width` a long value wraps under itself. A `nil` value shows `—`. |
| `stack(lines)` | Nodes one row high, stacked. |

### `kit.Scroll`

A viewport over rows. It wraps each row once per width and builds nodes for
the rows in view only. The laid-out rows are also keyed on the theme
generation, so a theme change lays them out again and the view restyles.

```lua
local log = kit.Scroll.new({ rows = {}, follow = true })
log:append({ "connected" })        -- a view at the end stays at the end
```

A row is a string, a list of spans, a `line` or `text` node (each wraps;
`hang` on the row indents continued rows) or any other node, which keeps its
height and scrolls as a whole. `rows` may be a function of the width.
Options: `follow`, `scrollbar` (default true), `wrap` (default true), `empty`.
Methods: `set_rows`, `append`, `scroll_to`, `scroll_by`, `to_top`, `to_end`,
`info()`. Event: `scroll`. The bar draws with the glyphs of
`rb.opt.ui.scrollbar`, shared by every scrollbar
([ui.md](ui.md#spinner-and-scrollbars)); `Scroll.bar(top, height, total)`
builds the column alone.

### `kit.List`

A selectable list that builds rows for what is in view: ten thousand items
cost as much as a screenful.

```lua
local list = kit.List.new({ items = {
  { id = "a", text = "alpha", detail = "first", section = "Letters" },
  { separator = true },
  { id = "b", text = "beta", hint = "b", disabled = true },
} })
list:on("submit", function(_, item) end)
```

The selection is kept by key (`id`, else `text`, or your `key(item)`):
`set_items` keeps the cursor on the same item when it is still there. Options:
`multi` (`<Space>` marks, `submit` hands over the marked items),
`wrap_cursor`, `selected`, `scrolloff`, `empty`, `render_item(item, ctx)`.
Methods: `set_items`, `items`, `selected`, `select`, `move`, `marked`,
`toggle_mark`, `submit`. Events: `change`, `submit`, `mark`.

### `kit.Tabs`

```lua
local tabs = kit.Tabs.new({ tabs = {
  { id = "all", label = "All", component = all },
  { id = "errors", label = "Errors", badge = 3, badge_level = "err", component = errors },
} })
```

A row of labels with an indicator under the active one, over the active tab's
component. Actions go to the active tab first. Methods: `select`, `active`,
`tab`, `tabs`, `set_tabs`, `set_badge`, `cycle`. Event: `change`.

### `kit.Table`

Columns over rows with a header. A column's `width` is cells, `"N%"`,
`"fit"` (the widest cell, the default) or `{ grow = n }`; `align`, `format`,
`style` (a name or a function of the row), `min`, `max`. `sort = { key, desc }`
sorts and marks the column; `sort_by(key)` flips it. A `selectable` table is a
List (cursor, `submit`); any other scrolls.

### `kit.Gauge`

A bar for a share of a budget, one row: label, bar, figure.

```lua
kit.Gauge.new({ label = "context", ratio = 0.42, text = "84k / 200k" })
kit.gauge.bar(0.42, 20)   -- the spans of a bar alone
```

The fill is `ui.gauge`, then `ui.gauge.warn` from `levels.warn` (0.8) and
`ui.gauge.err` from `levels.err` (0.95). With no share it shows `unknown`.
A bar is at most `kit.gauge.max_width` cells (32) unless `width` says.

### `kit.Spinner`

Its frame comes from the UI's one spinner clock (`rb.opt.ui.spinner`; see
[ui.md](ui.md#spinner-and-scrollbars)): it keeps no frames of its own, and
`spinner:clock()` reads the frame that shows now and its interval. While it
spins it asks its window for one render after the clock's interval through a
host timer, so an idle window costs nothing. `stop(label)` shows a check.

### `kit.Menu`

A List of choices with hotkeys. A hotkey picks its item at once; Enter picks
the selected one. The hotkey shows at the right edge of its row.

```lua
local menu = kit.Menu.new({ items = {
  kit.Menu.item("Open", { key = "o", desc = "in this view", value = "open" }),
  kit.Menu.separator("danger"),
  kit.Menu.item("Delete", { key = "d", value = "delete" }),
  "a plain string is an item",
} })
menu:on("submit", function(_, item, ctx) return run(item.value, ctx) end)
```

`Menu.item(text, { key, desc, value, id, icon, disabled, section })`,
`Menu.separator(text?)`. Every List option and method works, plus
`pick(index, ctx)`. `hotkeys = false` leaves the keys unbound.

### `kit.Tree`

Nodes that open and close, flattened into a List so the cursor moves over
what shows. Open state is kept by node id, so `set_nodes` keeps what was
open.

```lua
local tree = kit.Tree.new({
  nodes = {
    { id = "ui", text = "ui", open = true, children = { { id = "ui.kit", text = "kit" } } },
    { id = "tools", text = "tools", children = true },   -- loads on first open
  },
  children = function(node) return load(node.id) end,
})
```

A node is `{ id, text, detail?, hint?, icon?, children?, open?, value? }`.
`children = true` asks `opts.children(node)` the first time the node opens;
`reload(id)` forgets the answer. `l` and Right open (or step into the first
child), `h` and Left close (or go to the parent), Space and `o` toggle. Enter
toggles a node with children and submits a leaf; `submit_branches = true`
submits both. Options: `guides` (default true: `│ ├ └`), `indent`,
`selected`. Methods: `set_nodes`, `node`, `toggle(id, open?)`, `is_open`,
`reload`. Events: `toggle` (node, open), `submit` (node, ctx).

### `kit.Markdown`

A Scroll over `rb.ui.markdown.rows(text, width)`: headings, lists, code with
syntax colors and tables, drawn in Rust. The rows are laid out once per width;
`set_text` with the same text keeps them, and a theme change lays them out
again.

```lua
local md = kit.Markdown.new({ text = readme })
kit.Win.new({ style = "float", title = "README", child = md }):mount()
```

Options: `text`, `follow`, `scrollbar`, `empty`. Methods: `set_text`,
`text`, and the Scroll ones.

### `kit.Input`

A text field over the host's `input` node. The host owns the value and the
cursor and edits them in Rust (graphemes, words, paste, history), so typing
runs no Lua and no render. Lua hears the events.

```lua
local name = kit.Input.new({ prompt = "name ", placeholder = "a branch", history = "branch" })
name:on("submit", function(_, value, ctx) return create(value, ctx) end)
kit.Win.new({ style = "dialog", title = "new branch", child = name }):mount()
```

Options: `id` (unique in its window), `prompt`, `default`, `placeholder`,
`multiline`, `min_height`, `max_height`, `focus`, `history`, `secret`,
`max_bytes`, `on_change`, `on_submit`, `on_cancel`. Methods: `value()`,
`cursor()`, `set_value(value, cursor?)` (no event), `clear()`,
`update(patch)`. Events: `change`, `submit` and `cancel`, each with the value
and `ctx`; a `submit` handler may return a command result.

The field works in a kit `Win` or a kit panel that holds it when it mounts.
The window passes the host's `on_input` events to it. Editing keys: printable
characters, Backspace, Delete, Left, Right, Ctrl and Alt word moves, Home,
End, Ctrl-u, Ctrl-k, Ctrl-w; Enter submits, Esc cancels and closes, Up and
Down recall the `history` ring. In a multiline field Shift-Enter, Alt-Enter
or Ctrl-j break the line.

### `kit.pick`

A picker as a kit window: `rb.ui.kit.pick.open(opts)` opens a
`render = "nodes"` picker and
the window that shows it, in one of the layout presets. The command
palette, `/help`, `/theme`, `/layout`, `/rewind` and `/fork` are built on
it. Up and Down wrap between the first and last matches. Page Up and
Page Down stop at the ends.

```lua
rb.ui.kit.pick.open({
  preset = "default", title = "Commands", items = items,
  preview = function(item) return { kind = "text", text = item.detail } end,
  on_select = function(item) end,
})
```

The matching, the query and the selection stay native in Rust, so a list of
ten thousand items filters as fast as the native box, and typing runs no
Lua: the window renders once and the picker nodes read the picker's state
each frame.

Options: everything `rb.ui.picker.open` takes (`items`, `preview`,
`on_select`, `on_tab`, `on_cancel`, `on_highlight`, `selected`,
`initial_query`, `fuzzy`, `multi`, `max_height`), plus:

| Option | Does |
| --- | --- |
| `preset` | One of `rb.ui.kit.pick.presets`: `default` (a centered window over the screen), `vertical` (the list stacked over the preview), `ivy` (a full-width pane docked to the bottom), `dropdown` (a compact menu under the input cursor), `select` (a short chooser at the top edge), `sidebar` (a pane docked to the right). Default `default`. |
| `preview_pos` | `"right"`, `"bottom"` or `"hidden"`, over the preset's choice of where the preview pane goes. |
| `footer` | Whether the window draws its key-hint footer. Default `true`; the model picker turns it off when `rb.opt.ui.picker.hints.model` is `false`. |
| `toggle` | The key that hides and shows the preview pane, when the picker has a `preview`. Default `<C-t>`. |
| `win` | More fields for the window, over the preset. |

Enter chooses, Tab runs `on_tab` in its place, Esc and Ctrl-c cancel, and
each closes the window with the picker. A preview pane hides and shows on
the toggle key. Returns the `kit.Pick` window; `Pick:toggle_preview()` does
what the key does. Patch `rb.ui.kit.pick.presets` in `init.lua` to change a
shipped shape.

### `kit.Confirm`

A message over a row of choices. `&` marks a choice's hotkey (`"&Yes"` is
`y`, `&&` is a plain `&`); the hotkey picks the choice in either case. Left
and Right (and `h`, `l`, Tab) move between choices and Enter picks the one
under the cursor.

```lua
local c = kit.Confirm.new({ message = "Delete the branch?", choices = { "&Delete", "&Keep" }, default = 2 })
c:on("choose", function(_, index, label, ctx) end)
```

`message` is a string or a list of lines, each a string or `{ text, style }`.
`choices` defaults to `{ "&Yes", "&No" }`. `default` is the choice the
cursor starts on (default 1); `false` starts on none, so a habitual Enter
does nothing. Methods: `choose(index, ctx)`, `move(delta)`, `choices()`,
`buttons()`, `preferred_width()`. Event: `choose`.

Use `layout = "column"` to put each choice on its own row with a bracketed
hotkey. Up and Down also move between choices. In `rb.ui.confirm` a left
click on a row picks it when mouse capture is on (`/mouse on`).
Set `cancel = "Cancel"`
to add a final `[Esc] Cancel` choice. Picking it calls `on_choice` with
`nil`, just like pressing Esc.

### `kit.KeyHints` and the clue box

`key desc` pairs, in a row or a column. It takes a kit keys table (the
entries with a `desc`, grouped as a footer groups them) or the `next` rows of
a `keys.pending` event.

```lua
kit.KeyHints.new({ keys = { q = { "close", desc = "close" } } })
kit.KeyHints.new({ rows = ctx.next, layout = "column", max_rows = 12 })
```

`rb.ui.kit.clue` shows the column while a chord waits, as mini.clue does: a
small window at the bottom right that takes no focus and no keys.

```lua
rb.ui.on("keys.pending", function(ctx) rb.ui.kit.clue.show(ctx) end)
rb.ui.on("keys.done", function() rb.ui.kit.clue.hide() end)
```

`clue.show(ctx)` lists `ctx.next` under the title `ctx.typed` (no rows hides
it), `clue.hide()` takes it down, `clue.visible()` says whether it is up.
`clue.opts` holds `max_rows`, `min_width`, `max_width`, `row`, `col`,
`zindex` and `win` (more window fields); patch it in `init.lua`.

### `kit.panel`

A component as a layout panel:

```lua
local list = kit.List.new({ items = items })
list:on("submit", function(_, item) open(item) end)
kit.panel("my_list", list, {
  keys = { ["<Esc>"] = { function() rb.ui.focus.input() end, desc = "back" } },
})
```

Call it while the files load, as `rb.ui.panel.register`; a layout shows the
panel by id. The component's keys, the default keys and `keys` become keymap
bindings in the panel's context (mode `insert`, or `mode`), so they work
while the panel has the focus. `close` (`q`) gives the focus back to the
input. The panel renders the component again only on a key it handled,
`redraw()`, a new area, a change of focus, or a new session snapshot
(`redraw = "manual"` drops the snapshot, `"frame"` renders every frame).
`captures_keys` (the default) holds the keys nothing binds on the panel: the
input's editing keys do nothing, and a printable key returns the focus to the
input and is typed there (`false` leaves every unresolved key to the input).
Other options: `default_keys`, `on_input`, and the
`rb.ui.panel.register` fields `label`, `description`, `group`, `focusable`,
`min_width`, `min_height`, `input_context`. Returns the panel; `panel.child`
is the component.

A component whose keys change after the panel was made emits `keys_changed`
(`List:set_items` does, when the items' hotkeys differ): the panel binds
again — the keys that went are unset, the new or changed ones set — so a
menu whose items gain a hotkey answers it at once. A key that went is a
printable key nothing binds again: it returns the focus to the input and is
typed there. `panel:rebind()` does the same by hand.

### `kit.layout`

Boxes in a column or a row in one window:

```lua
local layout = kit.layout.row({
  { name = "list", size = "40%", border = "rounded", title = "Jobs", child = list },
  { name = "detail", size = { grow = 1 }, padding = { 0, 1 }, child = detail },
})
layout:toggle("detail")
layout:maximize("list")
```

`size` is cells, `"N%"`, `{ grow = n }` or `"fit"` (a node's rendered
height). A bare node in the list fits; a bare component grows. `focus_next`
and `focus_prev` move between the boxes that take actions; the focused box's
border is `ui.border.focus`.

## Asking the user

Three flat functions ask a question and call back. Each is a plain field of
`rb.ui`: replace it in `init.lua` and every caller, shipped or plugin, asks
your way, as with `vim.ui.select`.

| Call | Does |
| --- | --- |
| `rb.ui.select(items, opts, on_choice)` | One of `items`. `on_choice(item, index, ctx)`, or `nil, nil` when cancelled. Up to `rb.ui.kit.Select.menu_max` (12) items open a Menu in a dialog, the first nine on `1` to `9`; more open the native picker, which filters as you type. `opts`: `prompt` (the title), `format_item(item)` (a string, or `{ text, detail, hint, icon }`), `kind`, `selected`, `picker` (`true` or `false` forces one). |
| `rb.ui.prompt(opts, on_done)` | A line of text. `on_done(value, ctx)`, or `nil` when Esc or Ctrl-c closed it. `opts`: `prompt` (the title), `default`, `placeholder`, `multiline`, `max_height`, `history`, `secret`, `max_bytes`, `width`, `win`. |
| `rb.ui.confirm(opts, on_choice)` | One of a few choices. `on_choice(index, ctx)`, or `nil` when Esc or Ctrl-c closed it. `opts`: `title`, `message`, `choices` (default `{ "&Yes", "&No" }`), `default` (default 1, `false` for none), `width`, `win`. |

What a callback returns for an answer is a command result, so it can send a
request:

```lua
rb.ui.confirm({
  title = "Restart the daemon",
  message = { { text = "Running turns end.", style = "ui.warn" } },
  choices = { "&Restart", "&Keep" },
  default = 2,
}, function(index, ctx)
  if index == 1 then return { kind = "ui_action", action = "restart_daemon" } end
end)
```

For a question that cannot be undone, start the cursor on the safe choice
(`default = 2`) or on none (`default = false`), so a habitual Enter is safe.

Each returns its window (a `kit.Win`) or, for a long select, the picker's id.
`rb.ui.kit.Select.open`, `rb.ui.kit.Prompt.open` and `rb.ui.kit.Confirm.open`
are the shipped versions, to patch or call from a replacement.

## Styles

The kit draws with these `ui.*` styles, which its own defaults declare:
`ui.normal`, `ui.border`, `ui.border.focus`, `ui.title`, `ui.footer`,
`ui.backdrop`, `ui.key`, `ui.key.desc`, `ui.muted`, `ui.accent`, `ui.rule`,
`ui.ok`, `ui.info`, `ui.warn`, `ui.err`, `ui.kv.key`, `ui.kv.value`,
`ui.list.item`, `ui.list.selected`, `ui.list.selected.detail`,
`ui.list.marker`, `ui.list.detail`, `ui.list.match`, `ui.list.section`,
`ui.list.disabled`, `ui.input`, `ui.input.prompt`, `ui.input.placeholder`,
`ui.tabs.active`, `ui.tabs.inactive`, `ui.tabs.indicator`, `ui.tabs.rule`,
`ui.table.header`, `ui.table.row`, `ui.badge.ok`, `ui.badge.info`,
`ui.badge.warn`, `ui.badge.err`, `ui.gauge`, `ui.gauge.warn`,
`ui.gauge.err`, `ui.gauge.track`, `ui.scrollbar`, `ui.scrollbar.thumb`,
`ui.spinner`, `ui.msg.title`, `ui.msg.info`, `ui.msg.warn`, `ui.msg.err`,
`ui.msg.debug`.

The kit declares every `ui.*` group in the default layer, as a spec in palette
names or a link to another group (the list is
`require("rb.ui.kit.links").links`). They resolve through the active theme's
palette, so a theme needs no `ui.*` styles. A theme's own style of the same name
beats the default.
Your own group beats the kit's default, and the first default of a name stands:

```lua
rb.ui.hl.set("ui.border", { link = "my.border" })
```

A component's `styles` table changes one instance:
`kit.List.new({ styles = { selected = "my.selected" } })`.

## Types

`rustbucket types` writes the kit's classes with the rest of the stubs, from
`runtime/kit/types/kit.lua`.
