# surfaces

The surface contract: the shared machinery every part of the UI is drawn
through, piece by piece. A **surface** is a named part of the UI — `tool`,
`transcript`, `statusline`, `input`, `approval`, `question`, `picker`,
`autocomplete`, `agents`, `spinner`, `scrollbar` — that owns three things:

- **highlight groups**: `ui.<surface>.<part>[.<state>]`, stacked with `+`
  (`rb.ui.hl`, see [themes.md](themes.md));
- **options**: `rb.opt.ui.<surface>`, declared by the surface's own file
  under `runtime/ui/options/` in the plugin option format — any option may
  hold a function in place of its declared type. A surface with no file has
  no options yet;
- **hooks**: Lua functions that decorate or replace the surface's built-in
  draw, and a full **replacement** that takes the surface over.

The machinery is one wrapper, `rb.ui.hook.call`: it resolves the chain of
hooks for a call, times and catches each one, caches the result, and falls
back to the built-in draw when a hook fails. The shipped surfaces move onto
it one ticket at a time (`autocomplete`, `input`, `question`, `statusline`
and `tool` are on it), and each move lands its section below. This file is
the contract's home: a change to a surface's vm, options or hooks is a
version bump with a line here.

## Defining and using a surface

```lua
rb.ui.surface.define("demo", {
  version = 1,                    -- hooks declare the version they target
  groups = { "part" },            -- ui.demo.<part>[…]
  option = { prefix = "P" },      -- declared defaults (no file backs demo)
  hooks = {
    card = { class = "card", keys = { "shell", "grep" } },
    row = "row",
  },
  replace = true,                 -- rb.ui.replace may take it over
})
```

A hook is registered with `rb.ui.hook.set` and runs before lower-rank hooks
and the built-in:

```lua
rb.ui.hook.set("demo.card", function(vm, ctx)
  local node = ctx.default()      -- the rest of the chain, built-in last
  node.text = ctx.opts.prefix .. node.text
  return node                     -- nil falls through, false draws nothing
end, { key = "shell" })           -- or version = 1 to pin the vm version
```

