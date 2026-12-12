-- The `text` item of an ask: what is typed is the answer. The input holds
-- the keys while the item's tab is in focus (a character takes them back
-- after Esc leaves it), Enter accepts the text and moves on, a multiline
-- item takes Shift-Enter and Alt-Enter as new lines. It has no option
-- rows, so no row hook serves it.

local kit = require("rb.ui.cards.ask.kit")

local M = {}

-- The answer's box: the value wrapped to the box's width as the main input
-- wraps, the cursor at its end while the input holds the keys. The box
-- starts `input.min_rows` rows tall, grows with the text up to
-- `input.max_rows`, and past that scrolls to keep the cursor's row in view.
-- An empty value shows the item's placeholder.
function M.rows(vm, ctx, at, room)
  local ui = vm.ui
  local item = vm.items[at]
  local opts = ctx.opts
  local editing = ui.editing == "text"
  -- The border takes two columns, its padding two more.
  local inner = math.max(1, room - 4)
  local rows = kit.input_rows(ui.values[at] or "", inner, {
    prefix = "",
    style = "ui.question.field.value",
    placeholder = item.placeholder or "text",
    placeholder_style = "ui.question.source",
    cursor = editing,
    min_rows = opts.input.min_rows,
    max_rows = opts.input.max_rows,
  })
  -- A card takes whatever room the ask card has left over, so the box is
  -- pinned to its own height and the spare room falls under it.
  return {
    {
      kind = "vstack",
      constraints = { "fixed:" .. (#rows + 2), "grow:1" },
      children = {
        {
          kind = "card",
          border = "rounded",
          style = editing and "ui.question.title" or "ui.question.border",
          padding = { 0, 1, 0, 1 },
          children = rows,
        },
        { kind = "spacer", height = 0 },
      },
    },
  }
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
