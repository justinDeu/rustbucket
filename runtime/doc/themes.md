# themes

A runtime component with the bundled color themes. All register at load.
The `default` option picks the one in use at start, `rustbucket` unless you
say otherwise.

- Rustbucket's own: `rustbucket`.
- Dark: `ayu-dark`, `ayu-mirage`, `catppuccin-mocha`, `dark-plus`, `dracula`,
  `everforest-dark`, `github-dark`, `gruvbox-dark`, `kanagawa-dragon`,
  `monokai`, `monokai-spectrum`, `nord`, `one-dark`, `operator-mono-dark`,
  `rose-pine`, `solarized-dark`, `tokyo-night`, `tomorrow-night`.
- Blue: `cobalt2`, `material-palenight`, `night-owl`, `oceanic-next`.
- Light: `ayu-light`, `catppuccin-latte`, `github-light`, `gruvbox-light`,
  `one-light`, `solarized-light`.

Theme ids use `-` and the files use `_` (`operator_mono_dark.lua`).
`rb.ui.theme.set_theme` takes either form. A theme that is not registered yet
loads from `ui/themes/<id with _>.lua` on the runtime path, so
`<config>/lua/rb/ui/themes/mine.lua` needs no `require` before
`set_theme("mine")`.

A theme can say `extends = "<id>"`. It starts from that theme's palette and
styles and its own entries win. The parent is read when the child registers.

## Palette

A theme is a palette plus optional `styles` and `links`. The bundled themes
are a palette and nothing else. These are the keys they define:

- Ground: `bg_dim`, `bg_alt`, `bg`, `bg_raised`, `bg_highlight`,
  `selection_bg`, `selection_fg`, `border_dim`, `border`, `fg_dim`, `fg_alt`,
  `fg`, `cursor`
- Hues: `red`, `orange`, `yellow`, `green`, `teal`, `cyan`, `blue`, `purple`
- Roles: `accent`, `ok`, `warn`, `err`, `info`
- Tints: `ok_bg`, `warn_bg`, `err_bg`, `info_bg`

The groups are declared in the default layer, in palette names, so a theme
that defines the palette draws every group. The generic `ui.*` groups are in
`runtime/kit/lua/rb/ui/kit/links.lua`. The content groups (`body.*`,
`markdown.*`, `syntax.*`, `diff.*`, `command.*`, `status.*`, `agents.*`) are in
`runtime/ui/lua/rb/ui/hl/base.lua`. The surface groups are in
`runtime/ui/lua/rb/ui/hl/<surface>.lua`. A theme's own `styles` and `links`
beat the default, and your `rb.ui.hl.set` beats both.

## The ground

`bg` and `fg` are keys of a theme's `palette` and the ground, as `Normal` is
in Neovim. A theme without both is an error, unless it extends a theme that
has them. The other core keys of the bundled themes (`bg_alt`, `fg_dim`,
`border`, `cursor`, `selection_bg`, `selection_fg`) are plain palette keys.
The old `base` table is gone: a spec that has one is an error, and its keys
belong in `palette`.

A word in a style is a name. The theme's palette answers first, then Neovim's
color names. `ansi:N` reaches the terminal's own palette. A word nothing
names is an error at `rb.ui.theme.register` and at `rb.ui.hl.set`.

The ground is what every cell of the screen shows when no style colors it:
the transcript, the input, the statusline, empty space and the inside of a
native overlay. A style
needs a `bg` only to stand apart from the ground, as a code block, a
selected row or a card does. A `rb.ui.win` window shows its `ui.normal`
background, or the ground when `ui.normal` sets none.

`rb.opt.ui.transparent = true` hands the background back to the terminal.
Nothing paints the palette's `bg`, and a style whose `bg` is the same color as
it shows the terminal's background too. Other backgrounds stay.
Text keeps the palette's `fg`. The default is `false`.

```lua
rb.opt.ui.transparent = true
```

## Options

Set them as `rb.opt.themes`:

