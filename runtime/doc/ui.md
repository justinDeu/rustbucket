# ui

The default terminal UI, a runtime component: the transcript, input,
statusline panels, the `default` and `focus` layouts,
the keymaps, the slash commands, the statusline, the transcript and tool
renderers, the markdown renderer, the job and MCP views, `/status`, the
messages view, the welcome screen and the tool labels.

The component has a UI half only. It runs in the UI VM over modules under
`runtime/ui/lua/rb/ui/`. Module names are stable and load on access, so
`rb.ui.markdown` works with no `require`, and `require("rb.ui.markdown")`
works too. A file of the same module path in the config directory
(`<config>/lua/rb/ui/markdown.lua`) replaces the shipped one. You can also
patch a module in place, for example
`require("rb.ui.welcome").render = my_render`.

`todo`, `teams-ui` and `usage-status` need `ui` and go off with it. Plugins
such as `git` and `dictation` depend on it. It builds its windows with the
[kit](kit.md).

## Options

The options sit directly under `rb.opt.ui`, beside `rb.opt.ui.theme` and the
other UI options.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `enabled` | boolean | `true` | the whole component |
| `approval` | table | see below | presentation of the native approval card |
| `group_agent_calls` | boolean | `false` | group consecutive `spawn` calls in one assistant message |
| `group_background_agents` | boolean | `false` | render consecutive background `spawn` calls in one assistant message as a launch tree |

Beside these, each restylable surface has options declared by a schema file
under `runtime/ui/options/`, one per surface: `spinner.json` declares
`rb.opt.ui.spinner`.

## Diagrams

Put Mermaid markup in a fenced `mermaid` block. For a custom drawing use a
fenced `excalidraw` block containing a complete version 2 scene in JSON.
You can write text before and after either block. Rustbucket renders the
diagram locally with the installed binary. It needs no server, browser or
additional command. The Rust renderers support a subset of each format.
Keep the original source for editing and for features that render differently
in other applications.

Open `/health` and select **UI** to see this client's display mode, enabled
formats and draft review setting. Each submitted turn tells the model which
formats are visible on the submitting terminal.

| Display | Mermaid | Excalidraw |
|---|---|---|
| Kitty, iTerm2 or Sixel graphics | Image | Image |
| Unicode or ASCII | Text diagram for supported types, including flows and sequences | Source and export in the viewer |
| Source or disabled format | Ordinary code fence | Ordinary code fence |

Kitty graphics stay visible as you scroll, including through tmux with
passthrough enabled. With iTerm2 or Sixel graphics, a dim label holds the
diagram's place during scrolling. The image returns once the view has been
still for 115 ms and the visible portion is ready.

Click a diagram to open it, or use `/diagrams` to open the newest diagram
in the loaded conversation. With several diagrams the viewer shows a list
on the left. Click a row or use the mouse wheel to browse. At fit size,
Up and Down move through the list. Tab toggles the list for more space.
Use `[` and `]` to browse at any zoom, `s` for source, `c` to copy source
and `Esc` to close. Use `+` and `-` to zoom an image, arrow keys to pan
and `0` to fit. If a preview fails, open the viewer for the source.

With mouse capture on, dragging across visible transcript text highlights
it and copies it on release. Esc clears the highlight. Use `/mouse off`
to leave selection to your terminal. The **Copy image** button below a diagram
copies the full diagram as a PNG, even if only part of it is visible.
To copy editable source, open the diagram and press `c` or click **Copy source**.
Image copying uses `wl-copy` on Wayland, `xclip` on X11 or the macOS
pasteboard. If the clipboard is unavailable, use **Export** to save a file.

Click **Export** below the diagram or press `e` in the viewer. Type or
paste a filename and click **Save** or press Enter. The extension selects
SVG, PNG, JPG or JPEG. Save `.mmd` or `.excalidraw` for editable source.
The daemon creates a new file relative to the session directory or at an
absolute or `~/` path. The parent directory must exist. Existing files are
never overwritten. Rendering and export accept up to 256 KiB of source.

The defaults in `init.lua` are

```lua
rb.opt.ui.diagrams = {
  display = "auto",
  mermaid = true,
  excalidraw = true,
  review = true,
}
```

Set either format to `false` to disable it. The default uses terminal
identifiers for Kitty, Ghostty, iTerm2, WezTerm, mintty and Sixel terminals.
Other terminals, including GNU Screen, fall back to text. For an
unrecognized graphics terminal, set `display` to `"kitty"`, `"iterm2"` or
`"sixel"` when running directly in that terminal. Use `"unicode"`, `"ascii"`
or `"source"` to restrict rendering.

Inside tmux, Rustbucket checks the attached client and pane settings once
at startup. Ghostty and Kitty can display graphics with passthrough on.
The check reads the output of `tmux display-message` through a private pipe.
It never reads keystrokes, queries the terminal for replies or changes tmux
settings. If tmux cannot identify your compatible client, try `display = "kitty"`.
When passthrough is off, a startup warning points to **UI** in `/health`.

To opt in for one pane, run `tmux set -p allow-passthrough on` in that
pane before launching Rustbucket. To enable it for visible panes by default,
use `set -g allow-passthrough on` in tmux.conf and apply the option in the
running server. This lets programs send escape sequences directly to the
outer terminal. Restart the TUI after changing this setting or switching
to a different terminal emulator.

Inline graphics fit the available width and up to two thirds of the screen
height, capped at 64 rows. The viewer still offers zoom and pan.

With Excalidraw graphics and a vision model, `review` enables up to three
local draft previews per turn. The active model is instructed to inspect a
PNG at typical inline size, correct defects and preview revisions. It also
receives warnings for missing text bindings and labels outside their boxes.
Each preview gets a short status line, so you can see when the tool ran.
The model decides whether to call it and which version to publish.
Drafts remain in tool history and images go to the model provider like
other tool images. Set `review = false` to turn this off.

Run `rustbucket render-diagram excalidraw licenses </dev/null` to read
the bundled renderer and font notices.

## Spinner and scrollbars

One spinner clock serves every spinner. `rb.opt.ui.spinner` holds its data —
`frames`, the list of glyphs, and `interval_ms`, how long one shows — and the
runtime owns the phase: each redraw it puts the frame that shows now in
`state.ui.spinner`, where the transcript's waiting spinner reads it, and
`rb.ui.spinner()` returns it (`{ frame = "...", interval_ms = ... }`) where no
`ctx.state` reaches, as in a window's render. Nothing keeps a frame list of
its own: the kit's `Spinner` and the dictation indicator follow the same
clock, and the runtime wakes at the clock's interval while one spins. The
pace once lived at `rb.opt.ui.timing.spinner_ms`; setting that now refuses
the load and names `rb.opt.ui.spinner.interval_ms`.

The clock's glyph is styled by the `ui.spinner` group.

