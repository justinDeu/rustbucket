-- A transient, read-only result in the footer. The panel owns no
-- transcript rows, so showing and hiding it leaves the scroll anchor intact.
local M = {}

-- The default layout already has this row. Keep the permission mode
-- visible, and leave the normal status line alone if the excerpt cannot fit.
function M.footer(state, width)
  local mode = rb.ui.statusline.segment_render("permission_mode", state)
  local label = "Recap  "
  local room = width - #label - (mode and rb.ui.text.width(mode.text) + 2 or 0)
  if room < 16 then return end
  local excerpt = rb.ui.text.ellipsize(rb.ui.visible(state.recap):gsub("%s+", " "), room)
  local spans = {
    { text = label, style = "ui.accent" },
    { text = excerpt, style = "ui.muted" },
  }
  if mode then
    spans[#spans + 1] = { text = string.rep(" ", room + 2 - rb.ui.text.width(excerpt)) }
    spans[#spans + 1] = mode
  end
  return { kind = "line", style = "ui.statusline.bg", spans = spans }
end

-- Custom layouts may still choose a separate, two-row panel.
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
