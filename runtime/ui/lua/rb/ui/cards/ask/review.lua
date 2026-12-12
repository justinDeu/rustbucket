-- The review tab of an ask: every item's answer as it stands, the whole
-- ask in one look before Enter submits it. Enter itself is the card's, not
-- this module's.

local kit = require("rb.ui.cards.ask.kit")
local visible = require("rb.ui.visible")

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
---A long answer or note wraps under its header, indented past it.
---@param vm table The view-model, dressed with `ui`.
---@param ctx table The context, carrying the card's options.
---@param entry_of function The card's entry builder, `entry_of(vm, ui, at)`.
---@param room integer The columns the tab draws in.
---@return table
function M.rows(vm, ctx, entry_of, room)
  local ui = vm.ui
  local out = {}
  for at, item in ipairs(vm.items) do
    local entry = entry_of(vm, ui, at)
    local label = item.header .. ": "
    local indent = string.rep(" ", rb.ui.text.width(label))
    if entry == nil then
      out[#out + 1] = kit.row({
        kit.span(label, "ui.question.field.label"),
        kit.span("—", "ui.question.source"),
      })
    else
      local lines = rb.ui.text.wrap_input(
        visible(answer_text(entry)), math.max(1, room - #indent))
      for i, line in ipairs(lines) do
        out[#out + 1] = kit.row({
          kit.span(i == 1 and label or indent, "ui.question.field.label"),
          kit.span(line, "ui.question.field.value"),
        })
      end
    end
    if entry ~= nil and entry.note then
      out[#out + 1] = kit.stack(kit.input_rows(entry.note, room, {
        prefix = "  " .. ctx.opts.text.note .. ": ",
        style = "ui.question.note",
      }))
    end
  end
  return out
end

return M
