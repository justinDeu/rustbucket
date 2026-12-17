-- Focus layout: chrome-free writing mode, the transcript and the input.
-- Drops the checklist and the status line. The input grows as in `default`.

rb.ui.layout.register("focus", {
  root = {
    direction = "vertical",
    children = {
      { panel = "transcript", grow = 1, min_height = 5 },
      { panel = "config_hint", height = 1, fit_content = true, optional = true },
      { panel = "input", height = 3, measure = [[function(s)
        return math.min(10, s.input.visual_rows) + s.input.frame_rows
      end]] },
    },
  },
})
