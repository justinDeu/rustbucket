# Session goals

Use `/goal Make the parser handle incomplete files and verify it with tests`
to set the objective and start work. A session has one goal. Its text, status
and completion evidence are stored with the session.

| Command | Effect |
|---|---|
| `/goal` or `/goal status` | Show the full goal, its status and any completion evidence |
| `/goal <objective>` | Replace the goal and submit the objective to the model |
| `/goal set <text>` or `/goal update <text>` | Set or replace the active goal without starting a turn |
| `/goal pause` | Keep the goal visible and stop reminders and continuations |
| `/goal resume` | Reactivate the goal, including a completed goal. In idle mode this also starts work |
| `/goal clear` | Remove the goal and its panel |

Use up to 3,500 characters of plain text. Line breaks, indentation and
blank lines inside the objective are preserved. Use
`/goal set` if the wording could be mistaken for a command.

## Ask the agent to write the goal

Try “Set a goal for this session based on the release checklist we just
discussed.” The `goal_set` tool instructs the agent to propose wording only
when you explicitly ask. The session owner makes the decision. You can edit
the field with the arrow keys, Home, End, Delete and Backspace. Press Enter
to move to the options, then accept, ask for another draft or decline.
Esc, a five-minute timeout or an unavailable owner leaves the goal unchanged.

The model can read the full text with `goal_get`. When it has verified success,
it calls `goal_complete` with a required reason. The panel shows a check mark
and reminders stop. Read the reason with `/goal` and use `/goal resume` if
more work is needed.

## Leave a goal running

By default, `/goal <objective>` starts work and keeps it going. For example,
you can leave this running in a RustBucket pane overnight.

```text
/goal Fix all parser regressions, run the full test suite, and report the results.
```

When the model finishes an answer and the goal is still active, RustBucket
starts a fresh turn. This repeats for as long as the work needs. There is
no goal turn count or time limit. The three-pass `rb.opt.turn.max_continuations`
limit applies to plugin hooks within a turn. Goal turns also have their own
trigger, separate from the hourly allowance for scheduled checks.

Keep RustBucket running and the machine awake. You can detach from tmux
and leave the pane running. Closing the session or restarting the daemon
ends automatic work. The saved goal remains available when you return.
Use `/goal resume` to restart it.

Each turn consumes model tokens and uses the session's usual permissions.
A tool that needs approval waits for an answer. Queued user messages take
priority. An interruption, an error, an empty response or a model limit
stops the run. Use `/goal pause` to leave the goal on hold.

When progress requires your input or an external change, the agent can
call `goal_block` to pause and record a reason. Check `/goal` for the
reason. For timed checks such as watching CI, use [a loop](loop.md).

## Choose reminders only

If you prefer the agent to wait after finishing an answer, set this in
`init.lua`.

```lua
rb.opt.goal.mode = "periodic"
```

In this mode the agent gets a reminder every eight model requests by
default, including follow-ups after tool calls. Use `rb.opt.goal.remind_every`
to change the interval. Set it to zero to disable periodic reminders.

## Reminders and display

The next model request after setting, resuming or updating a goal gets the
active objective. The first request after session resume or compaction gets
it again, even when periodic reminders are off. RustBucket refreshes the
system prompt separately at compaction. Goals use context notes, subject to
the normal `rb.opt.inject` size limits.

Periodic reminders and idle continuations use only the first 320 characters
of a long objective and point to `goal_get`.

In `init.lua`, these are the defaults.

```lua
rb.opt.goal = {
  enabled = true,
  mode = "idle", -- or "periodic" for reminders only
  remind_every = 8, -- 1 to 1000 requests, or 0 for no periodic reminders
  panel = true,
  segment = false,
}
```

The default layout shows up to three rows above the checklist and input. Use
`toggle_panel.goal` to toggle the panel. For a compact display, set
`panel = false` and `segment = true`. Move the `goal` segment with
`rb.ui.statusline.insert`. A [custom layout](ui.md#layouts) can place this
leaf wherever it needs it.

```lua
{ panel = "goal", height = 3, fit_content = true, optional = true }
```

For a custom renderer, `require("rb.ui.goal").current(state)` reads
`state.plugins.goal.current`. You can also call
`rb.ui.plugin_state("goal", "current")`. The value is nil or a table with
`text`, `status` (`active`, `paused` or `completed`) and an optional `reason`.
The module exports `prepare`, `render` and `segment` for reusing the stock UI.
