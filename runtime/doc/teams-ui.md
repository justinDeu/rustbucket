# teams-ui

The `run_progress`, `team_messages`, `pipeline_progress` and `shared_context`
panels, and the renderers of the team and pipeline events.

This is a runtime component. It needs `ui` and goes off, quietly, when `ui` is
off. Its panels are building blocks for layouts of your own. No shipped layout
places them. They belong to the `sidebar` panel group. This `init.lua` puts the
team messages and the run progress in a column beside the transcript:

```lua
rb.ui.layout.replace('default', { root = {
  direction = 'vertical', children = {
    { direction = 'horizontal', grow = 1, children = {
      { panel = 'transcript', grow = 1, min_height = 5 },
      { direction = 'vertical', width = 38, children = {
        { panel = 'team_messages', grow = 1, min_height = 6 },
        { panel = 'run_progress', height = 7 },
      } },
    } },
    { panel = 'statusline', height = 1 },
    { panel = 'input', height = 7 },
  },
} })
```

No command toggles these panels. Bind a key to `toggle_panel.<id>` to hide
or show one that your layout places.

The renderers for `content.pipeline_event`, `content.agent_run_event`,
`content.shared_context_update` and `content.approval_request` have no block
type that reaches them yet. They stay with the teams runtime and are marked
unstable.

## The status line

This component draws nothing into the status line. The `team_status`
(`teams: N`, the teams that have members) and `pipeline_status` (`pipes: N`,
the pipelines that run) segments belong to the `ui` component and show in the
dim body color. What the teams do as they work is the transcript's to show,
through the renderers above, and the status line does not repeat it. See
[ui.md](ui.md#customizing-the-status-line) to hide or change either segment.

## Options

`rb.opt.teams_ui = { enabled = true }`.
