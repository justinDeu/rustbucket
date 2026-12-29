-- Public render helpers for layouts that use the session's current goal.
local visible = require("rb.ui.visible")
local M = {}

function M.current(state)
  local plugin = state.plugins and state.plugins.goal
  return plugin and plugin.current
end

local function label(goal)
  if goal.status == "completed" then return "✓ Goal", "status.ok" end
  if goal.status == "paused" then return "Paused goal", "body.dim" end
  return "Goal", "ui.accent"
end

function M.segment(state)
  local goal = M.current(state)
  if not goal then return end
  local title, style = label(goal)
  return { text = title .. " · " .. rb.ui.text.ellipsize(visible(goal.text), 32), style = style }
end

function M.prepare(ctx)
  local goal = M.current(ctx.state)
  local rows = {}
  if goal then
    local title, style = label(goal)
    local width = math.max(1, ctx.area.width)
    local height = math.min(2, ctx.max_height or 2)
    local prefix = title .. "  "
    local lines = rb.ui.text.wrap({
      { text = prefix, style = style },
      { text = visible(goal.text), style = goal.status == "active" and "body" or "body.dim" },
    }, width)
    for i = 1, math.min(#lines, height) do
      local spans = lines[i]
      if i == height and #lines > height then
        local text = ""
        for _, span in ipairs(spans) do text = text .. span.text end
        spans = { { text = rb.ui.text.ellipsize(text .. " …", width), style = style } }
      end
      rows[i] = { kind = "line", spans = spans }
    end
  end
  return #rows, function() return { kind = "vstack", children = rows } end
end

function M.render(ctx)
  local _, draw = M.prepare(ctx)
  return draw()
end

return M
