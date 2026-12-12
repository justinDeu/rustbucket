-- A transient, read-only result above the composer. The panel owns no
-- transcript rows, so showing and hiding it leaves the scroll anchor intact.
local M = {}

function M.prepare(ctx)
  local rows = {}
  local value = ctx.state and ctx.state.recap
  local width = (ctx.area and ctx.area.width) or 80
  if type(value) == "string" and value ~= "" and width >= 22 then
    local room = width - 10
    local lines = rb.ui.text.wrap_plain(rb.ui.visible(value), room)
    for i = 1, math.min(2, #lines) do
      local text = lines[i]
      if i == 2 and #lines > 2 then
        text = rb.ui.text.ellipsize(text .. " " .. lines[3], room)
      end
      rows[i] = {
        kind = "line",
        spans = {
          { text = i == 1 and "  Recap   " or "          ", style = "ui.accent" },
          { text = text, style = "ui.muted" },
        },
      }
    end
  end
  return #rows, function() return { kind = "vstack", children = rows } end
end

rb.ui.panel.register("recap", {
  group = "status",
  description = "An idle recap of the completed turn",
  prepare = M.prepare,
  render = function(ctx)
    local _, draw = M.prepare(ctx)
    return draw()
  end,
})

return M