`ctx` holds `width`, `key`, `hook` (the hook's own name, `demo.card`), `opts`
(the surface's options, functions evaluated) and `default`. A hook returns a
node, lines, `nil` (fall through) or `false` (draw nothing). Ranks are the
claim ranks: a plugin's hook beats the host's, the user's beats a plugin's;
among equals, a specific key beats `*`, then load order.

**The vm must be a plain table.** The wrapper hashes a vm by walking its
fields, and the hash is the cache key: a table with a metatable (a proxy) is
never cached and draws on every call, and a vm no hash can stand for is drawn
uncached too — never an error. A vm that changes behind the wrapper's back
(a table it mutates elsewhere) does not redraw: give it an `id` and a `_rev`
field instead (the revision bumped on every change), and `id` + `_rev` stand
for the whole vm. The revision is unique per vm id — two different vms at
`_rev = 1` are two draws — and a `_rev` without an `id` stands for nothing,
so the full walk runs.

**Hooks must be pure in `vm`, `opts` and `width`.** Those three (with the
name, key and generations) are the whole cache key, so a hook that reads
anything else — a global, the clock, another surface's state — serves a stale
node when they move. `ctx.default` is memoized: calling it twice runs the
chain below once.

## The wrapper

Every hook call goes through `rb.ui.hook.call(name, key, vm, builtin,
width)`, which:

- **fast-paths** a surface with no hooks and no replacement straight to the
  built-in — no chain, no cache, no accounting;
- **caches** on `(name, key, vm hash, width, hl generation, option
  generation, hook generation)` — nothing that changed between calls enters
  a cached result. Each hook name holds its own bounded cache (1024 nodes,
  least-recently-used out), so one hook's churn never evicts another's. A
  cached node is handed out as a deep copy: decorating it changes no other
  caller, and a node too deep or too large to copy is never cached — it
  draws as it is;
- **times** each hook against the soft budgets `rb.opt.ui.hooks
  .budget_row_ms` (1) and `budget_card_ms` (8), charged for its own time
  only — not the time of what it calls through `ctx.default`: three
  over-budget calls within 10 s produce one warning per hook per session
  (kept across a re-set), in the messages layer — slowness never disables
  anything; the hard deadline is the host's wall-clock budget;
- **catches** errors by drawing what stands below the failure uncached, so
  the next change retries the hook; only the frame that raised is blamed and
  counted, and three errors in a row disable it until a reload or a re-set.
  Each distinct error shape is reported once — digit and hex runs collapse,
  so `row 1` and `row 2` are one report — at most five per callable, then
  one closing line, as `E: hook <hook>: <msg>. Built-in shown.`; a failing
  **built-in** draws `nil`, is reported under the surface's name, and never
  disables anything — it runs under the wall-clock ceiling of its hook's
  class too, so a shipped built-in that loops is stopped, not endured;
- **tags** the node it drew with `src` (the hook's identity), for a later
  `/inspect`.

Registration errors (`rb.ui.hook.set` naming an unknown hook — with a
nearest-name suggestion —, a key the surface did not declare, or a stale
`version`) are load errors at the call site.

A function option runs through the same wrapper: `rb.ui.surface.opt("spinner",
"interval_ms", vm)` evaluates `rb.opt.ui.spinner.interval_ms` with the
file's default as the built-in, so a failing option function falls back
rather than erroring the draw. A surface a file does not back (a demo
surface, in tests) keeps the defaults its definition's `option` table
declares, and nothing can patch them.

## Replacing a surface

`rb.ui.replace(id, { show = function(vm, ctx) ... end })` draws the whole
surface when the definition allows it, ahead of every hook; a failing
replacement falls back to what it replaced, with its error reported under
the surface's name. A replacement that answers nothing hands the surface
back the same way. Replacements stack by the rank of the owner that
installed them — the user's above a plugin's, a plugin's above the shipped
one at the host rank — and one entry per owner: a second install displaces
the first's. A replacement can delegate through `ctx.default()`, which runs
the next entry of the stack, down to the hooks and the built-in.
`rb.ui.restore(id)` takes the topmost entry off the stack that its caller
may remove — one at or below the caller's own rank: a plugin cannot tear
out the user's replacement, the user can tear out a plugin's. The host is
never refused, and each restore walks the stack down one entry.
`rb.ui.surface.get(id).replacement` is the topmost replacement's owner
name; `replacement_fns` is a table of its `owner`, `show`, `update` and
`hide`.

## Inspection

`/inspect` puts a crosshair on screen — the nav cursor, at the center to
start. `hjkl`, the arrow keys and the mouse move it; **Enter** opens a
float for the cell under it; **Esc** closes the float, and a second Esc
(or `q`, or Ctrl-C) leaves the inspection. While it runs the
inspection owns the keyboard and the mouse — except that the native safety
UI wins: an approval batch or a question card keeps its keys and draws
over the float.

While an inspection runs, the painter records what it paints: a grid of
`(src, style)` per cell — the group name of every paint that went through
the node painter or a window's chrome, and the `src` tag the hook wrapper
sets on what a hook drew. Normal frames pay nothing: the grid exists only
while `/inspect` runs (a test pins that an ordinary frame builds none), and
the overlay itself paints after the recording ends, so it never shows up
under its own crosshair.

The float reports the cell, topmost paint first:

- **where it is**: the window on the cell (`window <id>`), else the panel
  (`panel <id>`), else the runtime's own chrome;
- **the paint stack**: each paint in order, topmost first — the hook that
  drew it (`demo.card[shell] (plugin:demo)`, the identity the wrapper tags
  `src` with) or `the runtime` for a paint no hook claims;
- **the hook's facts**: the surface and its vm version (`demo v2`), the
  option path (`rb.opt.ui.demo`), the owner, the replacement that took the
  surface over if any, and the entry's stats — calls, slowest call,
  over-budget count, disabled or a set last error;
- **the style stack**: each group of the style (a `+` stack splits into
  parts), with the layer that defined it (`user`, `theme`, `default`), the
  link chain that resolved it (`a -> b -> c`), and the spec that won
  (`fg #ff8800  bold`) — what `rb.ui.hl.inspect` reports, per group.

A cell nothing named says so: `no named paint here (native paint or
background)`. A paint that bypasses the node painter and the window chrome
records no style, and a failed hook claims no paint either — the wrapper
draws what stood below the failure, so the float attributes the paint to
what actually drew it, and the error itself shows in the notices.

Limits: a hook's answer is attributed only where it becomes a node. A
`tool.header` line, `tool.result` rows, a node table and an autocomplete
replacement's popup carry their hook's tag. `tool.summary` (a string, folded
into the header's text) and `input.decorate` (a field table whose strings
become the card's title, footer and prompt) have no node of their own to
tag, so their paint is reported as the card's hook or the runtime.

`/inspect surfaces` is the other half: a window that lists every surface
the machinery holds — for each, its version and owner, its groups, the
option defaults with their path (`rb.opt.ui.<id>`; a default the user
changed shows `default -> effective`, and a table prints on one line like
`rb.inspect`), each declared hook
with its class and keys and the stats of every registered entry, whether a
replacement took it over (and whose), and the file it came from. `j`/`k`
scroll, `gg`/`G` jump. The rows come from
`require("rb.ui.inspect").rows()`, so a panel or a test can read the same
listing.

## The surfaces

Each section below is the surface's contract: its vm, its highlight groups,
its options and its hooks. A section is a stub until the surface's own
ticket moves it onto this machinery; the ids exist already, so
`rb.opt.ui.<id>` and `rb.ui.surface.define("<id>", …)` are reserved for
them.

### tool

The tool-call cards of the transcript: a call's header, the preview or diff
of what it will do, and the output it produced. `U renderers/tools/` is the
driver — `init.lua` (the vm, the built-ins, the generic card), `diff.lua`
(the diff rows) and one file per tool family (`shell`, `files`, `search`,
`web`, `agents`, `structured`) with the family's built-in summaries,
headers and result rows.

**Groups** (`hl/tool.lua`, each a default link to a generic): `glyph.pending`,
`glyph.streaming`, `glyph.ok`, `glyph.err`, `label`, `summary`, `connector`,
`output`, `output.err`, `hint`, `notice`, `auto`, `prompt`, `cmd`, `job.id`,
`job.live` (the job card's id, and its clock until the frame fills it). Diff
rows keep the `diff.*` groups, with `ui.tool.diff.gutter` (the split's
divider) and `ui.tool.diff.lineno` (the number columns) beside them.

**Options** (`rb.opt.ui.tool`, `options/tool.json`): `connector`,
`connector_pad`, `indent`, `shell_prompt`, `collapsed_lines`,
`streaming_text`, `glyphs = { pending, streaming, ok, err }`, `text =
{ auto_approval, no_output, expand, collapse }`, `tools = { [<name>] = {
label, glyph, fold = "auto"|"open"|"closed", collapsed_lines, hide } }` —
a tool's `label` beats `rb.ui.tool_label`, `hide` draws no card and no
result of its own — and `diff = { layout, split_min_width, line_numbers,
gutter, indent, max_rows }`: `layout = "unified"` draws one gutter with
the row's number beside its sign; `layout = "split"` draws old and new
side by side once the card is at least `split_min_width` wide, and
unified below it. `line_numbers` turns the number columns on and off,
`gutter = "sign"|"bar"|"none"` the marker column, and `max_rows` caps the
rows with one line for what was left out. The approval card's edit
preview draws with the same options.

**Hooks**, all of the row class, key = the tool name or `*`:

- `tool.call` — the whole card, call and result together. `false` draws
  nothing, and no result card; a card a hook drew owns the call's result.
- `tool.header` — the header's spans.
- `tool.summary` — the input summary, a string.
- `tool.result` — the rows under the connector of a result.

Every hook gets one vm, a plain table:

- `id`, `tool`, `label` — the call's id, the tool's name, its label;
- `status` — `streaming`, `pending`, `ok`, `err`, `cancelled`;
- `input` — the call's arguments, a table (nil while they stream);
- `summary` — the `tool.summary` chain's answer (nil inside that chain
  itself: a decorating hook asks through `ctx.default`);
- `preview` — the tool's preview payload (an edit's diff);
- `result` — nil, or `{ text, is_error, lines, truncated, images, diff,
  display, modified_by }`;
- `diff` — nil, or the file list the diff module draws: `{ path, added,
  removed, hunks = { { header, rows = { { tag, old, new, text } } } } }`;
- `fold` — `{ foldable, open }`, pinned by `tools.<name>.fold`;
- `grouped` — nil, `"agent_call"`, `"launch"` or `"exploration"`;
- `launched` — a launch group's child: true once the group confirmed the
  start, false once it answered another way, nil while starting;
- `reviewing` — the auto reviewer is judging the call;
- `auto_approval` — nil, or `{ reviewer, sentence }`;
- `elapsed_ms` — nil (reserved);
- `v`, `_rev` — the vm's version and revision; with `id`, `_rev` is what
  the cache stands on, so a hook sees a fresh vm whenever any field moves.

`rb.ui.renderer.replace("content.tool_use" | "content.tool_result")` still
takes the renderers over, and a replacement runs as the first frame of
`tool.call`. A `tool.call` hook under the tool's name (or `*`) owns a
result whose call is not in view: the orphan draws no card of its own.

The four compact tools (`shell`, `read_file`, `grep`, `glob`) fold their
result into the call's card through `tool.result`; every other tool draws
the call and the result as two cards. The structured built-ins draw a
readable preview and expose the full result when the user opens its fold.
List previews honor `collapsed_lines` and its per-tool override. The
original output is available as `vm.result.text` in every fold state.
Launch-grouped children run the hooks too — their vm says
`grouped = "launch"`, and a hook that does not want them returns nil.
Harness notices (a daemon reload, a guidance pause) are not tool cards
at all: no hook sees them.

### transcript

The message list: the role chrome around every message. The vm a hook or a
function option sees is one message's, a plain table:

| field | |
|---|---|
| `v` | 1 |
| `role` | the message's role, lowercased (`user`, `assistant`, `system`, …) |
| `message_id` | the message's id; `nil` for the streaming tail |
| `index` | 1-based message index; the tail counts one past the end |
| `agent` | the child agent's alias, when the message starts one |
| `model` | the child agent's model, else the session's current |
| `created_at` | the message's timestamp |
| `streaming` | `true` for the tail the turn is still writing |
| `turn` | the booked turn count; `nil` before the first books |

**Groups** (`ui.transcript.` prefix): `user`, `user.prefix`, `user.band`,
`assistant`, `assistant.prefix`, `assistant.band`, `system`, `glyph`,
`thinking`, `thinking.label`, `gutter.cursor`, `cursor.line`, `queued` (and
the scrollbar's own `scrollbar`, `scrollbar.thumb`, and the `jump_hint`
pill). Defaults link them into
the theme (`runtime/ui/lua/rb/ui/hl/transcript.lua`).

**Options** (`rb.opt.ui.transcript`, declared in
`runtime/ui/options/transcript.json`; only top-level keys evaluate when a
function holds them):

- `roles.user` / `roles.assistant` — `prefix` (first line, `"❯ "` / `"● "`),
  `continuation` (wrapped lines, `"  "`), `padding_top`, `padding_bottom`
  (0–16 blank band rows), `band` (a background across the row; user `true`,
  assistant `false` by default).
- `roles.thinking` — the thinking card's words: `label` (the open card's
  title), `folded` (the closed line's label, `"Thinking"`; a `%d` in it is
  the line count), `open_glyph`, `closed_glyph`, `prefix` (the card's row
  prefix), and `collapsed` (`true` by default: thinking blocks start as one
  line, the label and the start of the latest thinking text cut to the
  width, which a streaming block updates as it arrives; `false` starts
  them open). A block's own fold, `za` and the rest in navigation mode,
  wins over the default until the next `<C-o>`. `<C-o>`
  (`transcript.thinking_toggle`, bound in insert and normal mode) flips
  every thinking block between the line and the full text, in place: no mode
  or focus change, and the flip holds for thinking that streams in later.
- `gutter` — the navigation gutter's glyphs: `cursor` (`"▌"`) and `blank`
  (`" "`), one cell each.
- `spacing` — `between_messages` (0–8 blank rows, 1 by default).
- `scrollbar` — the transcript's own scrollbar (already shipped).
- `jump_hint` — `enabled` and `text` of the pill shown while the transcript is
  scrolled away from the bottom (see `ui.md`, "Following live output").

**Hook** `transcript.role`, class `row`, keys `user`, `assistant`,
`thinking`: the decoration of one role. The built-in answers from the
options; a hook may return any subset of
`{ prefix = spans, continuation = spans, band = group|true|nil,
padding_top, padding_bottom }` — a plain string becomes one span under the
role's prefix group, `band = true` means the role's own band group. The
panel clips what does not fit the width and hands the `content.*` renderers
the width that is left. A message's decoration is resolved once and baked
into its cached rows; the streaming tail takes it once per frame. The
gutter and the spacing are options only. `panel.register("transcript")`
stays for geometry; the surface's `replace = true` allows
`rb.ui.replace("transcript", …)` to take the whole list over.

### statusline

The status line: three groups of segments (left, center, right) composed in
Rust from the segment registry (`rb.ui.statusline`). Version 1.

**The vm** (`state.v = 1`) is the frame's state — the same table a panel's
`ctx.state` holds, the converted session snapshot (`session`, `transcript`,
`daemon`, `provider`, `model`, `runs`, `permission`, `teams`, `pipelines`,
`usage`, `working_dir`, …). Beside the snapshot, the Rust runtime patches
these fields in per frame, so hooks and option functions may read them:

| field | what it holds |
| --- | --- |
| `state.ui.mode` | the input mode: `normal`, `insert`, `visual`, `search`, `codeblock`, `approval` or `picker` |
| `state.ui.nav` | transcript navigation: `active`, `index`, `count` |
| `state.ui.search` | the live search: `query`, `input`, `match_count`, `current` |
| `state.ui.spinner` | the spinner's current frame |
| `state.transcript.scroll_pct` | how far up the transcript is scrolled, `nil` at the live bottom |
| `state.diagnostics` | the config diagnostics |

The state table carries `id = "state"` and a `_rev` the runtime bumps on
every change, so the wrapper's caches follow it instead of walking the
transcript. A hook must not write into the state: the table is shared by
every panel of the frame, and a write leaks into later frames.

**Groups**: `ui.statusline.bg` (the line's base), `ui.statusline.mode.<mode>`
(the mode chip), `ui.statusline.perm.<mode>` (the permission mode: `plan`,
`regular`, `auto`, `dangerous`), `ui.statusline.sep` (the text separator),
`ui.statusline.git.<part>` (the parts of the `git` segment, see
[ui.md](ui.md#the-git-segment)), and `ui.statusline.seg.<id>` — the base of one segment, stacked under its own
spans. `seg.<id>` has no default: it resolves to nothing until a theme
defines it.

**Options** (`rb.opt.ui.statusline`, `runtime/ui/options/statusline.json`;
every value may be a function, evaluated through
`rb.ui.surface.opt("statusline", key, state)`):

- `id` — the composition to draw (`rb.ui.statusline.register`);
- `left`, `center`, `right` — each group's segment ids; a narrow line drops
  the right group's first segments, then the center group, then the left
  group's last;
- `separator` — the text between two segments of one group
  (`ui.statusline.sep`);
- `separators.left` / `separators.right` — powerline glyphs between
  segments: painted `fg` = the previous segment's background and `bg` = the
  next one's in Rust's compose, replacing the text separator on that side
  (an empty value counts as unset, so that side keeps the text separator);
- `padding` — blank cells at each edge of the line; `0` puts powerline
  blocks flush with the edges;
- `segments.<id>` — per-segment overrides: `style` (replaces the render's
  style), `prefix` / `suffix` (text in the segment's style), `hide` (drop it
  from every composition, before anything runs) and `min_width` (fewest
  cells it takes, so its neighbours stay still while its text changes);
- `mode.text` — the mode chip's words by mode (a mode with no entry falls
  back to `" " .. mode:upper() .. " "`), and `mode.show_insert` — the chip
  is hidden while typing by default.

**Hooks**: one, `statusline.segment`, class `row`, keyed by segment id. The
built-in is the segment's `render` (a `rb.ui.statusline.segment`
registration); the vm is the state, and `ctx.width` the line's width. A
hook that returns `nil` falls through to the render; `false` hides the
segment; a node replaces it. `ctx.default()` returns the built-in's node. A
segment drawn in parts (`context`, `limits`) carries `spans` beside `text`;
a hook that sets a `text` other than the parts' sum has edited the node, so
the text stands and the parts go. Worked examples, for changing, adding and
hiding one segment, are in [ui.md](ui.md#customizing-the-status-line).
Registering a segment under an id a runtime component registered also works
(the user's file ranks higher), but changes of an existing segment belong in
this hook.

**Replacement**: not through `rb.ui.replace` — register a panel instead,
`rb.ui.panel.register("statusline", { render = function(ctx) ... end })`.

**Segments** are registered with `rb.ui.statusline.segment(id, spec)` and
composed into groups with `rb.ui.statusline.register` / `patch` / `insert`
(`rb.ui.statusline.render` composes them). A
segment's render returns `{ text, style, spans?, icon?, forms?, outlasts? }` or `nil`
when it has nothing to say. `forms` lists smaller renderings of the segment,
each smaller than the one before. When the line is too narrow, the last
segment of the left group takes them in turn before the line drops it. `outlasts`
lists ids of segments before it in its group that the line drops first. The
`git` segment uses both.

**What the line holds.** Steady state only. The `status` segment says
`paused` (a card waits), `reviewing` (the auto reviewer judges a batch),
`agents: N` (children run) and the standing daemon states `cancelling…`,
`interrupting…`, `running /command`, `compacting…` and `Press Ctrl-C again`.
It does not narrate the model's own work, and `state.daemon.status`, the last
event the client saw (`tool ran: x`, `renamed: y`), never reaches the line:
the transcript and the notice layer show events. `team_status` (`teams: N`)
and `pipeline_status` (`pipes: N`) use the dim body color.

### input

The input box at the bottom of the screen: its border, its prompt glyph, its
text rows and the hints its state carries. Version 1.

**State.** The box is always in exactly one state, the first that holds:

| state | when |
|---|---|
| `dictation` | dictation records or transcribes |
| `search` | the transcript search is open |
| `observe` | a child's view is open: the input talks to the child |
| `queued` | a turn runs and messages wait behind it |
| `busy` | a turn runs |
| `idle` | nothing runs |

`plan` is not a state but a flag on top of any of them (the session's
permission mode is `plan`): a busy plan-mode box draws
`ui.input.border+ui.input.border.busy+ui.input.border.plan`.

**Groups**: `border`, `prompt`, `text`, `placeholder`, `cursor`, `title`,
`footer`. `border` and `prompt` carry a variant per state (`idle`, `busy`,
`queued`, `search`, `dictation`, `observe`) and a `plan` one, stacked on the
base (`ui.input.border+ui.input.border.<state>[+ui.input.border.plan]`,
likewise `prompt`). The busy, queued, search and dictation variants link the
focus border. The observe border uses the accent color and its prompt links `agents.alias`. Idle and plan link the base.
`title` is the border's corner title, `footer` its footer row.

**Cursor.** The box paints its cursor cell in `cursor` and places the
terminal cursor there, except while an approval or a question card holds
the keys (`ctx.card_has_keys`): the box then shows neither, and the card
places the terminal cursor on the caret of a field being typed, if any.

**Options** are `rb.opt.ui.input`, declared by
`runtime/ui/options/input.json` (the authority, with per-key docs): `border`,
`prompt`, `footer_hints`, `footer_style`, `frame`, `padding`, `placeholder`,
`states` and `cursor`. `states` holds one entry per state (and `plan`),
merged over the base options in that order — the state's entry first, then
`plan`'s — and each entry may set `border`, `prompt`, `title`, `footer` and
`placeholder`. A `title` or `footer` an entry sets replaces the built-in's
dynamic one (the dictation phase, the child's alias, the row counter). The
merged options are pure: the base `border` or `padding` reaches every state,
and `footer_hints = false` leaves no footer row, so no footer draws at all —
a hook's included. `cursor` is the terminal cursor's shape, like `guicursor`:
`insert`, `normal`, `search` and `picker` shapes (`block`, `bar`,
`underline`) and `blink`. The runtime sends the shape when the mode or the
focus changes it, not per frame; a plugin never pushes it.

**Hook** `input.decorate`, class `card`, keyed by the state. It runs when the
state of the box changes, not when the buffer does — the vm leaves out the
text on purpose, and the wrap stays native (`rb.ui.input.layout`). It may
return `{ title?, footer?, prompt?, border_style? }`; a field it leaves out
keeps the built-in's, `false` on one field clears it, and `false` for the
whole return draws nothing. The vm:

| field | |
|---|---|
| `v` | `1`, the vm version |
| `state` | the state word |
| `plan` | whether the session is in plan mode |
| `mode` | the input mode (`insert`, `normal`, `search`) |
| `empty` | whether the buffer is empty |
| `queued_count` | messages waiting behind the turn |
| `permission_mode` | the session's permission mode, or nil |
| `overflow` | true when rows hide above or below (absent otherwise) |
| `rows_total` | rows in the whole buffer, on overflow |
| `cursor_row` | the cursor's row among them, on overflow |
| `observe` | `{ alias, ended }` in the observe state, else nil |
| `dictation` | `{ phase, error, spinner }` while dictation runs, else nil |

`ctx.opts` is the merged options of the state (the file's defaults where
nothing is set); option functions see the vm without the overflow fields,
which depend on the options themselves.

**Replacement** stays `rb.ui.panel.register("input", { render = … })`, the
panel registration that predates this contract; `rb.ui.replace` refuses the
input surface. A replaced panel draws the whole box itself and calls no
`input.decorate` hook.

### approval

The card where a call asks the user to let it run: a shell command, a file
edit, a plan, a batch of them. Version 1, `replace = true`. Rust keeps the
vm, the answer check, the keys and a minimal fallback card; the card itself
is drawn in Lua (`rb.ui.cards.approval`) and answers every key the native
card has.

- **vm** (built in Rust, one card): `v`, `id`, `session_id`,
  `batch = { index, count }`, `requester`, `tool`, `verb`, `target`, `args`,
  `cwd`, `inside_workspace`, `reason`, `auto_review`, `mode`, `plan_gate` (the border
  warns), `preview` (`nil` or `{ kind = "diff"|"text", path, text }`),
  `transcript_preview`, `choices` (`{ label, description }` list),
  `editable`, `edited`, `expanded`, `served`, and `grant`
  (`nil` or `{ scope, breadth, breadths, words }`, where `words` is what `a`
  grants, built by the function that builds the decision). For a call the
  card has no body of its own for, `arg_text` lists each top-level argument
  as `{ name, json }`, the JSON text with its `null`s (`args` reaches Lua
  with `null` as nil).
- **what the card shows**: all of what the user approves. Every body row
  wraps to the card: a diff line wider than the card continues on the rows
  below it (a row that continues a line begins with `↪` where a new line
  has its sign), a shell command is broken by cells with its whitespace
  kept, a carriage return shows as `␍`, and a Unicode bidirectional control
  (U+202A-202E, U+2066-2069) in a command, path or argument shows as
  `‹U+202E›` (`rb.ui.visible`), on the question card too. Folded, an argument is cut to
  72 cells with a `…`; expanded (`d`), every character shows, the diff
  has no row cap, and the card scrolls (`j`/`k`) with `rows a-b of n` on
  its top edge. `d` then folds the card again. The reason row shows the
  reason up to its first full stop. A call the auto reviewer saw carries
  `auto_review` in the vm (`outcome`, `cause`, `cause_text`,
  `explanation`, `attempts`, `permission_reason`, `provider`, `model`,
  `elapsed_ms`), and the card draws it from those fields alone as an inset
  under the command: a bar in the outcome's tone on every row over a tint
  of it, `Auto review` with the outcome as a pill and the time on the
  right (`<1s`, `3s`, `1m 12s`; none for a skipped call), the reviewer's
  sentence (or `N attempts failed: …` when every attempt failed, or the
  cause), a `policy` note with the permission policy's own reason, and
  `<model> · <provider>` dimmed, with a tinted row above the body and
  below the footer. A skipped call, which no review saw, has the policy's
  reason for its body and a `review` note saying why no review ran.
  Folded, the body keeps three rows and the note two, with `…` at a cut;
  `d` shows it all. A narrow card drops the time, then the provider,
  before it cuts the model, and cuts the header whole when even the pill
  does not fit. `reason` carries the same as text for logs and other clients,
  and the card never parses it.
- **diff preview**: an edit's or a write's preview draws through the tool
  surface's diff renderer, under `rb.opt.ui.tool.diff`, but always unified
  on this card: the split layout shows each side at half width, and the
  card is where the user approves the text. Folded, the rows past the
  card's `diff_rows` are not parsed at all; the card says how many were
  left out, and `d` shows them all.
- **groups**: `border`, `border.warn`, `title`, `title.right`, `reason`,
  `more`, `where`, `where.outside`, `body`, `command`, `path`, `summary`,
  `always`, `key`, `key.desc`, `menu.selected`, `menu.number`,
  `menu.choice`, each a default link to a generic group.
- **options** (`rb.opt.ui.approval`): `layout`, `compact`, `labels`,
  `border`, `order` (the sections, from `where`, `body`, `reason`,
  `always`, `choices`), `folded_rows` and `diff_rows` (the rows a folded
  card shows), and `text` (the card's sentences). Any may be a function.
- **hooks**: `approval.render` (class `card`, key the tool name or `*`)
  returns the card node; `ctx.default()` is the shipped card. A hook that
  raises leaves the shipped card up. A card module that answers no card
  (or raises) is reported, and after three failures in a row the build
  draws Rust's minimal card instead: the call, `y`, `n` and Esc. The keys
  are Rust's either way.
- **cursor**: while the card holds the keys the terminal cursor leaves
  the input. A span with `caret = true` (the shipped card's `▏` while the
  words of `t` are typed) takes it on its first cell; a card with no
  such span shows no cursor.
- **replacement**: `rb.ui.replace("approval", { show = fn(vm, card),
  update = fn(vm, card), hide = fn(card) })`. `card.answer(decision)`
  sends one answer (`kind` is `once`, `session`, `always`, `deny`,
  `comment` or `choice`, with `scope`, `breadth`, `reason`, `comment`,
  `index`, `feedback` or `args` where the kind takes them), `card.close()`
  hands this one card back to the native card, `card.id` names it and
  `card.win` is the rect the native card would take. While a
  replacement holds the card Rust draws nothing and the `approval` keymap
  mode is off. A window opened with `card = true` gets no key until the
  quiet gap after the card arrived has passed; `answer()` from code is not
  gated.
- **calls**: `rb.ui.approval.view()`, `.answer(id, decision)` (`true`, or
  `nil, err` for an id the daemon does not hold, a breadth not offered, an
  index out of range), `.edit`, `.expand`, `.cycle_grant`.
- **denials**: `deny` with a `reason` hands the model those words as the
  call's result and the turn goes on, so the agent adapts without another
  message from the user. `deny` with no `reason` ends the turn. In a batch
  of several calls a denial with a `reason` still runs none of them: the
  other calls are told another call was not approved, and the model reads
  every result in its next request.

### question

The questions the daemon waits on the user for. Every kind draws in Lua:
`rb.ui.cards.question` for `trust`, `grant`, `plugin` and `elicitation`,
`rb.ui.cards.ask` for `model` (the daemon's `ask` tool), on the same
surface. Rust builds the vm, drives the module (`render`, `key`, `hide`),
checks each answer (`rb.ui.question`) and keeps a minimal card — the
title, numbered options, `Esc` — for when the Lua card cannot draw; the
`model` kind's minimal card names the first item's question.

The vm Rust builds (`rb.ui.question.view()` returns the one in front,
without the card's state):

```lua
{ v = 1, id = "q-1", kind = "trust",          -- or grant, plugin,
  title = "Trust the workspace?",              -- elicitation, model
  body = "markdown", source = "git", url = nil, default = "skip",
  options = { { id = "trust", label = "Trust and load it", submits = false } },
  fields = { { name = "name", title = "Repository", type = "string",
               required = true, default = nil,
               values = {}, labels = {}, min = nil, max = nil } },
  items = { { header = "Auth", type = "select",  -- or multi, confirm, text;
              question = "markdown", allow_other = true, multiline = nil,
              options = { { label = "OAuth", description = "…",
                            preview = "markdown" } } } },
}
```

The `model` kind's items are the ask's questions, one per tab. The ask
card keeps the same shape of state as the form card — per question id,
dressed on the vm as `ui` and counted by `_rev` — with a tab per item
(`tab`, the last one the review tab when there is more than one item), the
rows in focus (`selected`), the checked rows of a `multi` (`checked`), what
a `text` item holds and a `confirm` answered (`values`), the `Other` row's
input (`other_text`), the notes (`note`), the reasons (`errors`), the
scroll of the question and of the preview. An item is answered when its
answer follows from that state; the card validates through one builder,
one entry per item in order, and sends `{ choice, values = { answers =
[{ answer, other?, note? } …] } }` — `answer` a label, a list of labels,
a boolean or text. Tab and Shift-Tab move the tabs, the arrows and `j`/`k`
the rows, a digit picks a numbered row, `Space` accepts, toggles or flips,
`Enter` accepts an item and moves on (from the last item, or the review
tab, it submits), `y`/`n` answer a confirm, `n` adds a note where one
goes, `Esc` declines. The option's preview — or its description — draws
beside the list when the screen has room and below it otherwise, capped
and scrolled.

The card's own state — which row is in focus, what the form holds, the
scroll — belongs to whoever draws it. The shipped card keeps it per
question id and dresses the vm with `ui` (`selected`, `values`, `errors`,
`refusal`, `answered`, `scroll`) and a `_rev` that counts every change, so
the hook cache never replays a stale card. A replacement draws its own
card and hears the changes: `show(vm, ctx)` through the chain, `update`
when a key or a fact moved, `hide(id)` when the question closed
(`rb.ui.surface.get("question").replacement_fns` reads the installed functions).
`show` is the first frame of every hook of the surface, so it also stands
in front of each `question.option` row, with the option as the vm and the
shipped row as `ctx.default()`.

While a question is up the terminal cursor leaves the input. A span with
`caret = true` in a `line` of the card takes it on its first cell: the
shipped cards mark the `▏` of the field, the Other text or the note being
typed (`kit.caret(style)` in the ask card). A card with no such span shows
no cursor.

Hooks (version 1):

- `question.render` (class `card`, keyed by the question's `kind` or `*`):
  the whole card. The built-in draws the kind on the top edge, the title
  and who asks, the body as markdown (the one part that scrolls), the
  form's fields, the option rows through their hook, the errors, and the
  hints on the bottom edge.
- `question.option` (class `row`, keyed by the option's `id` or `*`): one
  option row. The vm is small: `{ v, kind, id, label, submits, number,
  selected, recommended }` — `recommended` marks the default answer. An
  ask's options have no ids, so the ask card keys this hook by the item's
  type (`select`, `multi`) instead, and the vm says which item and row it
  is: `{ v, kind, item, type, label, description, preview, number,
  selected, checked?, recommended?, other?, text?, editing? }`.

The options (`rb.opt.ui.question`, `runtime/ui/options/question.json`):
`border`, `width.min`, `width.max`, `width.ratio`, `height.min`,
`height.ratio`, `padding.x`, `padding.y`, `spacing`, `input.min_rows`,
`input.max_rows`, `tabs.show_done`, the `glyphs` (`radio_on`, `radio_off`,
`check_on`, `check_off`, `switch_on`, `switch_off`, `recommended`), the
`text` (`other`, `note`, `decline`, `submit`) and the `preview` (`side`,
`min_width`, `max_rows`). The form card reads `border`, `width`,
`glyphs.check_on`, `glyphs.check_off`, `glyphs.recommended`, `text.submit`
and `text.decline`; the ask card reads them all.

The ask card's size: its width is `width.ratio` percent of the screen (90),
held between `width.min` (50) and `width.max` (110) and never past the screen
less two cells. Its height is its content's, raised to a floor of
`height.ratio` percent of the screen (50) and at least `height.min` rows
(12), and never past the screen, so a short question still opens a roomy
card. `padding.x` (2) and `padding.y` (1) set the blank room between the
border and the content, and `spacing` (1) the blank rows between the header,
the tabs, the question, the options and the note.

The ask card's inputs wrap as the main input box does
(`rb.ui.text.wrap_input`, which `input_layout::wrap` serves): a `text`
item's answer sits in a bordered box that starts `input.min_rows` rows tall
(3) and grows with the text to `input.max_rows` (8); the Other row's text
wraps under its label and the note wraps under its own, to the same cap. The
cursor is a glyph at the end of the text, wrapped with it, so it always
lands on a row that shows. Past the cap an input that holds the keys scrolls
to its last rows, one that does not shows its first rows and ends in `…`.
The review tab wraps a long answer under its header.

The groups (`rb.ui.hl.question`, one per part of the card): `border`,
`title`, `source`, `body`, `option`, `option.selected`, `option.number`,
`option.recommended`, `field.label`, `field.value`, `field.error`,
`switch.on`, `switch.off`, `tab`, `tab.active`, `tab.done`, `preview`,
`other`, `note`, `footer`.

### picker

The floating pickers: the shared list every `rb.ui.picker.open` draws —
the native box and a kit window's `picker_list` alike — and the three
built-in pickers (`/model`, `/providers`, `/sessions`), each a
surface of its own: `picker.model`, `picker.provider`,
`picker.session`, with one `open` hook and `replace = true`, so a plugin
can stand in for what a command opens, the way a telescope builtin does.

The shared machinery is one surface, `picker`, version 1:

- **vm**: one item's table — `label`, `detail`, `icon`, `hint`, `section`,
  `style`, `value`, and `columns` (below) — as the `picker.row` hook
  receives it. The hook covers the lists of `rb.ui.picker.open` (a Lua
  picker's items, the built-in pickers' included). It runs once per item,
  where the
  items load: a query picker's answers are kept by item (label and value)
  and asked again only when the hooks change, so typing never runs it.
  One load may spend 250 ms in the hook all told; past that the rows left
  draw their built-in columns and a warning toast says so. Filtering and
  the window stay native.
- **groups**: `border`, `title`, `query` (the query row), `prompt` (the
  query's prefix and its box), `item`, `item.selected`, `match` (the
  characters the query matched), `dim` (hints, details), `section`,
  `hint` (the footer's descriptions; its keys draw in `ui.key`),
  `current` (the entry that is the session's own — the model in use, the
  registered provider, the open session), `status` and `status.err` (the
  line under the session picker's list: what a key did, or why the list is
  empty; they link to `ui.picker.dim` and `ui.err`), `scrollbar` and
  `scrollbar.thumb`. A column with
  no style of its own draws in `ui.picker.col.<name>` when the theme
  defines the group for its name in `columns`, else in its row's style.
- **options** (`rb.opt.ui.picker`): `titles` (a map of built-in id to box
  title), `hints` (a map of built-in id to whether the footer draws),
  `prompt` (the query prefix, default `"› "`), `prompts` (the same per
  picker id, over the shared one), `scrollbar` (whether a
  list that overflows draws a bar, default true), `columns` (a map of
  picker id to its column names, by position; the shipped openers build
  their cells from it) and `preset` (a map of picker id to a
  `rb.ui.kit.pick` preset). Any of them may be a function, as everywhere
  under `rb.opt.ui`: it is evaluated through `rb.ui.surface.opt` once as a
  picker opens (never per frame or keystroke), with `{ id = <picker id> }`
  as its vm, and answers for that picker (a title string, a boolean, a
  list of column names) or returns the same map the option takes. One that
  raises falls back to the default, reported by the hook wrapper; one that
  answers the wrong type falls back and raises one notice naming the
  option. A `prompt` over eight characters is cut to eight.
- **hooks**: `picker.row` (class `row`, key the picker's id or `*`).

`picker.row` answers a row's columns, a list of at most eight
`{ text, style?, width?, align?, label_from? }` tables (`text` one line,
`style` a highlight group, `width` 1..64 cells, `align`
`left`/`right`/`center`, `label_from` the character of the item's `label`
where the cell's text begins, so the characters the query matched there are
drawn matched; the first cell that shows the whole label needs none):

```lua
rb.ui.hook.set("picker.row", function(vm, ctx)
  -- vm is the item; ctx.key names the picker (its id, or "*").
  return {
    { text = vm.label, width = 40 },
    { text = vm.hint or "", align = "right" },
  }
end, { key = "fruit" }) -- the `id` a `rb.ui.picker.open` call gave
```

Its built-in answer is the item's own `columns` (`rb.ui.picker.open`
accepts the same list per item), so a hook that answers nothing leaves the
row as it is, one that raises falls back to it, and `false` takes the
columns off. A row with no columns draws the plain label, its matched
characters and the right-aligned hint. Declared widths are honored; a
column without one sizes to its text, and the last of those takes what is
left, ellipsized.

`rb.ui.pickers.open(id, opts?)` opens a built-in picker (`model`,
`provider`, `session`): its `open` hook runs with the call's opts table as
the vm. Before the chain runs, the host fills the opts table's absent keys
from the session on screen — `session_id`, `working_dir` — and from the
picker's own context under its id (`model`: `models`, the cached
provider-qualified list; `details`, the catalog's figures of each model by
its qualified id; `current`; `current_provider`; `context_window`, of the
current model). A key the caller passed wins. The chain bottoms out at
the built-in: the shipped opener each of the three registers in
`rb.ui.pickers.shipped` (`runtime/ui/lua/rb/ui/pickers/` — `model.lua`,
`provider.lua` and `session.lua`). It is the built-in under
the hooks, not a replacement. The `provider` context is
`providers` (the cached `ProviderInfo` list) and `current`, the `session`
context `current_session_id`.

`rb.ui.replace("picker.model", function(opts) ... end)` takes one over for
a session: return `true` from the replacement once it opened its own
picker. A replacement that raises, answers nothing or is restored falls
back to the next entry of the stack, then the `picker.<id>.open` hooks,
then the shipped opener. A replacement that returns `false` opens nothing
and ends the chain; `nil` falls through. A failing shipped opener draws
nothing and reports one error notice. Replacements
stack by rank — the user's above a plugin's — and
`rb.ui.restore` takes the caller's own entry off, revealing what ran
before it. `picker.<id>.open` hooks run after the active replacement (and
see its answer through `ctx.default`), whatever opened the picker in the
end, with the shipped opener at the bottom of their chain.

The shipped model picker is the contract's example: every model of every
registered provider as one table, in the order the daemon lists them. The
session's model is marked in the lead (`rb.opt.ui.picker.glyphs.model.current`,
`●`), its name drawn in `ui.picker.current`, and chosen first.

```
 Models
 › ● anthropic  claude-sonnet-5-5   200k  $3/$15   reasoning, vision
     anthropic  claude-haiku-5-5    200k  $1/$5    reasoning, vision
     zai        glm-5               200k  $0.6/$2.2  reasoning
```

Columns come from `rb.opt.ui.picker.columns.model`, default `provider`
(dimmed), `model`, `context`, `cost` (USD per million tokens, input then
output) and `features` (`reasoning`, `vision`). Each cell has the width of
the widest cell of its column and a column empty in every row is dropped, so
a figure the catalog does not state costs no width. The figures come from
the daemon's model catalog: the `ModelList` event carries a `details` map by
qualified id (`context_window`, `input_per_mtok`, `output_per_mtok`,
`reasoning`, `vision`), and the opts table carries the same map. The query
matches the qualified id (`zai/glm`, `son`, `gpt`) and the matched
characters are drawn in both the provider and the model cell. Per-item data
is in the item's `value` (`id`, `provider`, `name`, `current`, `context?`,
`cost_in?`, `cost_out?`, `reasoning`, `vision`), so a `picker.row` hook
keyed `model` reads `vm.value.<field>`. The cells draw in
`ui.picker.col.provider`, `.context`, `.cost` and `.features`, all
linked to `ui.picker.dim`. It opens on the cached list and asks for a fresh
one (`rb.ui.ipc.send("ListModels")`), and the answer's arrival
(`rb.ui.on("server.event", ..., { types = { "ModelList" } })`) rebuilds the
rows in place through `rb.ui.picker.refresh`, keeping the query and
following the highlighted item's value; an empty list closes the picker
with a hint at `/providers`. Enter sends
`rb.ui.ipc.send("SetModel", { session_id = ..., model = <provider/name> })`.

`/model provider/model` in the input box completes inline: the popup lists
`provider/model` of every registered provider, fuzzy matched over the whole
id, the session's model marked `● current`, then its window, price and
features as far as the catalog states them. Tab or Enter on a highlighted
entry fills `/model provider/model `, and Enter on a line that already names
a listed model runs it. Enter on `/model` or `/model ` alone opens the
picker above. A bare `/model name` still switches within the active
provider.

The shipped provider picker (`/providers`) lists every provider the daemon
reports, the session's provider marked and chosen first. Per-item data is
the item's `value`: `id`, `name`, `kind`, `registered`, `auth` (`key`,
`oauth` or `none`), `auth_status` (the raw `ProviderAuthStatus`),
`logged_in`, `current`, `env_var`. A `models` count is not there: no IPC
carries one, so the `models` column stays empty and is dropped. Columns
come from `rb.opt.ui.picker.columns.provider` (`name`, `auth`, `models`;
`kind` is a name the builder knows too, if a user names it).
The `auth` cell reads the status: `missing $VAR`, `key verified`, `key
rejected by endpoint`, `verifying…` while the daemon's verification pass
runs, `key set, unverified`, `env VAR set`, the stored-key and sign-in
words, `not registered → add <hint>` and `no auth`. The words are
`rb.opt.ui.picker.text.auth` (a flat map; `%s` takes the variable or the
hint) and the cells draw in `ui.picker.auth.ok`, `.warn`, `.err` and
`.dim`. Opening sends `ListProviders` and `VerifyProviders`; a
`ProviderList` answer refreshes the rows in place.

Enter on an entry: a registered one only says so in the status line and
points at `/model`; an unregistered `openai-codex` entry sends
`RegisterProvider` with `{ method = "o_auth" }` then `ProviderLogin`; an
`OAuth` entry sends `ProviderLogin`; any other unregistered entry opens a
masked key prompt in the same window. The pasted key is sent in
`RegisterProvider` (`{ method = "stored", key = ... }`) and nowhere else,
a blank key registers with the entry's env var (`{ method = "env" }`), and
without one the prompt says a key is required. Esc cancels the prompt.
While signing in the window shows the wrapped URL (Up and Down scroll),
`o` runs the action `provider_url.open` (`rb.ui.open_url`) and `c` the
action `provider_url.copy`; both bind in the window's keymap context
`win:providers`, and a key with a modifier does not act. Failure keeps the
window with the message; success closes it with one
`rb.ui.notify` (`provider: <name> (signed in)`). The picker takes no paste
into its query: a pasted key can never show in the list.

The shipped session picker (`/sessions`, alias `/resume`) lists the saved
sessions of every project (`ListSessions` with no directory), the current
project's first and each group newest first, the open session marked
(`ui.picker.current`). Per-item data is the item's `value`: `id`, `title`,
`cwd`, `created_at`, `updated_at`, `messages`, `model`, `current` (the open
session), `project` (it ran in the current project's folder), `first_prompt`
and `preview` (the last reply), so a `picker.row` hook keyed `session` reads
`vm.value.<field>`. Columns come from `rb.opt.ui.picker.columns.session`:
`title` (the title, else the first prompt, else `(untitled)`), `updated` (a
relative age: `now`, `3m`, `2h`, `5d`), `messages` (`N msgs`), `cwd` (the
folder with `$HOME` as `~`, blank for a session of the current project),
and `model` and `id` for a user's own layout. The preview pane shows the
last reply (or `no reply yet`), the first prompt, model, folder and id;
`<C-t>` hides it. Text that came from a session passes `rb.ui.visible`
before it is drawn.

The query matches by words (`match = "words"` on the picker): every
whitespace-separated word must be a case-insensitive substring of the
title (or first prompt), the first prompt, the last reply, the folder or
the id, in any order. A `SessionList` answer refreshes the rows in place,
keeping the query and the highlight.

Keys: Enter resumes (`rb.ui.session.resume`, the picker closing first;
choosing the open session attaches to it again). `<C-d>` deletes the
highlighted session behind a `rb.ui.confirm` that defaults to keeping it,
and sends `DeleteSession` only after a yes; the open session is refused
with a warning and no prompt. `<C-e>` sends `ExportSession` as Markdown.
Both requests go out with `claim_error`, so the daemon's refusal is the
picker's: the line under the list says `Delete failed: <message>` or
`Export failed: <message>`, and neither the failure nor the success reply
reaches the transcript. The same line says `Session deleted.`,
`Exporting...` and `Exported to <path>`; with no answer yet it says
`loading...`, and with an empty answer `Nothing to resume. Sessions appear
here once you have talked to the model.` The words are
`rb.opt.ui.picker.text.session` (`loading`, `empty`, `deleted`,
`exporting`, `exported`, `failed`, `delete`, `export`, `list`, `open`,
`untitled`; `failed` takes the verb and the message, `exported` the path).
A filter that keeps nothing shows the list's own `No matches.`.

Changelog: the native session picker's `sessions.*` and `overlay.*`
groups are `ui.picker.*`; its two-line row (title over last reply) is one
line with the reply in the preview pane; its "any other key keeps it"
delete prompt is the confirm's default of keeping.

### autocomplete

The completion popup under the input: slash commands by name, their
argument values, and `@` mentions, version 1.

**Mentions.** An `@` at the start of the input or after whitespace starts a
mention, and the popup lists what it can name while the user keeps
typing; the input never loses the keyboard. An `@` after any other
character (`me@example.com`) starts nothing, and a line that begins with
`/` is a command's. A space ends the mention, and Esc closes the popup
with the text as typed. Tab accepts the highlighted entry, as does Enter,
except that Enter on a name typed in full (not a directory) sends the line.
Accepting replaces the whole word after the `@` and ends a file with a
space; a directory ends with `/` and keeps the popup open for the next
name, so a path completes one directory at a time. The entries, in
order:

- the entries of the scripts (`rb.ui.mention.register`), kind `agent` for
  the source `agents` and `plugin` for any other, drawn as their `label`
  and `detail` and inserting their own text;
- the files: for a name, the files of the working directory matched
  fuzzily (kind `file`, source `file`), from an index a thread builds the
  first time a mention starts and renews every twenty seconds — the walk of
  `rb_tui::mention::index_files`, at most 50,000 files, the same ignore
  rules as `rb.ui.files.scan`; for a bare `@`, the entries of the working
  directory; for a text with a `/` (`src/ru`, `./x`, `../x`, `/abs/`, `~/`),
  the entries of that directory whose names match the part after the last
  `/` (kinds `dir` and `file`, source `path`), directories first and with a
  trailing `/`. `~` is the home directory, and a path outside the working
  directory lists every name but the hidden ones. Names with whitespace are
  left out, since a mention ends at whitespace;
- the session's MCP resources as `server:uri` (kind `mcp`, source
  `resource`).

At most 100 files or path entries show. The answer to one question is kept
for a second, and the walk never runs on the input loop. When the message
is sent, `@path` mentions are read as before: a text file becomes a
mention block, an image file a picture, a `server:uri` an MCP resource,
and a name no file has stays in the text alone.

Changelog: `@` used to open the file picker, a modal that took the
keyboard and held the query on its own line. The picker, its `picker.file`
surface and its options (`titles.file`, `columns.file`, `prompts.file`)
are gone; the mention completes in the popup under the input instead.


**Groups**: `ui.autocomplete.border`, `item`, `selected` (→
`ui.list.selected`), `match`, `selected.match`, `description`,
`selected.description`, `icon`, `kind` (→ `ui.muted`) and `kind.<kind>`,
one per kind — `command`, `skill`, `mcp`, `plugin`, `file`, `dir`, `agent`,
`arg`. A run a hook drew keeps the group it names; the selection and the
query's matched characters are overlays the layout stacks in Rust on
whatever a row drew.

**Options** (`runtime/ui/options/autocomplete.json`, any of them may hold a
function evaluated with the vm): `border` (`rounded`, `plain`, `double`,
`thick`, `none`), `placement` (`above`, `below`), `max_rows`, `max_width`,
`name_width` (unset: the longest value), `selection_marker`, `icons` (the
glyph each kind draws, `/` for a command), `show_icons`, `kind_column`,
`kinds` (the label each kind draws, its own name), `columns` (the order the
columns draw in, of `icon`, `name`, `hint`, `description`, `kind`).

**The row.** The built-in draws the item's icon, its value, its argument
hint, its description and its kind label, one column each in the configured
order, a two-space gap between columns. A cramped popup gives its columns
up in the order kind, description, hint, name: a column squeezed under four
cells is left out whole, and a cut column ends in an ellipsis.

**Hooks**: `row`, class row, keyed by the item's kind (or `*`), one call
per item. The vm holds `v` (the open revision, bumped on every reopen), the
item's `value`, `description`, `hint` (`nil` when it has none), `kind`,
`source` (the command registry's own source string — `skill`, `daemon`,
`lua` — or the argument completion's source name) and `icon` (the glyph the
options give its kind). It returns a row table — `{ icon = …, name = …,
hint = …, description = …, kind = … }`, each column a string or a list of
`{ text, hl }` runs — or `false` to hide the row; `ctx.default` is the
built-in row. The wrapper's cache key is the vm hash, so one call per
distinct item per open: typing narrows the list, reopening the popup
(`v`) redraws.

**Replacement**: `rb.ui.replace("autocomplete", { show = function(vm, ctx)
… end, update = …, hide = … })` — card class, called directly, not through
a hook chain. `show` runs on the frame the popup opened, `update` on every
frame after (a spec with no `update` runs `show` each frame), `hide` after
its last frame. The vm holds `v`, `items` (every item, each with the row
vm's fields), `selected` (one-based), `query` and `anchor = { x, y }` (the
input box's top-left); `ctx.width` is the popup's inner width. It returns a
node drawn in the popup's rect, or `false` for no popup at all that frame.
While a replacement stands the row hooks do not run; one that declines — or
fails, its error reported under the surface's name — leaves the frame to
the built-in rows, not to the hooks it replaced.

**Geometry and keys stay the layout's.** The popup's rect — its width, its
placement, its row count — is computed in Rust over the built-in rows, so
what a hook or a replacement draws never moves the popup. The keys are the
input's: while the popup is open, Tab accepts the highlighted row, Enter
accepts it only after the highlight moved or on a partial word (with an
argument due and nothing typed of it, Enter runs the line as typed; see
[ui](ui.md#the-completion-popup)), Esc closes, Up and
Down move, and the actions `autocomplete.next`, `autocomplete.prev`,
`autocomplete.accept` and `autocomplete.close` run from keymaps (`<C-n>` is
bound by default; `<C-p>` keeps the command palette) or from Lua as
`rb.ui.autocomplete.next()` and its siblings.

### agents

The `/agents` view: every live and finished child of the session as one
table row, the descendants indented under their parent, with the detail of
the selected run under the table, version 1.

**Groups**: `ui.agents.border`, `title`, `summary`, `name`, `meta`,
`action`, `hint`, `indent` (the branch marks of the forest),
`selected` (→ `ui.list.selected`), `glyph.running`, `glyph.succeeded`,
`glyph.failed`, `glyph.cancelled`, `glyph.waiting` (the glyph and the state
word of a run), `badge`, `badge.wt`, `badge.fork`, `badge.schema`,
`badge.unapplied` (→ `ui.badge.warn`), `change.added` (→ `diff.ins`),
`change.removed` (→ `diff.del`), `change.path`, `result.key` (→
`ui.accent`) and `result.value`.

**Options** (`runtime/ui/options/agents.json`, any of them may hold a
function evaluated with the vm): `columns` (the order the columns draw
in, of `glyph`, `name`, `state`, `badges`, `model`, `tokens`, `time`,
`action`; an unknown name is left out), `glyphs` (`running`, `succeeded`,
`failed`, `cancelled`, `waiting` and the `branch` mark before an
indented descendant), `indent` (per depth level), `badges` (the word each
badge draws; an empty word draws no badge of that kind), `text` (the
empty-roster line and the state word per status), `refresh_ms`,
`detail = { show, result_tree, max_files }` (`show` off draws no pane at
all) and `width = { name, model }`.

**The rows.** The built-in draws the glyph of the run's state (the
`waiting` glyph and word while a running child's activity says it waits on
an approval), the alias — the branch mark and indent of a descendant
before it, dimmed — the state word, the badge words (an isolated copy is
`wt`, a fork `fork`, a schema run `schema`, and an isolated child whose
changes no apply has taken `unapplied`), the model, the tokens, the
elapsed time and the last action. The summary above the table counts
every row, descendants included. The detail under the table shows the
facts, a schema child's recorded result as a tree (the raw text, clipped,
when it does not decode or `detail.result_tree` is off), and an isolated
child's changed files with their line counts, asked of the daemon
(`ListChildChanges`) once when the row is selected and again when its
change summary moves.

Text from a child (aliases, last actions, results, file paths) shows
the Unicode bidirectional controls as code points (`rb.ui.visible`).
Group defaults link to the sidebar's `agents.*` theme groups, so every
shipped theme styles the view.

**Keys.** `Enter` opens the child, `s` steers a running one, `x` cancels
one after a confirm, `m` changes a running child's permission mode — every
row answers those. `r` resumes a finished child, `a` applies an isolated
child's changes after a confirm, `D` discards them after a confirm that
defaults to keeping them — those three answer the session's own children
only; a descendant says whose it is and to open that agent instead.

**Hooks**, version 1:

- `agents.row` (class row, keyed by the run's agent definition name or
  `*`), one call per row. The vm holds the row's facts — `v`, `id`,
  `alias`, `agent`, `focus`, `status`, `state` (the state key above),
  `state_word`, `attention` (true while a running child waits on an
  approval), `background`, `model`, `activity`, `last_action`,
  `started_at`, `elapsed_ms`, `usage`, `tokens`, `time`, `action`
  (the drawn strings, so the cache stays honest with the clock),
  `result`, `depth`, `isolation`, `fork`, `schema`, `changes`. It returns
  a row table — `{ glyph, name, state, badges, model, tokens, time, action }`,
  each cell a string — or `false` to hide the row; `ctx.default` is the
  built-in row. A cell the answer leaves out keeps the built-in's.
- `agents.detail` (class card, keyed the same): the pane under the table.
  The vm holds `v`, `run` (the row's facts as the roster has them) and
  `changes` (the `ChildChangesListed` answer, nil while it is asked for).
  It returns a node or `false` for no pane; `ctx.default` is the built-in
  detail.

**Replacement**: `rb.ui.replace("agents", { show = function(vm, win) …
end, update = …, hide = … })` — the whole window. `show` runs on the view's
first frame, `update` on every frame after, both with the vm `{ v, rows,
selected }` (the rows as the table holds them, the selection one-based)
and the kit window; a node answer is that frame's content, and anything
else leaves the frame to the built-in view. `hide(win)` runs when the
window closes. A replacement also stands in front of each `agents.row`
and `agents.detail` call, with that call's vm, as every replacement does.

### spinner

Stub: the spinner and its frames. Its options live under
`rb.opt.ui.spinner`.

### scrollbar

Stub: the scroll indicators. Its options live under `rb.opt.ui.scrollbar`.

### inspect

The `/inspect` overlay itself: the crosshair, its guides and the cell
float (see [Inspection](#inspection) above). Groups
`ui.inspect.{accent,cell,dim,float,guide,text,title}`, each a default link
to a generic. No options and no hooks — the overlay is native, and it
paints after the recording ends, so nothing of it lands in the grid it
shows.
