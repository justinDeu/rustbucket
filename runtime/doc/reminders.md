# reminders

Notes the model reads when something changed that its transcript does not
show. Each is a module with its own switch, and all five are on by default.

A note is text from the harness, not from you. The model reads it as a
`<reminder source="plugin:reminders" kind="...">` block after your message or
after the results of a tool batch, and you see each as a card in the
transcript. Notes state facts. None grants permission or changes the task.
This runtime component adds no tool and nothing to the system prompt, so a
session that no module speaks in sends the same request it did without it. It
needs `permissions` and goes off, quietly, when that is off.

## Modules

| Module | Says | When |
|---|---|---|
| `date` | `The local date is now 2026-10-06.` | The first request of a session fixes the start date. A request on another date carries the note, once per transcript |
| `mode` | the text of the new mode | A lead starts in plan mode or you switch modes |
| `model` | `The user switched the model from X to Y ...` | You switch the model or the reasoning effort, once per switch |
| `files` | `src/lib.rs changed on disk after it was last read. Read it again before editing it.` | A file the file tools read or wrote differs on disk, in content and not only in modification time |
| `nested` | the `AGENTS.md` or `CLAUDE.md` of a subdirectory | The first read, edit or write of a file in that directory or below |

### date

The system prompt names the date the session started on and says it does not
update. A session that runs past midnight, or that you leave open overnight,
gets the new date as a note. The note comes back after a compaction summarized
it away, because the seam drops a note only when the newest one with its key
in the transcript is equal.

### mode

A switch queues one note, so plan, regular, plan is three notes and the third
equals the first. The text for the shipped modes:

| Mode | Text |
|---|---|
| `plan` | `The permission mode is now plan. File writes other than the plan file, and shell commands outside the read-only catalog, will be denied. Investigate, use ask for necessary clarification, then submit a complete plan with exit_plan. Include the changes, their order and verification steps. When approval is unavailable, return the plan in your final reply.` |
| `regular` | `The permission mode is now regular. Shell commands and file writes ask the user first.` |
| `dangerous` | `The permission mode is now dangerous. Tool calls run without asking, within the remaining rules.` |
| a mode of yours | `The permission mode is now <label>: <description>.`, or the label alone when it has no description |

A lead starting in plan mode gets the plan instructions on the first request.
After compaction, the first request repeats the mode when it differs from
the starting mode or the lead is still planning.

The `exit_plan` tool also tells the model the mode it switched to. The note
repeats it with what the mode allows. A rewind that puts the session back in an
earlier mode is a switch too: the note of the turn it cut is gone and the next
request says the restored mode.

### model

A switch of model names both models, the effort of the new one when the
session has one, and says which model wrote the earlier assistant messages.
A change of effort alone says the old and the new level. A change an agent
definition made, and a change of nothing, say nothing. Two providers that
serve one model name show as `provider/model`.

### files

The file tools remember when and what they saw of each file. A request
compares that with the disk for the 256 files read most recently. A file is
reported when its modification time differs and its SHA-256 differs, so a
`touch` or a formatter that wrote the same bytes says nothing. A file the
model edited or wrote itself is current. A file that was deleted, or that the
plugin may not read, is left out.

The key of the note holds the file's modification time on disk. One change is
one note however many requests follow. A change after a re-read has another
time, so it is a new note. When more than `files_max` files changed, the first
`files_max` by path get a note each and one more note names the rest, ten
paths at most.

### nested

The system prompt holds the instruction files from the filesystem root down
to the working directory. A file below it, such as `sub/AGENTS.md`, waits
until the model touches that directory. The note is attached to the call that
did, so the card sits with its result, and holds the file in the framing the
system prompt gives its instruction files:

```
The instructions below are for work in sub and below. Apply them as you apply the instruction files in the system prompt.
<instructions path="/work/repo/sub/AGENTS.md">
...
</instructions>
```

- Each directory has one file, `AGENTS.md` before `CLAUDE.md`, as in the system
  prompt.
- A read, edit or write that failed, `grep` and `glob` do not count. A read
  of the instruction file itself needs no note.
- A path under a directory with a file at two levels gives both notes, the
  outer one first.
- The file is read through `rb.fs.read` under the plugin's `$cwd` capability,
  so a link that leaves the working directory is refused.
- The note is marked `untrusted`: the seam puts a marker line in front of a
  text that reads like an order to the model. The content is kept.
- A compaction summarizes the notes away. The next touch of the directory
  notes it again.
- Each session, a child agent's included, keeps its own set of noted files.
- Files of directories added with `/add-dir` have their own note from the
  harness. This module covers the working directory.

The seam limits one note to `inject.max_note_chars` characters (4000 unless
`rb.opt.inject.max_note_chars` says more). A longer note goes to a file under the session's
notes directory, and the model sees its start and the path. `nested_max_bytes`
cuts the file first, with a line that says how much was left out.

## Options

Set them as `rb.opt.reminders`:

| Key | Type | Default | Meaning |
|---|---|---|---|
| `enabled` | boolean | `true` | the whole component |
| `date`, `mode`, `model`, `files`, `nested` | boolean | `true` | the modules |
| `files_max` | integer, 1 to 50 | `5` | changed-file notes in one request |
| `nested_max_bytes` | integer, 256 to 65536 | `8192` | bytes of one instruction file in a note |

```lua
rb.opt.reminders = { nested = false, files_max = 3 }
```

## Not in this component

- Reminders on a timer. A mode note comes when the mode changes and after a
  compaction, not every few turns.
- The task list nudge. It belongs to `todo` and is off by default.
- Notices of running jobs and monitors, the reason for a denial, and queued
  input. The harness itself produces those.

## Grants and access

The component holds no grant and asks for none. It reads files under the working
directory and the directories added with `/add-dir`, and nothing else: no
process, no network.
