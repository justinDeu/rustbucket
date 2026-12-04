-- The `confirm` item of an ask: yes or no, a switch on the card. y and n
-- answer it, Space and the arrows flip the switch, Enter accepts what is
-- set and moves on. It has no option rows, so no row hook serves it.

local kit = require("rb.ui.cards.ask.kit")

local M = {}

---The row of item `at`: the y and n sides of the switch, the set side on.
---@param vm table The view-model, dressed with `ui`.
---@param ctx table The context, carrying the card's options.
---@param at integer The item's place in the ask.
---@return table
function M.rows(vm, ctx, at)
  local ui = vm.ui
  local glyphs = ctx.opts.glyphs
  local value = ui.values[at]
  local function side(key_name, label, on)
    return {
      kit.span(key_name .. " ", "ui.question.option.number"),
      kit.span(
        on and glyphs.switch_on or glyphs.switch_off,
        on and "ui.question.switch.on" or "ui.question.switch.off"),
      kit.span(" " .. label, on and "ui.question.option.selected" or "ui.question.option"),
    }
  end
  local spans = { kit.span("  ", nil) }
  for _, part in ipairs(side("y", "yes", value == true)) do
    spans[#spans + 1] = part
  end
  spans[#spans + 1] = kit.span("   ", nil)
  for _, part in ipairs(side("n", "no", value == false)) do
    spans[#spans + 1] = part
  end
  return { kit.row(spans) }
end

---Take one key for the `confirm` item `at`: y and n set the answer, Space
---and the arrows flip it, Enter accepts what is set. Returns the string
---`"done"` when the item asks to be accepted.
---@param vm table The view-model of the question.
---@param state table The card's state.
---@param at integer The item's place in the ask.
---@param key table The chord.
---@return string?
function M.key(vm, state, at, key)
  local ui = state.ui
  local k = key.key
  if k == "y" then
    ui.values[at] = true
  elseif k == "n" then
    ui.values[at] = false
  elseif k == "space" or k == "left" or k == "right" then
    ui.values[at] = not ui.values[at]
  elseif k == "enter" then
    return "done"
  else
    return nil
  end
  ui.errors[at] = nil
  kit.bump(state)
  return nil
end

return M
