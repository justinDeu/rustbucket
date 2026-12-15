-- Shared by session commands and settings. The caller decides whether a
-- selection updates the live session, a plugin option or a saved default.
local M = {}

M.levels = { "off", "low", "medium", "high", "xhigh", "max" }

function M.effort(title, current, choose, inherit)
  local items, selected = {}, nil
  if inherit then
    items[1] = { label = "inherit", value = "inherit" }
    current = current or "inherit"
  end
  for _, level in ipairs(M.levels) do
    items[#items + 1] = { label = level, value = level }
  end
  for at, item in ipairs(items) do
    if item.value == current then
      item.detail, selected = "in use", at
    end
  end
  rb.ui.picker.open({
    title = title,
    items = items,
    selected = selected,
    presentation = { width = 40 },
    placement = "top",
    max_height = 12,
    on_select = function(item, ctx)
      if item.value == "inherit" then return choose(nil, ctx) end
      return choose(item.value, ctx)
    end,
  })
end

-- Each consumer supplies its own symbolic names. An explicit model always
-- goes through the same searchable provider catalog as /model.
function M.model(title, current, choices, choose)
  local selected
  local qualified = type(current) == "string" and current:find("/", 1, true)
  for at, item in ipairs(choices) do
    if item.value == current or (not item.value and not item.action and qualified) then
      selected = at
    end
  end
  rb.ui.select(choices, {
    prompt = title, selected = selected,
    format_item = function(item) return { text = item.label, detail = item.detail } end,
  }, function(item)
    if not item then return end
    if item.action then
      item.action()
    elseif item.value then
      choose(item.value)
    else
      rb.ui.pickers.open("model", {
        title = title, chosen = current,
        on_choose = function(model) choose(model.provider .. "/" .. model.name) end,
      })
    end
  end)
end

return M
