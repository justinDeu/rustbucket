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
  return { text = title .. " · " .. rb.ui.text.ellipsize(visible(goal.text):gsub("%s+", " "), 32), style = style }
end

function M.prepare(ctx)
  local goal = M.current(ctx.state)
  local rows = {}
  if goal then
    local title, style = label(goal)
    local width = math.max(1, ctx.area.width)
    local height = math.min(3, ctx.max_height or 3)
    local prefix = " ▌ " .. title .. "  "
    if rb.ui.text.width(prefix) + 8 > width then prefix = width >= 4 and "▌ " or "" end
    local indent = rb.ui.text.width(prefix)
    local body = goal.status == "active" and "body" or "body.dim"
    local room = width - indent
    local lines = rb.ui.text.wrap({
      { text = visible(goal.text):gsub("\t", "    "), style = body },
    }, room)
    for i = 1, math.min(#lines, height) do
      local text = ""
      for _, span in ipairs(lines[i]) do text = text .. span.text end
      local more = i == height and #lines > height
      local hint = more and (room >= 20 and "  … /goal" or "…") or ""
      local available = room - rb.ui.text.width(hint)
      rows[i] = { kind = "line", spans = {
        { text = prefix, style = style },
        { text = available > 0 and rb.ui.text.ellipsize(text, available) or "", style = body },
        { text = hint, style = "body.dim" },
      } }
      if i == 1 and indent > 2 then prefix = " ▌" .. string.rep(" ", indent - 2) end
    end
  end
  return #rows, function() return { kind = "vstack", children = rows } end
end

function M.render(ctx)
  local _, draw = M.prepare(ctx)
  return draw()
end

return M
