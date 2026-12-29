-- Optional panel and statusline segment. Custom layouts can also read
-- state.plugins.goal.current directly.
local goal = require("rb.ui.goal")

rb.ui.tool_label.set("goal_get", "Read goal")
rb.ui.tool_label.set("goal_set", "Propose goal")
rb.ui.tool_label.set("goal_complete", "Complete goal")
rb.ui.tool_label.set("goal_block", "Pause goal")
rb.ui.statusline.segment("goal", { render = goal.segment })

rb.plugin.setup(function(opts)
  if opts.panel then
    rb.ui.panel.register("goal", {
      group = "sidebar", description = "Session goal",
      prepare = goal.prepare, render = goal.render,
    })
  end
  if opts.segment then rb.ui.statusline.insert("default", "center", "goal") end
  rb.ui.on("server.event", function()
    rb.ui.request("goal", "sync", {}, { on_reply = function() end })
  end, { types = { "SessionRewound" } })
end)
