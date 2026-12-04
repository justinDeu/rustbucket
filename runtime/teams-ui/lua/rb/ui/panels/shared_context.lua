-- Shared-context panel — renders the shared context key/value store.

local encode_value = require("rb.util.tbl").inspect

rb.ui.panel.register("shared_context", {
  group = "sidebar",
  description = "Shared context entries",

  render = function(ctx)
    local state = ctx.state or {}
    local entries = (state.shared_context and state.shared_context.entries) or {}
    local rows = {}

    for key, entry in pairs(entries) do
      local value = entry.value or entry
      local value_text
      if value == nil then
        value_text = "(nil)"
      elseif type(value) == "table" then
        value_text = encode_value(value)
      else
        value_text = tostring(value)
      end

      rows[#rows + 1] = {
        kind = "line",
        spans = {
          { text = key .. " ", style = "context.entry.key" },
          { text = "= ", style = "body.dim" },
          { text = value_text, style = "context.entry.value" },
        },
      }
    end

    if #rows == 0 then
      rows[#rows + 1] = {
        kind = "text",
        text = "No shared context.",
        style = "body.dim",
      }
    end

    return {
      kind = "card",
      border = "rounded",
      title = "context",
      style = "panel.sidebar",
      children = rows,
    }
  end,
})
