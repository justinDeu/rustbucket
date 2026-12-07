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
