# msg

`rb.ui.msg` is the message layer of the UI, in the manner of noice.nvim: a
message is emitted, kept in a history ring, routed by filter to a view, and
shown by that view. Everything the UI wants to say — a toast, a progress
line, a command's answer — can go through it, and what a message looks like
becomes configuration instead of code.

```lua
local id = rb.ui.msg.emit({ text = "building", kind = "progress", progress = { pct = 40 } })
rb.ui.msg.update(id, { progress = { pct = 80, message = "linking" } })
rb.ui.msg.update(id, { progress = { done = true } })
rb.ui.msg.dismiss(id)

local recent = rb.ui.msg.history({ level = "warn", limit = 20 })
```

The host's own notices go through it too: what the host would draw as a
native toast — a daemon notice, a failed callback, a command's structured
answer — is claimed and emitted as a message (see [The claim](#the-claim)).
`rb.opt.ui.messages.enabled = false` gives the claim back and the native
toast stands again.

## A message

`emit(msg)` takes a table and returns the id. Every field is optional beyond
`text` or `node`, of which one must be present:

| Field | Holds |
|---|---|
| `id` | A string or a number. The same id again replaces that message where it sits: one history entry, and a shown message is updated in place rather than shown twice. Without one, a number is assigned. |
| `text`, `node` | The body. `node` is a `rb.ui.Node`, for a view that renders one. |
| `detail` | What a toast is too short to hold: code to copy, a longer explanation. The history keeps it, `/messages` shows it under the text and `y` copies it. A toast with a `detail` ends in a muted `details: /messages` line. |
| `title` | A heading, for views that draw one. |
| `level` | `debug`, `info` (the default), `warn` or `error`. |
| `kind` | What sort of thing the message is: `notify` (the default), `progress`, `command`, `daemon`, `echo` or `error`. Routes read it. |
| `source` | Who emitted it: `plugin:x`, `user` or `daemon`. Nothing fills it in for you. |
| `timeout_ms` | How long a shown message stays up: a whole number of milliseconds, or `false` to hold it until it is dismissed. Without one the time follows the level and the length of the text (see [Timing](#timing)). |
| `progress` | `{ pct = 0..100, message = ..., done = ... }`, for a view that draws a bar. |
| `desktop` | Also send the terminal notification. |
| `history` | Keep the message in the ring (the default). `false` keeps it out: a progress tick nobody will read again. |

The history record adds `at` (when the message was first emitted), `updates`
(how many times it changed) and `dismissed`.

`update(id, patch)` patches a message: `progress` merges field by field,
everything else replaces. A shown message's view hears of it and its timer
starts again. A patch cannot show a message nothing routed to a view.
`dismiss(id)` takes one message down, or every shown one when the id is nil;
the history keeps what it holds, marked dismissed. `clear()` empties the
ring; what a view shows stays shown. `notify(msg)` is `vim.notify` parity:
emit with `kind = "notify"`, whatever kind the table names.

## Toasts from your own code

A toast is for a transient event: something happened, say so in one short
sentence, and let it go.

```lua
rb.ui.msg.notify({ text = "Config reloaded" })
rb.ui.msg.notify({ text = "Build failed", level = "error" })
rb.ui.msg.notify({
  text = "Theme set to nord for this session",
  detail = '-- To keep it, put this in init.lua:\nrb.opt.themes.default = "nord"',
})
```

`rb.ui.notify({ text, level, timeout_ms, desktop })` shows the same toast
when the message layer holds the claim, and is the call that still works
with `rb.opt.ui.messages.enabled = false`. It has no `detail`: reach for
`rb.ui.msg.notify` when the message has one.

The rule for what goes in a toast:

- One sentence a person reads in a glance. No code, no key chords to copy,
  no list.
- Anything longer, or anything to copy, goes in `detail`. The toast points
  to `/messages`, which opens the whole message, and `y` there copies the
  `detail`.
- `level = "error"` for a failure, `"warn"` for something the user should
  look at. Both stay longer.
- A repeated `id` replaces its toast instead of stacking another.

## Timing

A message with no `timeout_ms` of its own, and no route that sets one, stays
for a time that follows what it says:

| Level | Base | Plus |
|---|---|---|
| `debug`, `info` | 4 s | 70 ms for each character past the first 30 |
| `warn` | 6 s | the same |
| `error` | 10 s | the same |

The most the length adds up to is 30 s in all. `rb.ui.msg.auto_timeout(msg)`
answers it for a message table. A `timeout_ms` on the message or on a route
wins and is kept as given, and `false` holds the message until
`rb.ui.msg.dismiss`. A toast fades during the last stretch (see
[Views](#views)); the timer of a toast that is updated or emitted again with
its id starts over.

## Routes

`rb.opt.ui.messages` holds the layer's on/off, the ring's size and the
routes:

```lua
rb.opt.ui.messages = {
  enabled = true,
  history = 500,
  routes = {
    { filter = { kind = "progress" }, view = "mini" },
    { filter = { kind = "echo" }, view = "none" },
    { filter = { level = "error" }, view = "toast" },
    { filter = { kind = "command" }, view = "transcript" },
    { filter = { find = "^steer" }, opts = { skip = true } },
    { filter = { min_lines = 6 }, view = "popup", opts = { timeout_ms = false } },
    { filter = {}, view = "toast" },
  },
}
```

That route list is what ships. The first route whose filter holds wins. A
filter is a table of fields that must all hold, or — where Lua code hands
one, as the query of `history` — a function that takes the message. A filter
with no fields holds for every message:

| Field | Holds when |
|---|---|
| `kind`, `level`, `source` | The message's value is the name, or one of the list. |
| `min_level` | The message's level is at least this one (`debug` < `info` < `warn` < `error`). |
| `find` | A Lua pattern matches somewhere in the text. |
| `min_lines`, `max_lines` | The text runs that many lines (a `node` body counts as one). |
| `any` | A list of filters, one of which holds. |
| `not` | A filter that does not hold. |

A route is `{ filter = ..., view = ..., opts = ... }`. A route with no
`view` shows nothing; a message no route catches is kept in the history and
shown nowhere, and so is one a route with `opts.skip` catches. `opts.stop =
false` does the opposite of stopping: the walk goes on, and a later match
takes the view and wins each option it names. `opts.timeout_ms` holds a
shown message up, over the message's own. Every other key of `opts` reaches
the view as it is.

The config is read once, on the first emit after your files loaded, and
kept: nothing here runs per frame, and a message nothing emits costs
nothing. A value the schema refuses is a diagnostic at load, and the
defaults stand.

## The history

`history(query)` returns the messages the ring holds, newest first, that the
query accepts. The query's fields are a route filter's, plus `limit`. The
query may itself be a function that takes each record — the one filter a
config cannot say. The ring keeps `rb.opt.ui.messages.history` messages
(500 by default); a message emitted again with an id the ring already holds
keeps its slot. `clear()` empties the ring: what a view shows stays up, and
ids already handed out stay used. `on(fn)` is told after every change —
`emit`, `update`, `dismiss` and `clear` all report, once the change is in —
and returns a handle with a `remove`. A listener runs inside the core and
must not emit; `/messages` is built on it.

`/messages` opens a window over the ring: a tab per band (All, Errors,
Warnings), `<CR>` the whole of the one under the cursor, `y` its `detail`
(or its text, when it has none) to the clipboard, `<Esc>` back to the list, `C` the ring emptied. The list is
read when the window opens; nothing there watches the ring.
`/messages clear` empties it without the window.

## Views

A view is how one kind of message is shown. `rb.ui.msg.view.register(name,
{ show, update, dismiss })` registers one; registering a name again replaces
it. `show(msg, opts, timing)` displays a message (the record, with `id` and
`at`; treat it as read-only), `update(id, msg, patch, opts, timing)` is told
the message changed, and `dismiss(id)` takes it down. `timing.timeout_ms` is
how long the message stays from this call, or `false` when it stays until
dismissed: a view that fades its message plans its steps by it. `update` and `dismiss` are
optional. The `opts` are the route's: `timeout_ms` and every key the route
passed through. The views the component ships use the kit (`rb.ui.kit`)
alone — a view of your own should too.

The layer ships seven. A route that names one that is not registered raises
when the first message reaches it.

| View | Shows |
|---|---|
| `toast` | A stack of windows at the top right, newest first. |
| `mini` | One line above the status line, the live messages aggregated. |
| `popup` | One focusable window for a long or rich message. |
| `split` | A docked bottom pane that keeps its messages as a log. |
| `transcript` | The message in the transcript, as a command's answer. |
| `desktop` | The terminal notification only (OSC 777, OSC 9 or the bell). |
| `none` | Nothing — for messages that only belong in the history. |

- **toast** — one window per message in the notification band (zindex 200),
  the newest at the top, the level's glyph in front of the first line and
  the text wrapped to the width. The oldest window beyond `max` closes; the
  messages themselves stay in the history. A `node` body does not draw (the
  title or the first line stands in): route node messages to `popup`. A
  message with a `detail` ends in a `details: /messages` line. During the
  last `fade_ms` of its time a toast blends into the screen under it in six
  steps (the window's `blend`); a held toast (`timeout_ms = false`) does not
  fade, and neither does one on a screen without RGB colors, which
  disappears when its time is up. Options: `max` (shown at once, default
  5), `width` (outer cells; the default is 45% of the screen, between 48 and
  90, never wider than the screen less 4), `max_lines` (text rows per
  message, default 6, the rest as `+N more`), `top_down` (default `true`;
  `false` stacks the newest under the older ones), `fade_ms` (default 600,
  `0` for no fade).
- **mini** — the live messages in one line: the newest's glyph (a spinner
  while it reports progress, `✓` when done, the level's dot otherwise), its
  text or progress message, the percent, and `+N` for the others. The line
  goes when the last live message leaves. No options.
- **popup** — one focusable window at a time: a rule with the title (or
  `kind · level`), the wrapped text or the node, the source under it. `q`
  and `<Esc>` close it (the message goes as dismissed), `y` copies the
  whole text; the newest message replaces what it holds. Options: `width`
  (default 76), `max_height` (default 24). The route usually pairs it with
  `timeout_ms = false`.
- **split** — a docked pane that opens with the first message and stays for
  the session, every message a row (glyph, time, first line), newest at the
  end and in view. `dismiss` changes nothing: the log is the point.
  Options: `height` (rows, default 10), `max` (rows kept, default 1000).
- **transcript** — `rb.ui.transcript.report` puts the node (or the text as
  the block's first line) in the transcript, drawn by the
  `content.command_notice` renderer — exactly where a UI with no msg layer
  puts a command's answer. No window and no timer: an answer is said once.
- **desktop** — raises the terminal notification for the message (`title`
  as its title) and draws nothing. A message that asked with `desktop =
  true` is not told twice: the core raises it at emit, whatever view shows
  it. The optional `notify` plugin selects the method. Set its `terminal`
  option to `bell` for a terminal bell, `osc9` or `osc777` for desktop
  messages, or `off` to silence terminal notifications. Without the plugin
  the method is OSC 777.
- **none** — nothing.

## The claim

The host has notices of its own: a daemon message, a failed UI callback,
`rb.ui.notify`, a command's structured answer, words the transcript shows
already. The layer claims them (`rb.ui.msg_claim`, set up by the
component's UI half through `rb.ui.msg.claim`), so they enter the pipeline
as messages instead of the native toast the host would draw. The notice
arrives as `{ text, level, kind, source, timeout_ms, node?, desktop? }`,
and the kind says what it becomes:

| Notice | Enters as |
|---|---|
| `kind = "command"` | A message of kind `command` carrying the `node` (or the text): the shipped routes put it in the transcript. |
| `kind = "echo"` | A message of kind `echo`: the transcript or connection indicator covers the event already, so the shipped routes keep it in the history and show it nowhere. |
| `kind = "daemon"` | Itself — the shipped routes toast it. |
| `kind = "error"` | Itself — a failed UI callback, toasted longer by the error route. |
| otherwise (`notify`) | Itself. A `rb.ui.notify` call is one message per level and text (its id is made of them), so the same words again keep the one message up — the rule the native toast held. |

`rb.opt.ui.messages.enabled = false` hands the notices back: the claim is
released and the host's own fallbacks stand again, from the notice that
found the layer off — the native toast, and the transcript for a command's
answer. Set it in a file that runs before the plugins load (`init.lua`) to
keep the native toast from the first notice.

## What the core refuses

Every field of a message, a patch, a filter, a route and a view is checked,
and an error names the field: `rb.ui.msg.emit: tone is not a message field
(id, text, detail, node, title, level, kind, source, timeout_ms, progress,
desktop, history)`. A `find` pattern is tried once when the routes are built, so a
malformed one raises then, not on the first message it sees.
