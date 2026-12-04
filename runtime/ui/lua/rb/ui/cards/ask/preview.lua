-- The preview of the choice in focus: the option's `preview` text (or its
-- description when it has none), beside the list on a screen wide enough
-- for one, below it otherwise. It draws at most `preview.max_rows` rows
-- and scrolls with PageUp and PageDown.

-- `rb.ui.markdown` is the namespace the runtime registers and the markdown
-- component fills: its `rows` lays preview text out as line and spacer
-- nodes.
local md = rb.ui.markdown

local kit = require("rb.ui.cards.ask.kit")
local visible = require("rb.ui.visible")

local M = {}

---The text the option at list row `row` previews, when it has one: its
---`preview`, else its description. The Other row previews nothing.
---@param item table The ask item.
---@param row integer The list row in focus, 1-based.
---@return string|nil
function M.text_of(item, row)
  local option = (item.options or {})[row]
  if option == nil then
    return nil
  end
  return option.preview or option.description
end

---The preview's rows: the text laid out, capped at `preview.max_rows`, and
---a scroll hint when more waits.
---@param text string The preview text.
---@param ctx table The context, carrying the card's options.
---@param room integer The columns the preview draws in.
---@param ui table The card's state.
---@return table
function M.rows(text, ctx, room, ui)
  if text == nil or text == "" then
    return {}
  end
  local max_rows = ctx.opts.preview.max_rows
  local rows = md.rows(visible(text), room)
  local shown = math.min(#rows, max_rows)
  local from = math.min(ui.preview_scroll or 0, math.max(0, #rows - shown)) + 1
  local out = {}
  for i = from, math.min(#rows, from + shown - 1) do
    out[#out + 1] = rows[i]
  end
  if #rows > shown then
    out[#out + 1] = kit.row({
      kit.span(
        string.format("PgUp/PgDn %d/%d", math.min(#rows, from + shown - 1), #rows),
        "ui.question.preview"),
    })
  end
  return out
end

return M
