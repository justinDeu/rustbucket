# agents

The default agent catalog (`explore`, `planner`, `executor`, `reviewer`,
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

When a headless client such as `rustbucket run` owns the input, the default
is foreground for both new and resumed children. A one-shot run closes its
session after the lead replies. If you explicitly use `"background": true`,
collect the result before the lead finishes or closing the session will
cancel the child. A read-only viewer leaves the owner's default unchanged.

In “start a Luna agent to find the parser”, Luna selects an available
model. The lead checks `list_models` and selects a role such as `explore`
for the search. The role controls the child's instructions and permissions.
The model can have a different name. Specify the provider and exact model
to distinguish several matches.

## Options

`rb.opt.agents = { enabled = true }`. Set `rb.opt.agents.enabled = false` to
drop the default agents, team templates and pipelines.

Change an agent from `init.lua`:

```lua
rb.agents.patch("explore", { model = { max_tokens = 16384 } })
```

`executor`, `verifier`, `writer` and `quick_task` inherit the parent's
permission mode. Under `dangerous`, their ordinary tool calls need no approval;
under `regular`, writes and shell commands still ask. `explore`, `planner`
and `reviewer` keep `plan` mode. All retain the parent's permission veto.
An explicit agent mode or spawn mode can tighten, not loosen, the parent.

To require approvals from an executor even when its parent uses `dangerous`:

```lua
rb.agents.patch("executor", { permission = { mode = "regular" } })
```

`fork` is the fork agent: a child that continues the parent's context on a
side task instead of starting fresh. It sets no prompt, tools or model of its
own, and `rb.opt.spawn.fork_max_context` (default 0.6) bounds when a session
may start one.

`rb.opt.spawn.max_live` limits the number of children starting or running
across the session's entire tree. Concurrent launches share this limit,
including multiple calls in one reply. A refused launch frees its slot.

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
