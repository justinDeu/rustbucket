-- The `text` item of an ask: what is typed is the answer. The input holds
-- the keys while the item's tab is in focus (a character takes them back
-- after Esc leaves it), Enter accepts the text and moves on, a multiline
-- item takes Shift-Enter and Alt-Enter as new lines. It has no option
-- rows, so no row hook serves it.

local kit = require("rb.ui.cards.ask.kit")

local M = {}

-- The value's lines, one row each, the cursor on the last while the input
-- holds the keys. An empty value shows the item's placeholder.
function M.rows(vm, ctx, at)
  local ui = vm.ui
  local item = vm.items[at]
  local text = ui.values[at] or ""
  local editing = ui.editing == "text"
  local lines = {}
  for line in text:gmatch("[^\n]+") do
    lines[#lines + 1] = line
  end
  if text == "" or #lines == 0 then
    local spans = {
      kit.span("  " .. (item.placeholder or "text"), "ui.question.source"),
    }
    if editing then
      spans[#spans + 1] = kit.span("▏", "ui.question.option.selected")
    end
    return { kit.row(spans) }
  end
  local out = {}
  for i, line in ipairs(lines) do
    local last = i == #lines
    local style = editing and last
      and "ui.question.option.selected"
      or "ui.question.field.value"
    out[#out + 1] = kit.row({
      kit.span("  " .. line .. (editing and last and "▏" or ""), style),
    })
  end
  return out
end

---Take one key for the `text` item `at`: characters type (and take the
---keys back after Esc left the input), Backspace deletes, Enter accepts
---the text, Shift-Enter and Alt-Enter start a new line of a multiline
---item. Esc leaves the input without answering. Returns the string
---`"done"` when the item asks to be accepted.
---@param vm table The view-model of the question.
---@param state table The card's state.
---@param at integer The item's place in the ask.
---@param key table The chord.
---@return string?
function M.key(vm, state, at, key)
  local ui = state.ui
  local item = vm.items[at]
  local k = key.key
  if k == "esc" then
    if ui.editing == "text" then
      ui.editing = nil
      kit.bump(state)
    end
    return nil
  end
  if k == "enter" then
    if item.multiline and (key.shift or key.alt) then
      ui.values[at] = (ui.values[at] or "") .. "\n"
      ui.errors[at] = nil
      ui.editing = "text"
      kit.bump(state)
      return nil
    end
    return "done"
  end
  if key.ctrl then
    return nil
  end
  if k == "backspace" then
    local text = ui.values[at] or ""
    ui.values[at] = text:sub(1, #text - 1)
  else
    local ch = kit.char_of(k, key)
    if ch == nil then
      return nil
    end
    ui.values[at] = (ui.values[at] or "") .. ch
    ui.editing = "text"
  end
  ui.errors[at] = nil
  kit.bump(state)
  return nil
end

return M
