# vim

Vim modes over the prompt input. This is an optional plugin that ships in
`plugins/`. It is off until a spec names it:
`rb.plugins.setup({ spec = { "vim" } })`. It has only a UI half, and it
depends on `ui`.

With it on, the input box is a small vim: insert mode is what the input
always was (none of its keys change), and Esc puts the box in normal mode.
Normal mode edits the text that is in the box; it never touches the
transcript. The mode shows as a `-- NORMAL --` chip in the status line
(`-- VISUAL --` in visual mode, nothing in insert mode) and as the cursor
shape: a block in normal mode, a bar in insert mode.

## Modes

- **insert** — the input's own mode. Nothing is bound in it, so Esc keeps
  its usual meaning: it interrupts for the oldest queued input during a
  turn, and enters normal mode when the session is idle.
- **normal** — `h j k l w b e W B E 0 ^ $ gg G`, `f F t T` with a character,
  `;` and `,` to repeat the find, counts before anything (`3w`, `2dd`),
  `x X D C dd dw de db d$ d0`, `cc C cw ce cb c$ ciw caw ci" ca" ci( ca(`,
  `yy yw y$`, `p P`, `u` and `<C-r>` for the input's own undo tree, `.` to
  repeat the last change, `i a I A o O` to return to insert, `r` with a
  character, `~`, `J`, and `v` for visual mode. `<Enter>` submits as it
  does in insert mode. Esc falls through to the input's own Esc behavior
  when nothing is pending, so interrupting a turn and returning to insert
  keep working.
- **visual** (charwise) — the motions extend the selection, `d x c y` act on
  it, and Esc returns to normal.

The keys the runtime's normal mode owns stay reachable when no count or
operator is open: `n` `N` (search), `?` (help), `<Space>` (fold), `<C-d>`
`<C-u>` `<PageUp>` `<PageDown>` (scrolling), and the `z` fold commands.

The input's own Ctrl and Alt bindings of insert mode keep their meaning in
normal and visual mode: `<C-g>` (edit in `$EDITOR`), `<C-p>` (palette),
`<C-v>` and `<A-v>` (paste an image), `<C-f>` (search), `<C-w>` (delete the
word before), `<C-y>` and `<C-S-y>` (copy), and the submit variants
`<C-Enter>`, `<A-Enter>` and `<C-j>`. They run whatever vim state is open —
a pending count or operator is dropped — and `<C-r>` is the one Ctrl key the
plugin takes: redo, in normal mode.

## Registers

One unnamed plugin-local register: what `d x c y` (and visual `d` and `y`)
write and `p P` read. With `clipboard = "unnamedplus"` it is the system
clipboard: every write also copies to it, and a paste prefers what the
clipboard holds. `p` pastes after the cursor as vim does; a register with
newlines in it pastes as it is.

Undo and redo (`u`, `<C-r>`) are the plugin's own history of the input
text, one step per normal-mode change and one per insert session, and have
nothing to do with the input's `<C-w>` word deletes or the transcript.

## Options

Set them in the plugin spec of `init.lua`:
`rb.plugins.setup({ spec = { { "vim", opts = { ... } } } })`.

| Key | Type | Meaning |
|---|---|---|
| `start_mode` | `insert` or `normal` | the mode the input starts in (default `insert`) |
| `clipboard` | `none` or `unnamedplus` | share the unnamed register with the system clipboard |
| `segment` | boolean | show the `-- NORMAL --` / `-- VISUAL --` chip (default true) |

## The primitives it uses

The plugin is third-party code: it reaches the input only through
`rb.ui.input` (`get`, `set`, `select`), `rb.ui.action.run`,
`rb.ui.clipboard` and `rb.ui.on("mode.changed")`. The terminal cursor's block in normal
mode and bar in insert come from the runtime itself
(`rb.opt.ui.input.cursor`), not from the plugin. The selection it sets draws with the
`ui.input.selection` style (which falls back to `ui.input.cursor`). Nothing
changes in the input's own behavior while the plugin is off.
