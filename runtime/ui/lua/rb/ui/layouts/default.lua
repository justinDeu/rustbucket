-- Default layout, top to bottom: the transcript, the goal, the todo checklist while the
-- model keeps one, the input box and the status line under it. The input
-- grows with what is typed, to ten text rows. The child agents are listed
-- under the status line.
--
-- The `goal`, `todo` and `agent_list` panels report their own row count
-- (`fit_content`), so they take no rows while they have nothing to show. A
-- user layout places the `agents` and team panels where it wants them.

rb.ui.layout.register("default", {
  root = {
    direction = "vertical",
    children = {
      { panel = "transcript", grow = 1, min_height = 5 },
      { panel = "goal", height = 2, fit_content = true, optional = true },
      { panel = "todo", height = 7, fit_content = true, optional = true },
      { panel = "config_hint", height = 1, fit_content = true, optional = true },
      { panel = "input", height = 3, measure = [[function(s)
        return math.min(10, s.input.visual_rows) + s.input.frame_rows
      end]] },
      { panel = "statusline", height = 1 },
      { panel = "agent_list", height = 6, fit_content = true, optional = true },
    },
  },
})
