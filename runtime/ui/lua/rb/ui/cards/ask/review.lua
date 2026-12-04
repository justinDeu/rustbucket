-- The review tab of an ask: every item's answer as it stands, the whole
-- ask in one look before Enter submits it. Enter itself is the card's, not
-- this module's.

local kit = require("rb.ui.cards.ask.kit")

local M = {}

-- One entry as the review shows it: the labels of a list joined, yes or no
-- for a confirm, the text as typed — the Other word with its own text
-- after it.
local function answer_text(entry)
  if type(entry.answer) == "table" then
    local text = table.concat(entry.answer, ", ")
    if entry.other then
      return text .. ": " .. entry.other
    end
    return text
  end
  if type(entry.answer) == "boolean" then
    return entry.answer and "yes" or "no"
  end
  return tostring(entry.answer)
end

---The rows of the review tab: one row per item, its header and its answer
---(a dash while it has none), and the note under it when it carries one.
---@param vm table The view-model, dressed with `ui`.
---@param ctx table The context, carrying the card's options.
---@param entry_of function The card's entry builder, `entry_of(vm, ui, at)`.
---@return table
function M.rows(vm, ctx, entry_of)
  local ui = vm.ui
  local out = {}
  for at, item in ipairs(vm.items) do
    local entry = entry_of(vm, ui, at)
    local spans = { kit.span(item.header .. ": ", "ui.question.field.label") }
    if entry == nil then
      spans[#spans + 1] = kit.span("—", "ui.question.source")
    else
      spans[#spans + 1] = kit.span(answer_text(entry), "ui.question.field.value")
    end
    out[#out + 1] = kit.row(spans)
    if entry ~= nil and entry.note then
      out[#out + 1] = kit.row({
        kit.span("  " .. ctx.opts.text.note .. ": " .. entry.note, "ui.question.note"),
      })
    end
  end
  return out
end

return M