| Key | Type | Default | Meaning |
|---|---|---|---|
| `enabled` | boolean | `true` | the whole component |
| `default` | string | `rustbucket` | the theme in use at start. Set it with `rb.opt.themes.default = "nord"` in `init.lua`. A call to `rb.ui.theme.set_theme` with another theme wins. Explicit `rb.opt.ui.theme` applies last |

A theme's styles and links are the theme layer of the highlight groups; a
`rb.ui.hl.set` in `init.lua` beats them and survives every switch, and a
switch fires the `colorscheme` UI event.
`/theme` previews each theme live and saves the one you keep as
`themes.default` in `settings.json`, which wins over `init.lua` (see
[ui.md](ui.md#settings)); `/highlight` browses the groups.

## Surface groups

Every UI surface names its groups `ui.<surface>.<part>[.<state>]`, declared
in the default layer in its own file `runtime/ui/lua/rb/ui/hl/<surface>.lua`.
The Default column is a link to another group or a style in palette names. A
theme draws every surface from its palette alone. A theme that defines a
group itself replaces the default. A state variant stacks on its base with
`+` (the input draws `ui.input.border+ui.input.border.busy` while a turn
runs), so a theme styles the base once. The content vocabulary keeps its own
names: `markdown.*`, `syntax.*`, `diff.*`.

### tool

The tool surface's groups (`runtime/doc/surfaces.md`, "tool"). The card
itself — tool cards, job cards, the thinking block — draws in
`ui.tool.output`, so a theme's background and border for it land there.

| Group | Default |
|---|---|
| `ui.tool.glyph.pending` | `{ fg = "warn" }` |
| `ui.tool.glyph.streaming` | `ui.muted` |
| `ui.tool.glyph.ok` | `ui.ok` |
| `ui.tool.glyph.err` | `ui.err` |
| `ui.tool.label` | `{ fg = "accent", bold = true }` |
| `ui.tool.summary` | `ui.muted` |
| `ui.tool.connector` | `ui.muted` |
| `ui.tool.output` | `{ bg = "bg_alt" }` |
| `ui.tool.output.err` | `ui.err` |
| `ui.tool.hint` | `ui.muted` |
| `ui.tool.notice` | `ui.muted` |
| `ui.tool.auto` | `ui.muted` |
| `ui.tool.prompt` | `ui.key.desc` |
| `ui.tool.cmd` | `{ fg = "fg_alt" }` |
| `ui.tool.job.id` | `ui.tool.summary` |
| `ui.tool.job.live` | `ui.tool.glyph.pending` |
| `ui.tool.diff.gutter` | `ui.muted` |
| `ui.tool.diff.lineno` | `diff.lineno` |

### transcript

| Group | Default |
|---|---|
| `ui.transcript.user` | `{ fg = "accent", bold = true }` |
| `ui.transcript.user.prefix` | `ui.accent` |
| `ui.transcript.user.band` | `{ bg = "bg_highlight" }` |
| `ui.transcript.assistant` | `{ fg = "ok", bold = true }` |
| `ui.transcript.assistant.prefix` | `ui.accent` |
| `ui.transcript.assistant.band` | `ui.list.selected` |
| `ui.transcript.system` | `ui.muted` |
| `ui.transcript.glyph` | `ui.key` |
| `ui.transcript.thinking` | `{ fg = "purple", italic = true }` |
| `ui.transcript.thinking.label` | `ui.muted` |
| `ui.transcript.gutter.cursor` | `{ bg = "fg", fg = "bg" }` |
| `ui.transcript.cursor.line` | `{ bg = "bg_highlight" }` |
| `ui.transcript.queued` | `{ fg = "warn" }` |
| `ui.transcript.scrollbar` | `ui.scrollbar` |
| `ui.transcript.scrollbar.thumb` | `ui.scrollbar.thumb` |
| `ui.transcript.jump_hint` | `{ fg = "accent", bg = "bg_highlight", bold = true }` |
| `ui.transcript.jump_hint.count` | `{ fg = "fg_alt", bg = "bg_highlight" }` |
| `ui.transcript.jump_hint.key` | `{ fg = "bg", bg = "accent", bold = true }` |

### statusline

| Group | Default |
|---|---|
| `ui.statusline.bg` | `ui.muted` |
| `ui.statusline.mode.normal` | `{ bg = "accent", fg = "bg", bold = true }` |
| `ui.statusline.mode.insert` | `{ bg = "ok", fg = "bg", bold = true }` |
| `ui.statusline.mode.visual` | `{ bg = "warn", fg = "bg", bold = true }` |
| `ui.statusline.mode.approval` | `{ bg = "warn", fg = "bg", bold = true }` |
| `ui.statusline.mode.search` | `{ bg = "orange", fg = "bg", bold = true }` |
| `ui.statusline.mode.codeblock` | `ui.accent` |
| `ui.statusline.mode.picker` | `{ bg = "purple", fg = "bg", bold = true }` |
| `ui.statusline.sep` | `{ fg = "border" }` |
| `ui.statusline.git.branch` | `ui.muted` |
| `ui.statusline.git.clean` | `ui.ok` |
| `ui.statusline.git.dirty` | `ui.warn` |
| `ui.statusline.git.conflict` | `{ fg = "err", bold = true }` |
| `ui.statusline.git.ahead` | `ui.ok` |
| `ui.statusline.git.behind` | `ui.warn` |
| `ui.statusline.git.op` | `{ fg = "warn", bold = true }` |
| `ui.statusline.git.stale` | `ui.muted` |
| `ui.statusline.perm.plan` | `ui.key` |
| `ui.statusline.perm.regular` | `ui.muted` |
| `ui.statusline.perm.auto` | `ui.warn` |
| `ui.statusline.perm.dangerous` | `{ fg = "err", bold = true }` |

`ui.statusline.seg.<id>` — the base of one segment, stacked under its own
spans — has no default: it resolves to nothing until a theme defines it.

### input

| Group | Default |
|---|---|
| `ui.input.border` | `{ fg = "border" }` |
| `ui.input.border.busy` | `{ fg = "accent" }` |
| `ui.input.border.queued` | `ui.border.focus` |
| `ui.input.border.search` | `ui.border.focus` |
| `ui.input.border.dictation` | `ui.border.focus` |
| `ui.input.border.observe` | `{ fg = "accent" }` |
| `ui.input.border.idle` | `ui.input.border` |
| `ui.input.border.plan` | `ui.input.border` |
| `ui.input.placeholder` | `ui.muted` |
| `ui.input.text` | `ui.text` |
| `ui.input.image` | `ui.input.prompt` |
| `ui.input.cursor` | `{ bg = "fg", fg = "bg" }` |
| `ui.input.prompt` | `{ fg = "accent", bold = true }` |
| `ui.input.prompt.busy` | `ui.input.prompt` |
| `ui.input.prompt.queued` | `ui.input.prompt` |
| `ui.input.prompt.search` | `ui.input.prompt` |
| `ui.input.prompt.dictation` | `ui.input.prompt` |
| `ui.input.prompt.observe` | `agents.alias` |
| `ui.input.prompt.idle` | `ui.input.prompt` |
| `ui.input.prompt.plan` | `ui.input.prompt` |
| `ui.input.title` | `ui.input.prompt` |
| `ui.input.footer` | `ui.muted` |
| `ui.input.selection` | `ui.input.cursor` |

### approval

| Group | Default |
|---|---|
| `ui.approval.border` | `{ fg = "warn" }` |
| `ui.approval.border.warn` | `ui.warn` |
| `ui.approval.title` | `{ fg = "warn", bold = true }` |
| `ui.approval.title.right` | `ui.muted` |
| `ui.approval.where` | `ui.muted` |
| `ui.approval.where.outside` | `ui.warn` |
| `ui.approval.reason` | `ui.approval.summary` |
| `ui.approval.more` | `ui.muted` |
| `ui.approval.body` | `ui.muted` |
| `ui.approval.command` | `{ fg = "fg", bold = true }` |
| `ui.approval.path` | `{ fg = "info" }` |
| `ui.approval.summary` | `ui.text` |
| `ui.approval.always` | `ui.ok` |
| `ui.approval.key` | `{ fg = "ok", bold = true }` |
| `ui.approval.key.desc` | `ui.key.desc` |
| `ui.approval.menu.selected` | `ui.list.selected` |
| `ui.approval.menu.number` | `ui.muted` |
| `ui.approval.menu.choice` | `ui.text` |
| `ui.approval.review.<tone>.bar` | `{ fg = <color>, bg = <tint> }` |
| `ui.approval.review.<tone>.pill` | `{ fg = "bg", bg = <color>, bold = true }` |
| `ui.approval.review.<tone>.bg` | `{ fg = "fg", bg = <tint> }` |
| `ui.approval.review.<tone>.title` | `{ fg = "fg", bg = <tint>, bold = true }` |
| `ui.approval.review.<tone>.dim` | `{ fg = "fg_dim", bg = <tint> }` |

The auto review inset of the card takes one family per tone: `ok`
(`ok`, `ok_bg`) for allowed, `warn` (`warn`, `warn_bg`) for deferred,
`error` (`err`, `err_bg`) for denied and unavailable, `muted` (`fg_dim`,
`bg_highlight`) for skipped and discarded. `<color>` and `<tint>` are those
palette keys.

### question

| Group | Default |
|---|---|
| `ui.question.border` | `ui.border` |
| `ui.question.title` | `ui.title` |
| `ui.question.source` | `ui.muted` |
| `ui.question.body` | `ui.text` |
| `ui.question.option` | `ui.text` |
| `ui.question.option.selected` | `ui.list.selected` |
| `ui.question.option.number` | `ui.key` |
| `ui.question.option.recommended` | `ui.ok` |
| `ui.question.field.label` | `ui.accent` |
| `ui.question.field.value` | `ui.text` |
| `ui.question.field.error` | `ui.err` |
| `ui.question.switch.on` | `ui.ok` |
| `ui.question.switch.off` | `ui.muted` |
| `ui.question.tab` | `ui.tabs.inactive` |
| `ui.question.tab.active` | `ui.tabs.active` |
| `ui.question.tab.done` | `ui.ok` |
| `ui.question.preview` | `ui.muted` |
| `ui.question.other` | `ui.accent` |
| `ui.question.note` | `ui.text` |
| `ui.question.footer` | `ui.footer` |

### picker

The floating pickers, help and job lists.

| Group | Default |
|---|---|
| `ui.picker.border` | `{ fg = "border" }` |
| `ui.picker.title` | `{ fg = "accent", bold = true }` |
| `ui.picker.query` | `ui.text` |
| `ui.picker.prompt` | `{ fg = "info", bold = true }` |
| `ui.picker.item` | `ui.text` |
| `ui.picker.item.selected` | `ui.list.selected` |
| `ui.picker.match` | `{ fg = "orange", bold = true }` |
| `ui.picker.dim` | `ui.muted` |
| `ui.picker.section` | `ui.title` |
| `ui.picker.hint` | `ui.muted` |
| `ui.picker.current` | `ui.ok` |
| `ui.picker.auth.ok` | `ui.ok` |
| `ui.picker.auth.warn` | `ui.warn` |
| `ui.picker.auth.err` | `ui.err` |
| `ui.picker.auth.dim` | `ui.picker.dim` |
| `ui.picker.col.provider` | `ui.picker.dim` |
| `ui.picker.col.context` | `ui.picker.dim` |
| `ui.picker.col.cost` | `ui.picker.dim` |
| `ui.picker.col.features` | `ui.picker.dim` |
| `ui.picker.col.updated` | `ui.picker.dim` |
| `ui.picker.col.messages` | `ui.picker.dim` |
| `ui.picker.col.cwd` | `ui.picker.dim` |
| `ui.picker.status` | `ui.picker.dim` |
| `ui.picker.status.err` | `ui.err` |
| `ui.picker.scrollbar` | `ui.scrollbar` |
| `ui.picker.scrollbar.thumb` | `ui.scrollbar.thumb` |

A column of a picker row (`rb.opt.ui.picker.columns`) draws in
`ui.picker.col.<name>` when the group exists, else in its row's style. The
columns not listed above have no default.

### autocomplete

| Group | Default |
|---|---|
| `ui.autocomplete.border` | `{ fg = "border" }` |
| `ui.autocomplete.item` | `ui.text` |
| `ui.autocomplete.selected` | `ui.list.selected` |
| `ui.autocomplete.description` | `ui.muted` |
| `ui.autocomplete.selected.description` | `ui.key` |
| `ui.autocomplete.match` | `{ fg = "orange", bold = true }` |
| `ui.autocomplete.selected.match` | `{ bg = "selection_bg", fg = "orange", bold = true }` |
| `ui.autocomplete.icon` | `ui.key` |
| `ui.autocomplete.kind` | `ui.muted` |
| `ui.autocomplete.kind.command` | `ui.autocomplete.kind` |
| `ui.autocomplete.kind.skill` | `ui.autocomplete.kind` |
| `ui.autocomplete.kind.mcp` | `ui.autocomplete.kind` |
| `ui.autocomplete.kind.plugin` | `ui.autocomplete.kind` |
| `ui.autocomplete.kind.file` | `ui.autocomplete.kind` |
| `ui.autocomplete.kind.dir` | `ui.autocomplete.kind` |
| `ui.autocomplete.kind.agent` | `ui.autocomplete.kind` |
| `ui.autocomplete.kind.arg` | `ui.autocomplete.kind` |

### spinner

| Group | Default |
|---|---|
| `ui.spinner` | `ui.accent` |

### live

The boxes of the live blocks at the transcript's bottom (`rb.ui.live.box`,
see [ui.md](ui.md#live-blocks)): an outline in the role color, a fill tinted
with the role's tint, and text that stays readable on it. `warn` draws a
condition that passes, such as a request that is retrying. `error` draws a
failure that stays. Every theme defines the roles and tints, so each theme
draws them with no entry of its own.

| Group | Default |
|---|---|
| `ui.live.warn.border` | `{ fg = "warn" }` |
| `ui.live.warn.bg` | `{ bg = "warn_bg" }` |
| `ui.live.warn.text` | `{ fg = "fg", bg = "warn_bg" }` |
| `ui.live.warn.dim` | `{ fg = "fg_alt", bg = "warn_bg" }` |
| `ui.live.warn.countdown` | `{ fg = "warn", bg = "warn_bg", bold = true }` |
| `ui.live.error.border` | `{ fg = "err" }` |
| `ui.live.error.bg` | `{ bg = "err_bg" }` |
| `ui.live.error.text` | `{ fg = "fg", bg = "err_bg" }` |
| `ui.live.error.dim` | `{ fg = "fg_alt", bg = "err_bg" }` |

### scrollbar

| Group | Default |
|---|---|
| `ui.scrollbar` | `{ fg = "border_dim" }` |
| `ui.scrollbar.thumb` | `{ fg = "fg_dim" }` |

### context

The `/context` window uses the theme palette for both graphs. Counts and
percentages are always labeled. [Context](ui.md#context)

| Highlight group | Palette default |
| --- | --- |
| `ui.context.used` | `accent` |
| `ui.context.over` | `err` |
| `ui.context.track` | `border` |
| `ui.context.system` | `purple` |
| `ui.context.user` | `cyan` |
| `ui.context.assistant` | `blue` |
| `ui.context.tools` | `orange` |
| `ui.context.skills` | `green` |
| `ui.context.attachments` | `yellow` |
| `ui.context.auxiliary` | `fg_alt` |

### inspect

The `/inspect` overlay: crosshair, guides and the cell report float (see
[surfaces.md](surfaces.md#inspection)). The float's border and footer draw
with the generic window groups.

| Group | Default |
|---|---|
| `ui.inspect.accent` | `ui.accent` |
| `ui.inspect.cell` | `ui.accent` |
| `ui.inspect.dim` | `ui.muted` |
| `ui.inspect.float` | `ui.normal` |
| `ui.inspect.guide` | `ui.muted` |
| `ui.inspect.text` | `ui.text` |
| `ui.inspect.title` | `ui.title` |
