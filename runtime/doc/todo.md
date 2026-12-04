# todo

A task list the model keeps and you can read. The model sends the whole list
with the `todo_write` tool. You see it as a checklist above the input, as a
card in the transcript and, if you ask for it, as a segment of the status line.

This runtime component has two halves. The session half registers the tool,
keeps the list and sends it to the UI. The UI half draws it. It needs `ui`,
goes off with it, and loads after `teams-ui` when both are on.

## The tool

`todo_write` takes `todos`, a list of `{ content, status, active_form? }`.
`status` is `pending`, `in_progress` or `completed`. `active_form` is the text
shown while the item is in progress, such as `Running the tests`.

- A call replaces the whole list. An empty list clears it.
- One item at most is `in_progress`. A list holds at most 100 items, an item
  at most 500 characters, and the whole list at most 32768 bytes as JSON. A
  call that breaks a limit stores nothing and returns an error that says
  which.
- The model reads one line back: `Todo list updated: 2 of 5 completed, 1 in
  progress.` or `Todo list cleared.`
- The tool touches no file, so it runs without a prompt in every mode, a mode
  of yours with the default `ask` included. A rule of your mode that matches
  it still applies. The component holds `permission_allow` for that.
- A child agent has the tool only when its agent definition lists it. Each
  session keeps its own list.

The default definition is short on purpose: every request carries it. It adds
572 bytes to the fixed part of a request.

## Where the list lives

Each call stores the list as a `todos` record of the session
(`rb.session.append`). The list is the newest record, so:

- A resume, a fork and a `/reload` show the list again at once.
- A rewind past a call takes the list back to what the kept turns wrote. The
  UI asks the session for it after the rewind (`sync`).
- Compaction keeps nothing of the call in the summary. The first request after
  one carries a note, key `list`, that restates the items, and the note is
  asked for again at the next compaction.

## What you see

- The transcript shows each call as a card: the count, then what the call
  changed (`+` added, `▶` started, `✓` completed, `○` reopened, `-` removed),
  eight rows at most.
- The default layout draws a checklist between the transcript and the input,
  while the list has items. It has no border. A dim `Tasks 2/5` header counts
  the finished items, and the items sit under it, indented by two spaces:
  `◻` for a pending item, `◼` and the item's `active_form` in the accent and
  bold for the one in progress, and `✔` with the text dim and crossed out for
  a finished one. The checklist takes seven rows at most. A list that does not
  fit gives up its finished items first, as one `✔ N done` row, then its last
  items, as `… N more`. The colors are the theme keys `todo.header`,
  `todo.pending`, `todo.active` and `todo.done`.
- The panel `agents` is a building block the shipped layouts do not place. A
  layout in your `init.lua` places it, and `todo` too, in a side column or
  anywhere else (an example is in [ui.md](ui.md#layouts)). `agents` shows each
  child's task focus and status, plus the commands of running shell jobs. Both
  belong to the `sidebar` panel group, and `toggle_panel.todo`,
  `toggle_panel.agents` and `toggle_panel.sidebar` hide and show them.
- `/todo` opens a scrollable view of the list, with or without a layout that
  places the panel, and starts no chat turn.
- `/agents` (a command of the `ui` component) opens a picker of the session's
  children. Choosing a running one observes its live
  transcript read-only, without detaching its parent, and choosing a finished
  one opens its saved transcript. `tab` offers cancel for a running child. Esc disposes a live watch and
  restores the retained parent's current transcript, draft and approvals.
  Live observation never attaches to or resumes the child, claims its input,
  or permits approval responses. Saved-transcript navigation returns by
  attaching to the live parent, never restarting it. This is not steering.
  The child roster is kept for the current daemon only: reconnecting restores
  it, but restarting the daemon clears it. Saved child transcripts remain on
  disk. `/agents types` lists definitions.
- The status line segment `todo` reads `todo 2/5`. It is not in the default
  line, since the checklist shows the count. `rb.opt.todo.segment = true` adds
  it to the center group, and `rb.ui.statusline.insert` moves it.

## Options

Set them as `rb.opt.todo`. `rb.opt.todo.enabled = false` turns the whole
component off.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `enabled` | boolean | `true` | the whole component |
| `tool` | boolean | `true` | register `todo_write`. Off leaves the rest of the component idle |
| `nudge_after_turns` | integer, 0 to 1000 | `0` | remind the model after this many turns without an update. 0 turns it off |
| `segment` | boolean | `false` | add the segment to the `default` status line |
| `panel` | boolean | `true` | draw the checklist above the input in the `default` layout |

## The nudge

With `nudge_after_turns = 2`, the list holds open items, and two whole turns
passed with no `todo_write` call, the next request carries one note:

```
The todo list has 3 open items and was last updated 3 turns ago.
```

The note is kept in the transcript and dropped by a compaction. After a nudge
the component waits for the same stretch before it sends another. A turn that
updates the list restarts the count. The nudge is off by default: it costs a
note in the transcript every few turns, and newer models keep a list without
it.

## Modules

`rb.todo.list` returns the functions that check a list, count it, word the
model's line and notes, and work out what a call changed. `rb.ui.todo` returns
the panel, the segment and the card of the UI half.
