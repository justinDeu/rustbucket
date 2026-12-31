# agents

The default agent catalog (`general`, `explore`, `planner`, `executor`, `reviewer`,
`verifier`, `writer`, `quick_task`, `fork`), the team templates (`solo`,
`implementation`, `research-plan`, `review-only`) and the pipelines
(`explore-plan`, `implementation-review`, `parallel-review`).

This is a runtime component. It always loads, after `permissions`, because the
agents name permission modes.

Each module (`rb.agents.catalog`, `rb.agents.team_templates`,
`rb.agents.pipelines`) returns `{ names }`.

## Starting and interrupting work

In an interactive session, `spawn` runs in the background by default, including a
resume. The reply gives a `spawn_id` and alias. The parent can keep working
and take input. A completion notice carries the child's result into the
next request or wakes an idle parent. A `wait` that returns the result
first consumes that notice.

Use `wait` or `"background": false` only when the next step needs the
result. Esc in the parent interrupts its turn and leaves the child working
in the background. A user steer or a child's `steer` or `queue` message
releases a foreground wait so the parent can respond. A passive message
stays deferred. Queued user input runs in the next turn. To stop a child, cancel it in
`/agents` or use `spawn_cancel`. Closing the session stops its children.
Nested spawns run in the foreground and end with their parent.

An agent with shell access can start a server, watcher or build with
`run_in_background = true`, including in its own worktree. The bundled
shell roles can read output with `job_output` and stop their own jobs with
`job_kill`. Jobs stop when the child finishes or is cancelled. A resumed
child starts with no running jobs from the previous run.

When a headless client such as `rustbucket run` owns the input, the default
is foreground for both new and resumed children. A one-shot run closes its
session after the lead replies. If you explicitly use `"background": true`,
collect the result before the lead finishes or closing the session will
cancel the child. A read-only viewer leaves the owner's default unchanged.

In “start a Luna agent to find the parser”, Luna selects an available
model. The lead checks `list_models` and uses the default `general`
role unless a specific role is requested. The role controls the child's instructions and permissions.
The model can have a different name. Specify the provider and exact model
to distinguish several matches.

## Messaging between independent sessions

Open RustBucket in separate terminals on the same daemon. For example, name
one session with `/rename parser` and tell another, “Ask the parser session to
review my API changes and report back here.” You can keep working in each
terminal. Each session keeps its own transcript and tool permissions.

The agent uses `agent_sessions` to find live interactive sessions in the same
working directory and already approved peers. Results show IDs and names you
assigned. To coordinate across worktrees, give the agent the other session's
ID from `/peers`.

The first `agent_send` asks the sending session’s input owner to allow two-way
messaging. Only after that approval does the other owner see the request.
Both see the first message. Either can decline, and each question expires in
five minutes. A grant covers only those two live top-level sessions. It ends
when an owner disconnects, a session closes or the daemon restarts.

- `/peers` shows your ID, approvals and remaining message allowances.
- `/peers revoke <session-id>` or `/peers revoke all` ends permission for future
  sends. Previously accepted messages can still arrive.
- Each pair can exchange eight messages total before a fresh user message in
  either session is required. Automatic replies do not replenish the allowance.
- The receiving agent sees labeled, untrusted context. A message cannot
  approve a tool call. This limits native routing. Processes with unrestricted
  shell access as the same OS user still share that user's access.

The same `agent_send` tool addresses a parent (`kind = "parent"`), an owned
descendant (`kind = "run"` with `run_id`) or a peer
(`kind = "session"` with `session_id`). Delivery modes `queue` and `steer` can
wake an idle peer. `passive` defers the message until a later turn. Reusing
the same `action_id` for the same message returns its receipt. Check delivery
with `agent_message_status`. Delivery records that the model received context.
Ask the peer to send a reply when its work is complete.

## Options

`rb.opt.agents = { enabled = true }`. Set `rb.opt.agents.enabled = false` to
drop the default agents, team templates and pipelines.

Bundled agents use the selected model’s catalog output limit, including
reasoning tokens. Set `rb.opt.models.max_output_tokens` to choose a default
or override a role in `init.lua`. The model’s known maximum still applies.

```lua
rb.agents.patch("explore", { model = { max_tokens = 16384 } })
```

