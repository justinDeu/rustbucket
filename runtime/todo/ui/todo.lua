local todo = require("rb.ui.todo")
local agents = require("rb.ui.agents")

rb.ui.tool_label.set("todo_write", "Todo")

-- The call's card in the transcript, as a `tool.call` hook of the tool
-- surface. A card that cannot draw (a call still streaming, or a hook that
-- failed) leaves the built-in one; a surface a user's files replaced
-- entirely leaves it too.
pcall(rb.ui.hook.set, "tool.call", todo.render_call, { key = "todo_write" })

rb.ui.statusline.segment("todo", { render = todo.render_segment })

rb.ui.panel.register("agents", {
  group = "sidebar",
  description = "Child agents of this session",
  render = agents.render,
})

rb.ui.command.register("todo", {
  description = "Open the model's todo list",
  group = "Tools",
  palette = true, during_turn = "run", slash = true, args = {},
  run = function()
    todo.open_view()
  end,
})

rb.plugin.setup(function(opts)
  -- The default layout places the panel above the input and skips it while
  -- it is not registered.
  if opts.panel ~= false then
    rb.ui.panel.register("todo", {
      group = "sidebar",
      description = "The model's todo list",
      prepare = todo.prepare_panel,
      render = todo.render_panel,
    })
  end
  if opts.segment == true then
    rb.ui.statusline.insert("default", "center", "todo")
  end
  if opts.tool ~= false then
    todo.sync_after_rewind()
  end
end)
