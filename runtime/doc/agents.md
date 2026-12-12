# agents

The default agent catalog (`explore`, `planner`, `executor`, `reviewer`,
`verifier`, `writer`, `quick_task`, `fork`), the team templates (`solo`,
`implementation`, `research-plan`, `review-only`) and the pipelines
(`explore-plan`, `implementation-review`, `parallel-review`).

This is a runtime component. It always loads, after `permissions`, because the
agents name permission modes.

Each module (`rb.agents.catalog`, `rb.agents.team_templates`,
`rb.agents.pipelines`) returns `{ names }`.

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