Omit the role in `spawn({"task":"Fix the parser"})` for a `general` worker.
It can use all applicable child tools, including skills, plugin tools,
file edits, shell jobs and web fetch. `executor` and `quick_task` also inherit
the available tools. For an explicit specialist role the spawn description
lists its tool policy. Every bundled role can load skills when the parent can.
All roles inherit the parent's mode and respect its veto. Lead-only tools,
disabled tools and limits on nested delegation still apply.
The investigation roles omit file editing tools and instruct the child to
leave files alone. A project inspection command runs through the same shell
rules as the parent's. In `regular` it asks for approval. In `dangerous`
shell commands can change files without asking, so these roles do not
guarantee read-only access. A parent in `plan` still restricts its children.

To require approvals from an executor even when its parent uses `dangerous`:

```lua
rb.agents.patch("executor", { permission = { mode = "regular" } })
```

`fork` is the fork agent: a child that continues the parent's context on a
side task instead of starting fresh. It sets no prompt, tools or model of its
own, and `rb.opt.spawn.fork_max_context` (default 0.6) bounds when a session
may start one.

### Depth and turn limits

```lua
rb.opt.spawn = { max_depth = 3, max_turns = 100 }
```

These are the defaults. The main session is at depth zero. Set `max_depth`
to zero to disable spawning. A role's own allow list and depth can further
restrict delegation. An executor can delegate implementation work down to
the configured depth.

Each in-process child run, including a resume, starts with 100 turns by
default. A turn is one assistant response and all the tool calls it makes.
Parallel tool calls share that turn. Retries and context compaction cost no
turns. Approval, steering and queued messages keep the current count.
A role's `limits.max_turns` can lower the allowance.

A final answer on the last allowed turn succeeds. If more work is needed,
the last tool batch finishes and the parent receives a failed result that
names `max_turns`, the limit and the child's ID. A message that arrived
too late for another turn stays in the transcript for a resume.

A background child's final report arrives in the parent session with the
same per-result allowance as a tool (`rb.opt.tools.max_result_chars`,
30,000 characters by default, including the envelope). Longer reports
include a path to the full text for `read_file`. Reports do not consume
the budget for ordinary injected notes.

The model can call `agent_transcript` with a descendant's `spawn_id` or
a direct child's alias to inspect saved messages, tool calls, results and
errors during or after a run. The result includes a `running` flag and the
latest 20 saved messages by default. Disabling new spawns keeps existing
transcripts accessible to the main session.
Set `limit` from 1 to 50 and pass `next_before` back as `before` for older
pages. Private reasoning and system prompts are omitted. The parent can
resume the child with its history or give a new agent the relevant context
in its task.

Shared children have no count limit by default. A positive `max_live`
limits children starting or running in one tree. Isolated workspaces
have a separate `max_worktrees` limit. Configure simultaneous model
requests [on the provider](providers.md) to share a limit across all
sessions using that provider.

## Delegating on a Git branch

Use `isolation = "project_worktree"` to let a child edit, commit and open a
merge request on its own branch. Enable this in `init.lua` for projects you
trust. It allows `spawn` to create Git branches and worktrees. Each child's
tool calls still use the usual permission checks.

```lua
rb.opt.spawn = { isolation = { project_worktrees = true } }
-- Optional. Use a branch for every executor by default.
rb.agents.patch("executor", { isolation = "project_worktree" })
```

For one task, ask the lead to call `spawn` with
`{"agent":"executor","task":"Fix the parser","isolation":"project_worktree"}`.
Start the parent at the root of a Git checkout with a commit. Plan mode and
children already in an isolated workspace cannot start a project worktree.

The child checks out `rustbucket/<child-session-id>` from the parent's
committed HEAD. Changes in the parent's index or working files stay in the
parent. This includes untracked files and ignored build directories. The
child's file tools can read the original checkout and write in the new
one. Shell commands can still reach the original checkout. Both checkouts
share refs, remotes and Git configuration.

In `/agents`, select a run marked `git` to see its branch. The spawn
result includes the checkout path, branch, starting commit and changes.
Resume the child to continue on that branch. Moving the checkout or
switching its branch prevents the session from resuming there. Use Git to
commit, push and merge the changes. RustBucket never merges or deletes
the branch. `spawn_apply` and discard apply only to private
`isolation = "worktree"` snapshots. Shared spawns keep working in the
parent's workspace.

Both kinds of isolated checkout count toward `rb.opt.spawn.max_worktrees`
(default 4). Deleting a session removes a verified clean project checkout.
If it contains local changes, untracked or ignored files, or cannot be
verified, RustBucket leaves it in place. Run `git worktree list` at the
project root to find it, then inspect and save any work before using
`git worktree remove <path>`.