Every scrollbar — the kit's lists, tables, trees and views, the pickers, and
the transcript's own — draws with the glyphs of `rb.opt.ui.scrollbar`:
`track`, `thumb` and `min_thumb`, the fewest rows the thumb keeps. The kit's
bars are styled by the `ui.scrollbar` and `ui.scrollbar.thumb` groups.

The transcript's scrollbar is painted by the runtime, one column over the
panel's rows, so a scroll step costs no Lua round trip and the transcript
does not re-wrap when the bar appears or hides. `rb.opt.ui.transcript.scrollbar`
says when it draws: `enabled` (off by default), `side` (`"left"` or
`"right"`), and `auto_hide_ms`, how long the bar stays after the last scroll
(`0` keeps it up while the transcript overflows). Its styles are the
`ui.transcript.scrollbar` and `ui.transcript.scrollbar.thumb` groups, links
to the scrollbar's own. The panel reports its window as `scroll = { offset,
total, viewport }` (rows; the offset is 0 at the live bottom), and the
runtime derives the share the statusline's scroll segment reads from
`state.transcript.scroll_pct`.

### Transcript notices

Plain notices from commands, plugins and the daemon use the same markers
as command results. A bullet marks information, `!` a warning and `✗` an
error. Agent updates keep their directional arrows. Search and copy use
the original text, including diagnostic details and command output.

A successful `/reload` lists the permission mode and configuration paths
once. Diagnostics follow it. Mouse capture, dictation settings and diagram copy
confirmations appear as toasts. Reconnection progress appears in the status line. You can
review these updates in `/messages`. A reconnect failure or an interrupted
turn also leaves an explanation in the transcript.

### Following live output

The transcript follows the newest output while its offset is 0. The wheel,
`PageUp` and the like scroll it up and leave it there, and you can keep
typing: new output grows the rows below and the window holds still. While it
is away, the control `↓ Jump to bottom  42 more rows  Ctrl+End` sits in the
top border of the input. Layouts without a free border use the last row of
the transcript.
The number counts rows below the window. Narrow views drop the count first,
then shorten the action and hide the shortcut if there is no room for it.

Three things return to the bottom and follow again:

- `<C-End>`, in insert and in normal mode, the action
  `transcript.scroll_bottom` (the pill shows whichever key you bound to it).
  `G` in normal mode moves the navigation cursor to the last item.
- Sending input: `input.submit`, `input.queue` and `input.send_now` snap the
  transcript to the bottom, as does running a slash command.
- Clicking the pill, or turning the wheel down to the bottom.

The pill is painted by the runtime, like the scrollbar, and appears only
while the offset is above 0. `rb.opt.ui.transcript.jump_hint` holds `enabled`
(on by default) and `text`, the words, where `{rows}` is the rows below and
`{key}` the key bound to `transcript.scroll_bottom` (the ` · {key}` part
drops when none is). The default uses `ui.transcript.jump_hint` for the action,
`ui.transcript.jump_hint.count` for the count and `ui.transcript.jump_hint.key`
for the shortcut. Custom text uses the action style.

## Status

`/status` opens the session at a glance in a kit window (`rb.ui.status`):

- Session: model and effort, provider, permission mode, folder, the branch
  with its marks when the folder is in a git repository, the session id.
- Usage: context use as a gauge with the token numbers, the session's
  tokens, its cost, and the provider's subscription limits as gauges with the
  time to their reset.
- Client: the daemon link and what it is doing, running jobs and agents,
  queued messages.

It reads the UI's state only and follows it while it is open. What the UI
does not have it says so: a cost no response priced reads `unknown`, a
provider without limits reads `the provider reports none`. The session
title, the build version (shown only when the client and the daemon differ)
and the config path are not in the UI's state and read `not reported to the
UI`. `require("rb.ui.status").rows(state, width)` returns the lines, for a
panel of your own.

## Tool results

The transcript marks a successful skill load as **Used skill**. Skill
discovery lists names and descriptions, model discovery shows
provider-qualified models and available capabilities, and **Ask** shows
the questions and answers, including any notes. Select a tool call in
normal mode and press `za` to see its full output. The fold uses the same
tool-card styles and options as the rest of the transcript.
Sent agent messages show a preview. Expand the card to inspect the delivery
receipt. Cancellations remain visible. Recipients see the sender and the
message. Agent message, result
submission and apply or discard cards show their full input inside the
fold. Apply and discard receipts report whether the child's workspace was
removed. Background agent results, job exits and monitor outcomes show
the human-readable part of their notifications. The untrusted label
identifies agent messages. The preview omits the delegation notice without
changing the message sent to the model.

## Jobs

A command the model starts with `run_in_background` (or a shell that exits
and leaves processes behind) is a background job. The daemon lets it run
until its command ends, the model or you stop it, its session closes or the
daemon stops. **A job has no time limit**: the shell tool's `timeout_secs`
bounds a foreground command only. The UI shows how long a job has run, never
a time left.

Three places show a job, and each keeps a clock that moves once a second:

- The card of the call that started it: `job_dev  running 12m03s`, then the
  log's path. When the job ends the same row reads `exit 0 after 3m10s`
  (`exit 2`, `signal 9` and `stopped` for the other endings). The row is
  cached with its message, so the transcript fills the clock in for the
  rows on screen (`rb.ui.job_clock.decorate`). A job the daemon has not
  listed shows `…`. The card's id and clock have the groups `ui.tool.job.id`
  and `ui.tool.job.live`.
- The `jobs` segment of the status line: `jobs:2 12m03s`, the number running
  and how long the one that started first has run. It is empty when none
  runs.
- `/jobs`, a kit window (`rb.ui.jobs`). The list has a row per job, running
  ones first, with its state, start time and time taken. Under it, the
  selected job: its state as a badge with the time it has taken, `limit` (for
  a running job), when it started and ended, the folder it ran in (`cwd`,
  when the daemon reports it), the command wrapped, the log's path and size,
  and the last lines the job wrote. The view reads the log itself, the last
  8 KiB of it, so a running job's output is live. The lines have no escape
  sequences and show a progress bar's last redraw.

The log holds the command's stdout and stderr. A command that redirects its
own output (`> file`, `tee`) leaves it short or empty, and the view says so
when the log is empty. `2>&1` only joins the two streams.

| Key | Does |
|---|---|
| `j` `k` | move between jobs |
| `o` or `Enter` | open the log in `$VISUAL` or `$EDITOR` |
| `x` (also `d`, `Del`) | stop the job: TERM, then KILL after a short grace |
| `y` | copy the log's path |
| `q` | close |

`/jobs kill <id>` stops a job without opening the view. The footer lists the
keys. `require("rb.ui.job_clock")` has `format`, `elapsed`, `describe` and
`longest_running`, for a panel or a segment of your own.

## Idle recap

After a turn finishes and the keyboard and mouse have been idle for two
minutes, the default layout shows a one-line recap in the status bar.
The permission mode stays visible. The composer and transcript keep their
positions when it appears or disappears. It extracts the outcome
and a follow-up from a long answer locally, without a new model call.
Typing or scrolling dismisses it. Short answers, approvals and questions
don't need another row. The recap stays out of the transcript and model
context. The standalone `recap` panel remains available for custom layouts
that want two rows instead.

## Context

`/context` shows the last known context count, the selected model's window
capacity, and how many tokens remain. The meter normally uses the provider's
prompt and reply counts. A response without usage leaves the previous count
in place. Compaction and rewind supply estimates. An unknown count or capacity
appears as such, and usage over capacity shows the overage.

The chart below the meter shows the previous request's estimated input by
source. Each bar and percentage uses the estimated input total as its scale.
It includes system instructions, user and assistant messages, tool schemas,
calls and results, skills, summaries, notes, mentions, attachments and message
framing when present. A legacy record can show a single transcript row. The
estimate uses about four bytes per text token and image dimensions for
pictures. The daemon sends the breakdown with a response. Compaction and
rewind clear it until a new response arrives.

Related sources share a theme color. The chart uses distinct filled and empty
glyphs, and every row has a label, count and percentage. Very narrow windows
show those values in text. Use `j` and `k` to scroll if the chart runs beyond
the window. The window updates when the status snapshot changes.
`require("rb.ui.context").rows(state, width)` returns the lines, for a panel
of your own.

## Cost

`/cost` opens what the session has spent in a kit window (`rb.ui.cost`): a
table with one row per response the session booked — when it answered, on
which model, the tokens as they were billed, and what that cost — with a
total row per model under them and the session's own total at the foot. The
command asks the daemon for its ledger; each response's usage event appends
the row it booked while the window is open.

A price the catalog does not have reads `unknown`, never `$0.00`: the row,
the model's total and the session's total each say so on their own. The
window holds the newest 500 rows; the totals are the session's own sums over
every response it booked. `require("rb.ui.cost").rows(state)` returns the
table rows, for a view of your own.

## Messages

`/messages` opens the history ring of the message layer
([msg](msg.md), `rb.ui.msg`) in a kit window (`rb.ui.messages_view`): the
newest message on top, each row with its time, level, source and first line.
Three tabs — All, Errors and Warnings — carry badge counts of what they
hold. `enter` reads the whole message in a popup, `y` copies one, and
`/messages clear` empties the ring (what a view shows stays up). The window
renders when a message is reported, never per frame.

## Attach screenshots

Copy an image and press **Ctrl-V** in the main prompt. Use **Alt-V** if
your terminal intercepts Ctrl-V. A highlighted `[Image #1]` appears at the
cursor. Paste again to add another picture, and type around the labels,
for example `Compare [Image #1] with [Image #2]`. Left and Right step over a
label. Backspace just after it or Delete on it removes it. Ctrl-C clears
the whole draft. Removing the last copy of a label releases its picture.

The TUI reads the desktop clipboard on the machine running Rustbucket.
Install `wl-clipboard` on Wayland, `xclip` on X11, or `pngpaste` on macOS.
In tmux, use the same keys. Rustbucket checks the pane's session for
`DISPLAY` and `WAYLAND_DISPLAY`. The clipboard helper needs access to that
display. SSH and tmux's text buffers alone cannot supply image bytes.
If the display is unavailable, drag an image file into the terminal or
mention a file accessible to the client with `@path.png`.

Your terminal's regular text paste still inserts text, including whitespace.
An empty bracketed paste also checks for a picture. Some terminals send
nothing for a copied screenshot, so use the dedicated image keys there.

The prompt accepts PNG, JPEG, GIF and WebP. A message can contain up to
20 images, including image mentions. Each upload can be up to 25 MiB,
with 64 MiB total before encoding. Clipboard images stay in memory until
sent or discarded. The daemon checks and resizes the bytes for the model,
stores images with the session and keeps the original if it resizes one.
A known text-only model rejects new pictures and leaves the draft editable.
Use **Ctrl-P** to change models without clearing the prompt. Old images
already in the conversation become text placeholders on a text-only model.

## Copy

`/copy` opens the last assistant reply in a kit window (`rb.ui.copy`): the
whole reply first, then each fenced code block in order, labeled with its
number, its language, its first line and its line count, with a preview of
the selection under the list. Enter copies the selection and closes with a
short notice; `/copy <n>` copies the n-th block with no window. With no reply
yet a notice says so. The reply and the block walk mirror the `<C-y>` key's
path in Rust, so both copy the same text.

During a graceful restart, `/jobs` includes background jobs holding up the
restart in other sessions. Select a row to see its owning session. Press
`x` to stop that job, or close the panel and use `/swap cancel` to keep
the daemon and jobs running. A restart never replays a shell command.

## Thinking

Ctrl+O also reveals routine model context such as available skills,
date and goal reminders. Agent messages and background results stay visible.

Thinking blocks show one dim line. While streaming, the preview types a sentence or heading one grapheme at a time,
holds it for three seconds and erases it when the next preview is ready. When the small tier is set,
the daemon can send up to 1,600 bytes of recent visible thinking to
that provider to describe the current objective across recent steps. These calls use no tools,
can cost tokens and run at most once every five seconds per active turn.
If the tier is unset or the request fails, the preview uses the streamed
text locally. The preview never replaces the saved text. Expanding the
block always shows all the text received so far. `rb.opt.ui.transcript.roles.thinking`
holds the words and the default: `collapsed = false` starts every block open.

Ctrl-O (`transcript.thinking_toggle`, bound in insert and normal mode)
flips every thinking block between the line and the full text, in place. It
changes no mode and takes no focus, so you can read the reasoning while you
type a reply. The flip holds for thinking that streams in afterwards, and
drops the folds set block by block (`za`, `o`, `c` in normal mode, which
override one block until the next flip). Esc plays no part.

## Streaming replies

The cursor advances through the reply in small steps about 16 ms apart.
The terminal measures how quickly characters arrive and speeds up when
more text is waiting. It aims to show the last characters within 320 ms
of receiving them. Commands and plugins can read the complete reply as
soon as it arrives. Opening an existing conversation shows it immediately.

To show incoming text as soon as each frame draws, set this in `init.lua`.

```lua
rb.opt.ui.timing.smooth_streaming = false
```

## Live blocks

`rb.ui.live` keeps keyed blocks at the bottom of the transcript, under the
spinner and the reply that streams, above the queued messages. A block stays
until it is removed, and setting its key again changes it where it is, so a
status that changes never adds a line to the transcript. `init.lua` and a
plugin's UI half use it the same way:

```lua
local live = rb.ui.live
live.set("index", { text = "Indexing 3 of 10", style = "body.dim" })
live.update("index", { text = "Indexing 4 of 10" })
live.remove("index")
```

| Call | Does |
|---|---|
| `set(key, block, opts?)` | creates the block, or replaces the one of that key. `opts.redraw = false` asks for no frame, for a block a file declares as it loads |
| `update(key, fields)` | changes some fields; `false` when no block has the key. A new `text`, `node` or `render` drops the other two |
| `remove(key)` | removes the block; `false` when there was none |
| `get(key)`, `keys()` | a copy of a block, the keys in draw order |

`place = "lead"` puts a block under the last message and above the reply
that streams, or above the welcome screen when there is no message yet: a
notice that belongs where the session starts. The default, `"tail"`, puts
it at the bottom.

A block holds exactly one of `text` (one line, with an optional `style`),
`node` (any render node) or `render`, a function of `ctx` (`state`, `width`)
called each frame that returns a node, or nil to draw nothing. A `render`
block follows the state with no calls to `update`. `order` (default 50)
places blocks, lower first, then by key. A `render` that fails draws nothing,
and its error is in `rb.ui.live.failures[key]`. A block that counts down asks
for its next frame with `rb.ui.request_redraw_after`.

### Retries

While a failed request waits to be sent again, the block `rb.retry`
(`rb.ui.retry_status`) says why and when, and counts down in place:

```
╭─────────────────────────────────────────────────────────────────╮
│  ! Rate limited (429) · Retry attempt 2/5 · Trying again in 7s  │
│    Anthropic rate limit reached (HTTP 429)                      │
╰─────────────────────────────────────────────────────────────────╯
```

The box is a warning box (`rb.ui.live.box`), with a blank row above it and
the transcript's blank row under it, so it touches neither the spinner nor
the input. Its outline is the theme's `warn` color and its fill a tint of
it (`warn_bg`), through the `ui.live.warn.*` groups
([themes.md](themes.md#live)). `rb.ui.live.box({ level, lines, width })`
draws the same box for any block: `level` is `"warn"` or `"error"` (the
`ui.live.error.*` groups, a red outline and tint), `lines` a list of span
lists fit to `rb.ui.live.inner(width)` cells.

At five seconds or less the countdown switches to milliseconds and
refreshes about 30 times per second. A short or zero Retry-After hint
still respects exponential backoff.

It reads `state.transcript.streaming.retry` (`attempt`, `max_retries`,
`cause` as `rate_limited`, `overloaded`, `server` or `connection`, `status`,
`reason`, `delay_ms`, and `retry_at` in Unix milliseconds), which the next
event of the request clears: its start, its first content, the turn's end, a
cancel or an error. Nothing stays in the transcript once the request gets
through. When the retries run out, the error shows as any error does.
Replace
`require("rb.ui.retry_status").node` to draw it another way, or remove the
block with `rb.ui.live.remove("rb.retry")`.

## Slash commands

### The completion popup

Typing `/` opens a popup of command names, and a space after a name opens the
values of its next argument. The popup's keys:

| Key | Does |
|---|---|
| Tab | takes the highlighted row into the line. It never runs the line |
| Enter | takes the highlighted row only after Up, Down or `<C-n>` moved it, or when a partial word is under the cursor. Otherwise it runs the line as typed |
| Up, Down, `<C-n>` | move the highlight |
| Esc | closes the popup and keeps the text. Typing opens it again |

What Enter does with nothing moved:

| The line | Enter |
|---|---|
| `/theme ` or a later argument with nothing typed of it (an argument due) | runs the line. A command that has a picker opens it, one that needs the argument opens its argument picker or answers with its usage. The first row is never filled in |
| `/mode`, `/mode plan` (a name or an argument typed in full, in any case) | runs, spelled as the row spells it |
| `/mo`, `/mode pl` (a partial word) | completes it with the top row and waits |
| `/rename` (a name typed in full that needs an argument) | adds the space and waits |

The keys belong to the popup while it is open and run ahead of the keymap.
The actions `autocomplete.next`, `autocomplete.prev`, `autocomplete.accept`
(Tab), `autocomplete.accept_submit` (Enter) and `autocomplete.close` run from
keymaps for a binding of your own, and from Lua as `rb.ui.autocomplete.*`.

### While a turn runs

A command typed during a turn either runs at once or waits for the turn to
end. A waiting command shows as a queued card and runs on `TurnReady`. The
daemon queues messages, never commands, and refuses a command of its own
while a turn holds the session.

`during_turn` in `rb.ui.command.register` decides it for a command of the UI:
`"run"`, `"queue"` (the default), or a function that gets `{ args, input }`
and answers `"run"` or `"queue"`. Every command the runtime ships says which.

| Runs at once | Why |
|---|---|
| `/help` `/status` `/context` `/cost` `/usage` `/keys` `/messages` `/copy` `/inspect` `/jobs` `/agents` `/mcp` `/health` `/todo` `/diff` | a view of local state, or a read the daemon answers without the turn |
| `/theme` `/highlight` `/layout` `/mouse` `/config` `/prompt` `/dictation` | local UI |
| `/model` `/effort` | the daemon applies the choice from the next turn. The turn that runs keeps its provider and reasoning setting |
| `/mode` `/permissions` `/providers` `/monitor` `/selfdev` `/swap` | settings and views that act on the running turn on purpose |
| `/reload` `/trust` | the daemon reloads at once and the session reloads when its turn ends, which its notice says |
| `/restart` | requires an idle session and restarts this client. In dangerous mode, choose `[Y]` to keep it, `[N]` for regular mode or `[Esc]` to cancel |
| `/skills` `/sessions` `/rename` `/export` `/reconnect` `/restart-daemon` `/exit` `/new` | a read, a record the turn does not hold, or the end of the client |
| `/tree` `/rewind` `/undo` `/redo` `/fork` | the picker opens at once. The daemon refuses the change while a turn runs, and its notice says so |

| Waits for the turn | Why |
|---|---|
| `/add-dir` | the daemon changes the session's record, which a turn holds for its whole length |
| every command of the daemon: `/compact`, `/format`, skills, MCP prompts, prompt files | they start a turn or rewrite the transcript, so the daemon runs them in the session's turn slot |

A plugin that wants a read of its own to run during a turn registers a UI
command with `during_turn = "run"` over an `rb.rpc` handler, as the `git`
plugin does for `/diff`.

### Prompt history

`/rewind` and `/fork` (also `/branch`) open the same searchable history.
The newest prompt is at the bottom, just above `● HEAD`, the current end
of the conversation. Press Up to go back, Down to move forward, Home or
End to jump, and Esc to leave. Type words to search full prompts, branch
titles and session IDs. Ctrl-T hides or restores the preview.

- `/fork` starts at HEAD. Enter there copies all messages to a new session.
  On a numbered prompt, Enter copies everything **before** it. For example,
  select prompt 4 to keep the first three turns, including their tool
  calls and results. Edit the fourth prompt in the new input box. The
  source stays intact. Forks share workspace files. Use `/new` to start
  empty.
- `/rewind` starts on the newest prompt. Enter previews a cut **before**
  the selected prompt in this session. Check the message count and file
  choices. A second Enter alone makes no changes. Use the highlighted key
  to confirm or Esc to cancel. Shell effects stay in place.
- `◆` leads to another saved session. Enter resumes it, with the usual
  checks before leaving the current one. The tree shows the original
  source, its other forks (siblings), and forks of this conversation.
  Each connection appears after the last prompt copied at the split.
  A `◇` at the top means the split could not be verified, for example
  after a rewind past that point or with an older log. A repeated prompt
  number alone never creates a connection. Use `/tree` for the folder.

### Session tree

`/tree` lists conversations saved in the current folder. A fork appears
under the session it came from. The marker `●` identifies the current
session, with its numbered prompts underneath, newest first. A fork
records how many turns it copied, even if its source is rewound later.
If its parent was deleted, the fork still opens from the top level.

| Key | Action |
|---|---|
| Up / Down or `k` / `j` | Move between sessions and prompts |
| Left / Right or `h` / `l` | Collapse or expand a branch, or move to its parent or first child |
| Enter | Resume another session, select the latest prompt in the current one, or fork before a numbered prompt |
| `f` | Fork the highlighted conversation in full, or just the part before a highlighted prompt |
| `r` | Review a rewind before the highlighted prompt in the current session |
| Esc or `q` | Close the tree |

A fork shares the folder. The starting Git branch and revision appear
when available. A resume, fork or rewind leaves Git on its current branch.
Sessions saved by older builds can lack a starting revision or fork point.

A numbered prompt shows how many messages a rewind would remove. The
file count and up to three paths compare the pre-turn snapshot with the
latest one. A code restore can also affect edits made since the latest
snapshot, including other edits in the same folder. With no matching
snapshot the tree offers only a conversation rewind. The confirmation
starts with no choice selected. External actions stay in effect. `/undo`
steps back one prompt with its files, and `/redo` reverses a code restore
without bringing back removed messages.

### Search the current transcript

While typing a prompt, press **Ctrl-R** to start at the newest match or
**Ctrl-F** to start at the oldest. Type or paste a phrase. Search ignores
case. Each keystroke updates the highlights, counter and scroll position.
The search prompt uses `?` for reverse and `/` for forward. The counter
shows each occurrence in chronological order, even
when a phrase appears several times in one message. For example, `[3/3]`
means the newest of three matches.

| Key while searching | Action |
|---|---|
| Ctrl-R or ↑ | Select an older match |
| Ctrl-F or ↓ | Select a newer match |
| Ctrl-O | Include or skip collapsed thinking for this search |
| Enter | Keep the highlights and jump to the selected occurrence |
| Esc | Restore the previous scroll position and return to the draft |

While typing the query, `n` and `N` enter letters. Press Enter to navigate.
Then `n` continues in the direction you started and `N` goes the other way.
The optional `search` status line segment can also display the counter.

| Started with | `n` | `N` |
|---|---|---|
| Ctrl-R | Older ↑ | Newer ↓ |
| Ctrl-F | Newer ↓ | Older ↑ |

Search includes expanded thinking by default. Press Ctrl-O while editing
the query to include collapsed thinking, or press it again to skip it.
To include collapsed thinking in every new search, set
`rb.opt.ui.transcript.search_collapsed_thinking = true` in `init.lua`.
The default is `false`.

A collapsed trace opens temporarily for a matching occurrence. It folds
back when you move to a match outside it, cancel with Esc, or press `i`
after Enter to clear highlights and resume typing. Search leaves your
draft untouched.

The `search.reverse` binding applies in insert mode. The optional Vim
plugin keeps Ctrl-R for redo in normal mode.

### Search saved conversations

`/search words to find` searches for that phrase anywhere in a saved
prompt or assistant reply, ignoring case. `/search` alone asks for the
phrase. The scope is the **current working directory**, the same as the
session picker. A sibling directory in a Git repository is a different
scope. Use `/search --all words to find` for all projects or
`/search --tools words to find` to include tool output saved in the
transcript. Combine both switches, or put `--` before a literal phrase
that starts with a switch.

Use `j`/`k` or the arrow keys to select an excerpt. `Enter` opens the
saved session at that message, fetching earlier pages if needed.
`n` and `p` show older and newer results. `Esc` closes the window.
A rewind can remove a message between searching and opening it. In that
case the client warns and leaves the cursor unset.

A page scans up to 64 saved conversations or 32 MiB and returns at most
30 matching messages. Empty pages advance automatically while the window
is open. **Skipped** counts logs over 32 MiB, logs changed since the list
was read, and unreadable logs. The search covers resumable sessions and
excludes child agents, instructions, reasoning and external output files.
It reads local logs without keeping a second index of their contents.

## Settings

`/settings` opens General and `/plugins` opens Plugins in the same window.
Press Tab or Shift-Tab to switch tabs. Use the arrow keys and Enter to edit.

### Models

Open `/settings` and press Tab. The header shows the current session.
Use `/model` and `/effort` for that session. The default effort applies
where the session, agent and model have no choice of their own.

Select a row with Up or Down. On rows with two columns, use Left for
the model and Right for effort. Enter edits the selected cell. Press x
to remove its saved override and restore what Lua or the defaults supply.
To remove a saved custom alias, open its model picker and select Reset alias.

- **Delegation** guides the lead agent. Manual asks it to wait for an
  explicit request. Balanced suggests independent work and large searches.
  Proactive encourages early parallel work. Orchestrator asks the lead to
  divide substantial work, integrate and verify. These are instructions to
  the model. The existing spawn limits and permissions still apply.
- **Defaults** controls new task agents. By default they inherit their
  parent's model. Auto lets the lead choose small, medium or large for the
  task. You decide which provider, model and effort each tier means. An
  empty tier inherits. An automatic choice on another provider is skipped
  unless Cross provider is on. This switch only governs automatic tiers.
- **Aliases** can select a model, set effort or do both. An alias with
  only an effort uses the parent model. The `small` alias also selects the model
  for plugin calls to `small` and `web_fetch` with a `prompt`. To migrate
  from `models.small` or the global `small_model`, set
  `rb.opt.models.aliases.small = { model = "provider/model" }`.
  Without this alias, plugins default to the session model and web fetch
  returns the page. Omit `prompt` to fetch text or JSON directly even
  when the small tier is set.
- **Agents** lets you override the model and effort of individual roles.
  Inherit selects the parent model even if the agent has its own default.
  Forks share the parent's model and effort. Resuming a task keeps its
  saved model, and can change the effort for its next turn.

For example, these user settings in `init.lua` keep every task on the
parent model and vary only the effort.

```lua
rb.opt.models = {
  reasoning_effort = "medium",
  delegation = "balanced",
  child = { model = "auto" },
  aliases = {
    small = { effort = "low" },
    medium = { effort = "medium" },
    large = { effort = "high" },
  },
  agents = { explore = { model = "small" } },
}
```

To pin an alias to a specific model, include `model = "provider/model"`.
Use a registered provider name and the full model slug, including any
slashes. The lead can search the session menu with `list_models` without
making inference requests. Ask for an exact provider and model or an
alias such as `@small` to override the default for a task. A requested
effort wins over the alias. The provider still applies model limits and
translates the level to its request format. See `rustbucket doc providers`
for custom Chat Completions effort names.

### Plugins

Move up and down the sidebar to preview a plugin's description and options.
Press Right or Enter to move into its settings. Enter toggles the plugin or
edits the selected option. Left returns to the sidebar. Press `x` to reset
one option in the details pane. In the sidebar, `x` asks before removing all
saved overrides for that plugin. On small terminals the two panes alternate.

The sidebar lists plugins alphabetically. You can edit user, installed and
bundled plugins. Project and session plugins are marked `view` because
their settings stay local. Built-in runtime components and sensitive
options are omitted.

For example, choose `suggestions`, select a model, then enable it. Pressing
Tab inserts the suggested reply for editing. The plugin starts off because
it sends an excerpt of the last answer in an extra model request.

Edits are saved in the `plugins` section of the user's `settings.json`.
They apply after the user's Lua settings and before the project's settings.
Idle sessions reload and busy sessions pick up changes between turns.
Resetting a plugin restores what the Lua files and manifest specify.

A plugin declares editable fields in the `config` object in `plugin.json`.
The manifest is available even when a plugin is off. For instance, this
field opens the model picker in the Plugins tab.

```json
{ "config": { "model": { "type": "string", "editor": "model", "default": "small" } } }
```

The plugin receives its merged values through `rb.plugin.setup(function(opts) … end)`.
Boolean, string, number, integer and enum fields get editors automatically.
Use Lua for functions and structured values.

### General

General shows the default mode, the auto reviewer's model and effort, and the theme. Each row shows the
value in effect and where it comes from: `default`, `init.lua:14`,
`settings.json`, or `settings.json (overrides init.lua:14: dusk)` when the
saved value hides another. Enter changes the value and saves it at once;
`x` drops the saved value, so what `init.lua` or the default says shows
again.

The values go to `settings.json` in the config directory, written by the
daemon and never by hand-edited Lua. Its `opt` section is a sparse tree of
`rb.opt` paths, and `model` holds the provider and model `/model` last
chose:

```json
{
  "opt": {
    "permissions": { "modes": { "auto": { "reviewer": { "provider": "anthropic", "model": "claude-haiku-4-5" } } } },
    "themes": { "default": "nord" }
  },
  "model": { "provider": "anthropic", "model": "claude-sonnet-4-5" }
}
```

Each VM applies the file right after the user's `init.lua`, as the user's
own values, so a saved value wins over `init.lua` and a trusted project's
files still apply after it (a project can only restrict). The user's
`after/init.lua` runs later still. The first time a saved value hides a
different `init.lua` value, a session's open says so once. A saved value
that a session VM reads loads every session again; a theme only the UI
reads.

A later setting is a field in a section of `require("rb.ui.settings").sections`:
its `rb.opt` paths and how it is changed (`choice`, `model`, `theme`).

When the default mode needs a reviewer model nobody set, a card where the
session starts (under the last message and above the reply to come, or above
the welcome screen) says which mode the session runs in instead and how to
set one (`rb.ui.mode_notice`). It goes when the mode changes or the user
sends a line, a message or a command; a refused switch to the mode shows it
again.

## Approval card

The approval card is native: its choices, scopes, grants and keys belong to
the runtime. `rb.opt.ui.approval` changes presentation only:

```lua
rb.opt.ui.approval = {
  layout = "horizontal",            -- or "vertical": one footer key per row
  compact = false,                  -- true drops the where row and key words
  labels = { once = "Once", deny = "Reject" },
}
```

`labels` renames the footer words of `once`, `always`, `deny`, `tell`, `edit`
and `details`. No option changes what a decision means.

## Agent call trees

```lua
rb.opt.ui.group_agent_calls = true
```

This enables both synchronous `spawn` groups and the background launch trees
below. Runs stay within one assistant message and one tool kind; prose and
other calls break them. Synchronous headers say **agent calls**, with completed
counts only for non-error results. Pending calls do not claim to be running.
All synchronous results, errors, notices, attribution and individual folds use
the ordinary rendering path; none are suppressed as launch acknowledgements.
The older `group_background_agents` option remains async-only. Both default to
false; either option enables async grouping.

## Background agent launch trees

Opt in from `init.lua`:

```lua
rb.opt.ui.group_background_agents = true
```

Runs of two or more consecutive background `spawn` calls (`background = true`
in the input) share a summary and
`├`/`└` children. Text, other tools, and message boundaries break a run.
Streaming calls and calls awaiting results say **launching**, not launched.
Only a non-error JSON result with a nonempty string `spawn_id` and
`status = "running"` confirms a launch. Mixed groups count confirmed,
pending, and unconfirmed launches; each child also shows its status.
This describes the launch acknowledgement, not the agent's current lifecycle.

Children retain their call IDs, individual navigation and folds, hook and
auto-approval attribution. Confirmed launch results are hidden when folded;
expanding a child shows its original result (with the usual output limits).
An agent's start notice is hidden while its exact `spawn` card is in the
transcript, including pending calls and individual cards. Standalone starts
and finish notices stay visible.
Errors, denials, cancellations, unknown payloads, and orphan results remain
visible. Grouped children draw through the tool surface's built-ins unless a
`tool.call` hook takes the card; a hook that wants a launch group's child
to keep its built-in card returns nil.

## Tool labels

`rb.ui.tool_label(name)` returns how a tool shows. `rb.ui.tool_label.set(name,
label)` names a tool. This component names the built-in tools. A tool with no
label shows its name title-cased, and a tool of an MCP server shows
`server · tool`. A tool's `rb.opt.ui.tool.tools.<name>.label` beats the
registry.

## Tool cards

The tool surface (`runtime/doc/surfaces.md`, "tool") draws them. A
`tool.call` hook, keyed by tool name, returns the whole card and owns the
call's result; the `todo` component draws `todo_write` this way:

```lua
rb.ui.hook.set("tool.call", function(vm, ctx)
  return { kind = "card", style = "ui.tool.output", children = { ... } }
end, { key = "todo_write" })
```

A hook that fails or returns nil leaves the built-in cards for that call.

## Layouts

The `default` layout stacks, top to bottom:

1. the transcript, which takes the free rows,
2. the [session goal](goal.md) while set, up to two rows,
3. the todo checklist, only while the model keeps a list, up to seven rows,
4. the config hint, one row while an update is pending,
5. the input box, one text row when empty, growing with what you type up to
   ten text rows,
6. the status line, one row under the box,
7. the agent list while child runs are present.

The `focus` layout keeps the transcript, the optional config hint and the input.

### The bottom area

The checklist (see [todo.md](todo.md)) has no border: a dim `Tasks 2/5`
header and the items, indented two spaces. The leaf names `todo` with
`fit_content = true, optional = true`, so it takes no rows for an empty list
and nothing breaks when the `todo` component is off.

The input box has a rounded border, in the `ui.input.border` style stacked
with its state's variant (`ui.input.border.busy` while a turn runs,
`ui.input.border.queued` while messages wait, `.search`, `.dictation`,
`.observe` in a child's view, `.idle`, and `ui.input.border.plan` on top of
any of them in plan mode). The prompt `❯` takes `ui.input.prompt`, stacked
the same way. An empty box shows the dim `placeholder` option (style
`ui.input.placeholder`; the search and dictation states default it to empty).
The border carries no key hints while idle. During a turn it reads
`enter steers · esc stops`, or `esc takes back` while messages wait. Search,
dictation and an overflowing paste keep their own footers and titles. Every
one of these is an option of the `input` surface
(`rb.opt.ui.input` and its `states`), decorated by the `input.decorate` hook
([surfaces.md](surfaces.md#input)). A pending
approval or menu takes the box over as before, down to the status line's row.

A child agent's view (Enter on it in the agent list, `/agents`,
`rb.ui.agent.open`) switches the screen to that agent, at any depth, inside
the main session's attachment. Its transcript fills the view, live while it
runs, and the box talks to it as to any session. The agent list under the
box is the tree along the way to the agent on screen: main's children, and
the children of each agent on the way, indented. It marks the agent on
screen (`●` on main, `▸` on a child, in `agents.current`), and the box's
title names it. Enter on a row of the list enters that agent, so the same
steps lead down the tree.

The default status line shows the selected model and its reasoning effort in
parentheses. Custom segments read the same `state.model`, `state.provider.current`,
`state.status.context`, `state.status.effort` and `state.usage` fields when
visiting a child. The attached session still owns approvals and navigation.

The tree shows the latest reported context size (`ctx`) of each child.
The totals in `/agents` add up all requests in that child's session.
Each request counts its whole prompt, including repeated and cached
input. Cached reads in the details are part of the input total.

The action column describes the latest operation. Waiting for approval,
retrying and writing take precedence over an older tool label. When the
small tier is configured, its activity preview can also summarize the
last five tool labels, including filenames or hosts. This uses the same
rate limit as thinking previews and omits raw commands and tool results.

Down moves through wrapped input rows, then through newer messages in
input history until it restores the draft. Another Down selects the current agent
when the agent list is visible. Up from `main` goes back to the input.
Enter keeps the tree focused so Down and Enter open the next agent.
Esc or typing returns to the current input. Enter on `main` returns directly to the main session from any depth.
While visiting a child, its input history is separate. Returning to the
main session restores its draft and history position.

Press Ctrl+Enter to interrupt the current step and send your message
immediately within the same child run. Press Enter in a running child's view to steer that child. The message
appears below its transcript while waiting and joins the transcript at
the next step. Reopening the child shows any messages still waiting.
Sending to a finished child resumes it.
Scripts can check `rb.ui.input.get().browsing_history` and call
`rb.ui.agent.main()` to return to the main session.

A message to a child goes as `SubmitInput` to the child's session: Enter
steers its running turn, `input.queue` waits for the turn to end, and
`input.send_now` interrupts it, as on the main session. A child that
finished runs again with the message, under its parent's authority, and the
view follows the new run. Every binding, the search and the slash commands
work as in the main view, but a command that acts on the attached session (a
skill, `/compact`, `/model`, `/mode`, `/rewind`, `/fork` and the others a
command marks `session = true`) is refused in a child's view, since it would
act on the main session. The approvals of the tree, a child's among them,
show and are answered there.

The default keys mean this in a child's view:

- Esc (`input.interrupt_queue`, bound in insert, normal and approval mode)
  returns from the input to main and restores its draft. It interrupts no turn. Search and
  code-block mode keep their own Esc.
- Ctrl-C (`input.clear_or_cancel`) clears a non-empty box. With an empty
  box it pauses the child without waking the parent. The tree shows
  `paused` and the next message resumes the child. Explicit waits and
  foreground calls still settle. With the child idle a double press goes up a level. It never
  cancels the main session's turn and never quits from a child's view.
- `agent.back` and `rb.ui.agent.back` visit the immediate parent.

A selection a script or the vim plugin sets (`rb.ui.input.select`) draws with
the `ui.input.selection` style, which falls back to `ui.input.cursor` when a
theme names no such style.

The `config_hint` panel in both layouts puts `/restart — config updated`
above the input, aligned right. It takes no space when the files are current.
For project files that the daemon supplies, run `/reload` first. Custom layouts
can include the same fitted panel. The status line omits this hint, including
when a segment lists diagnostics.

The status line is aligned with the typed text of the box. Its sections are
named segments, joined with a dim ` │ ` (the groups and the separators are
`rb.opt.ui.statusline`'s, the [statusline surface](surfaces.md#statusline)):

| Group | Segments |
|---|---|
| left | `mode` (only outside insert mode), `nav_position`, `model`, `cwd` (the folder's name), `git` (the repository, [below](#the-git-segment)), then `context`, `limits` and `cost` (the `usage-status` component); the `vim` plugin inserts its `vim` chip after `mode` when it is on |
| center | `status` (what the session is in: `paused` while a card waits, `reviewing` while the auto reviewer judges a batch, `agents: N` while children run, `cancelling…` while a cancel is under way; nothing for the model's own work or for the last event), then `connection`, `auto_review` (`auto review blocked`, while the reviewer's circuit is open), `dictation`, `jobs` (`jobs:2 12m03s`: the count and the longest-running job's time), `mcp`, `team_status` (`teams: N`), `pipeline_status` (`pipes: N`), `scroll`, each only when it has something to show |
| right | `shortcuts` (`? shortcuts`, while idle), `permission_mode` (colored by `ui.statusline.perm.<mode>`) |

`effort`, `provider`, `cwd_path` (the whole path), `status`, `tokens` and
`diagnostics` are segments you can add with `rb.ui.statusline.insert`. `?`
opens the help in normal mode (press Esc first). When the line is narrow, the
hint goes first, then the center group, then the left group from its tail.

### The git segment

The `git` segment, after the folder, says where the session's working
directory stands in its git repository. The daemon reads the repository (it
is the daemon's, not a plugin's) and sends the result in the status snapshot,
so every client agrees on it. The segment shows nothing outside a repository,
and before the first read has finished.

```
main                a clean tree (the name is green)
main ●3             three files changed
main ●3 !1 ↑2 ↓1    one of them in conflict, two commits ahead, one behind
@1bce100 ●2 rebase  a detached head with a rebase waiting for you
```

| Part | Says |
|---|---|
| `main` | the branch, in the `clean` color when nothing changed, staged or untracked. `@1bce100` is a detached head, the short commit |
| `●N` | `N` files differ from `HEAD`, staged, changed in the work tree or untracked, each counted once |
| `!N` | `N` files in conflict, not counted in `●` |
| `↑N` `↓N` | commits ahead of and behind the upstream. Left out at zero, and for a branch with no upstream |
| `rebase`, `merge`, `cherry-pick`, `revert`, `am`, `bisect` | the operation that stopped and waits |
| `?` | the last read failed or timed out, so what shows is the one before it |

A line too narrow for the segment does not drop it at once. The hint and the
center group go first, then the usage segments after the branch, then the
folder (`cwd`), which the branch outlasts: what state the repository is in
matters more than where it is. Then the segment offers smaller forms, and the
line takes them in turn:

1. the whole of it, with a branch name of up to 28 cells
2. the same, with a name of up to 18 cells
3. no counts and the two arrows as one mark (`feature/PRO… ● ! ↑↓ pick`), a
   name of up to 12 cells
4. the name, 8 cells, and the marks that matter: the operation under way,
   files in conflict, else the dirty mark (`feature… pick !`)
5. those marks alone (`pick !`)
6. one `!`, in the colour of what waits, when an operation or a conflict does

A form that says what the one before it said is left out. `feature/long-name`
keeps `feature/` and the end of the rest (`feature/…ng-name`), and any other
name loses its tail. A detached head's commit is never cut. Only when the
last form does not fit does the branch go, and the model outlasts it.
An operation waiting for you and files in conflict outlast the rest of the
segment, the branch name included. A segment of your own can offer forms the
same way: its render returns `forms = { node, node }`, each a table like the
render's own and each smaller than the one before, and `outlasts = { "cwd" }`
to name segments before it in its group that the line drops first.

The groups, each a link to a generic one, so every theme colors them from its
own palette: `ui.statusline.git.branch` (`ui.muted`), `.clean` (`ui.ok`, the name of a branch with a clean tree),
`.dirty` (`ui.warn`), `.conflict` (bold `err`), `.ahead` (`ui.ok`),
`.behind` (`ui.warn`), `.op` (bold `warn`) and `.stale` (`ui.muted`).

What the daemon reads, for a hook or a segment of your own, is
`state.status.git`, absent outside a repository:

| Field | Holds |
|---|---|
| `root` | the top of the work tree |
| `head` | `{ kind = "branch", name }`, `{ kind = "unborn", name }` (no commit yet) or `{ kind = "detached", commit }` |
| `upstream` | `{ name, ahead, behind, gone }`, absent with no upstream. `gone` is set when the upstream branch was deleted |
| `changes` | `{ staged, unstaged, untracked, conflicts, paths }`. A file in the index and again in the tree counts in `staged` and `unstaged`, and once in `paths` |
| `operation` | `rebase`, `am`, `merge`, `cherry_pick`, `revert` or `bisect`, absent when none |
| `linked_worktree` | `true` in a worktree made with `git worktree add` |
| `stale` | `true` when the last read failed |

The daemon reads with `git status --porcelain=v2 --branch`, with no shell, in
a task of its own that never holds a turn or the UI, and never takes the
index lock. Each git run stops at 5 seconds, and a read that fails keeps the
last state and marks it stale. A repository's own config cannot start a
program through it (`core.fsmonitor`, a clean filter, a hook). It reads when
the session opens, after each tool and at the end of each turn, when a client
attaches, when the terminal window gets focus back (a `git checkout` in
another terminal shows then), and, while a client is attached, every 10
seconds for a change made outside the agent. A repository where `git status`
is slow is read less often, in proportion to what a read costs. Sessions in one repository share each read, and the daemon runs at most two reads at a time, so many sessions or repositories do not multiply the git processes.

### Customizing the status line

Never copy the status line into your config and register it as a panel: that
freezes every segment at the version you copied. Each change below is a few
lines in `init.lua` and leaves the rest of the line alone. The options are
the [statusline surface's](surfaces.md#statusline).

**Change one segment.** Set a `statusline.segment` hook keyed by the segment's
id. Its first argument is the state. A node it returns replaces the segment,
`nil` leaves the built-in as it is, `false` hides it. This shows only the
share for `context`:

```lua
rb.ui.hook.set("statusline.segment", function(state)
  local context = state.status and state.status.context
  if not context or not context.percent then
    return nil
  end
  return { text = "ctx " .. math.floor(context.percent) .. "%", style = "body.dim" }
end, { key = "context" })
```

To edit what the built-in drew instead of building a node, take it from
`ctx.default()`. Setting `text` on that node is enough, even for `context`
and `limits`, which draw in parts:

```lua
rb.ui.hook.set("statusline.segment", function(state, ctx)
  local seg = ctx.default()
  if seg then
    seg.text = (seg.text:gsub("^ctx ", ""))
  end
  return seg
end, { key = "context" })
```

**Add a segment.** Register it, then put it into a group of the `default`
composition:

```lua
rb.ui.statusline.segment("clock", {
  render = function(state)
    return { text = os.date("%H:%M"), style = "body.dim" }
  end,
})
rb.ui.statusline.insert("default", "right", "clock", { before = "permission_mode" })
```

`insert` takes `{ after = id }`, `{ before = id }` or neither (the end of the
group). A segment that a plugin registers goes in the same way: name its id.

**Hide a segment.** One option, no code:

```lua
rb.opt.ui.statusline = { segments = { cost = { hide = true } } }
```

The same `segments.<id>` entry takes `style`, `prefix`, `suffix` and
`min_width`. `left`, `center` and `right` of `rb.opt.ui.statusline` reorder or
drop whole segments.

**Which one.** Use the hook to change a segment that exists: it keeps the
built-in's data handling, composes with the segment's options and with other
hooks, and needs none of its code. Registering a segment under an id that a
runtime component already registered also works, because your `init.lua` ranks
above it, but the built-in's render is then gone and you carry its rules
yourself. Use `rb.ui.statusline.segment` for new ids.

What the line holds is steady state: the model, the folder, the usage figures,
`paused` while a card waits, `agents: N` while children run, a link that is
down. A thing that happened (a tool ran, the config reloaded, a title changed)
is the transcript's or the notice layer's, and the line does not narrate it.

The `agents` panel (from the `todo` component) and the team panels
(from `teams-ui`) are building blocks. A layout of your own places them. This
`init.lua` puts the checklist and the agent roster in a 38-column column to the
right of the transcript:

```lua
rb.ui.layout.replace("default", {
  root = {
    direction = "vertical",
    children = {
      {
        direction = "horizontal",
        grow = 1,
        children = {
          { panel = "transcript", grow = 1, min_height = 5 },
          {
            direction = "vertical",
            width = 38,
            children = {
              { panel = "todo", height = 12 },
              { panel = "agents", height = 10 },
            },
          },
        },
      },
      { panel = "statusline", height = 1 },
      { panel = "input", height = 7 },
    },
  },
})
```

Panels of the `sidebar` group (`todo`, `agents` and the team panels) toggle
together with the `toggle_panel.sidebar` action, and one by one with
`toggle_panel.<id>`. Bind a key or write a command for it:

```lua
rb.ui.keymap.set("insert", "<C-b>", "toggle_panel.sidebar", { desc = "Toggle the side column" })
```

`rb.opt.ui.panels.default_hidden = { "agents" }` starts the named panels
hidden. A `when` function on a layout node (`when = function(s) ... end`) hides
a panel until it has something to show.

`/help` lists the commands.
