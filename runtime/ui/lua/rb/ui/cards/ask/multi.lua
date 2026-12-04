-- The `multi` item of an ask: any of its options checked is the answer,
-- and there must be one. Space toggles the row in focus (the Other row
-- opens its input when it is checked with no text), Enter accepts what is
-- checked and moves on, n opens the note. Every option row goes through
-- the `question.option` hook, keyed `multi`.

local kit = require("rb.ui.cards.ask.kit")

local M = {}

-- The option row the card ships: the pointer, the checkbox, the number,
-- the label, and the star on the recommended choice.
local function builtin_option(held, ctx)
  local glyphs = ctx.opts.glyphs
  local style = held.selected
    and "ui.question.option.selected"
    or "ui.question.option"
  local spans = {
    kit.span(held.selected and "› " or "  ", style),
    kit.span(held.checked and glyphs.check_on or glyphs.check_off, style),
    kit.span(" " .. held.number .. ".", "ui.question.option.number"),
    kit.span(" " .. held.label, style),
  }
  if held.recommended then
    spans[#spans + 1] =
      kit.span(" " .. glyphs.recommended, "ui.question.option.recommended")
  end
  return kit.row(spans)
end

-- The Other row: a choice of one's own, checked like the rest, with the
-- text it carries once it has some, and the input's cursor while it is
-- typed.
local function builtin_other(held, ctx)
  local glyphs = ctx.opts.glyphs
  local style = held.selected
    and "ui.question.option.selected"
    or "ui.question.other"
  local label = held.label
  if held.editing then
    label = label .. ": " .. held.text .. "▏"
  elseif held.text ~= "" then
    label = label .. ": " .. held.text
  end
  return kit.row({
    kit.span(held.selected and "› " or "  ", style),
    kit.span(held.checked and glyphs.check_on or glyphs.check_off, style),
    kit.span(" " .. label, style),
  })
end

---The rows of item `at`: its options, and the Other row when it takes one.
---@param vm table The view-model, dressed with `ui`.
---@param ctx table The hook wrapper's context, carrying the card's options.
---@param at integer The item's place in the ask.
---@param room integer The columns the list draws in.
---@return table
function M.rows(vm, ctx, at, room)
  local ui = vm.ui
  local item = vm.items[at]
  local out = {}
  for index, option in ipairs(item.options or {}) do
    local held = {
      v = 1,
      kind = "model",
      item = at,
      type = item.type,
      label = option.label,
      description = option.description,
      preview = option.preview,
      number = index,
      selected = ui.selected[at] == index,
      checked = ui.checked[at][index] == true,
      recommended = option.recommended == true,
    }
    local drawn = kit.option_row(held, ctx, room, builtin_option)
    if drawn then
      out[#out + 1] = drawn
    end
  end
  if item.allow_other then
    local row_at = #(item.options or {}) + 1
    local held = {
      v = 1,
      kind = "model",
      item = at,
      type = item.type,
      label = ctx.opts.text.other,
      number = row_at,
      selected = ui.selected[at] == row_at,
      checked = ui.checked[at][row_at] == true,
      other = true,
      text = ui.other_text[at] or "",
      editing = ui.editing == "other" and ui.selected[at] == row_at,
    }
    local drawn = kit.option_row(held, ctx, room, builtin_other)
    if drawn then
      out[#out + 1] = drawn
    end
  end
  return out
end

---Take one key for the `multi` item `at`: the arrows and j/k move the
---focus, Space toggles the row in focus, Enter accepts what is checked
---(the Other row opens its input first), n opens the note. Returns the
---string `"done"` when the item asks to be accepted.
---@param vm table The view-model of the question.
---@param state table The card's state.
---@param at integer The item's place in the ask.
---@param key table The chord.
---@return string?
function M.key(vm, state, at, key)
  local ui = state.ui
  local item = vm.items[at]
  local options = item.options or {}
  local count = kit.rows_of(item)
  local other_row = item.allow_other and #options + 1 or nil
  local k = key.key
  local function moved()
    ui.errors[at] = nil
    kit.bump(state)
  end
  if k == "down" or k == "j" then
    ui.selected[at] = (ui.selected[at] or 1) % count + 1
    moved()
  elseif k == "up" or k == "k" then
    ui.selected[at] = ((ui.selected[at] or 1) - 2) % count + 1
    moved()
  elseif k == "space" then
    local row = ui.selected[at] or 1
    if other_row ~= nil and row == other_row then
      if ui.checked[at][row] then
        ui.checked[at][row] = nil
      else
        ui.checked[at][row] = true
        if kit.trim(ui.other_text[at]) == "" then
          ui.editing = "other"
        end
      end
    elseif ui.checked[at][row] then
      ui.checked[at][row] = nil
    else
      ui.checked[at][row] = true
    end
    moved()
  elseif k == "enter" then
    if other_row ~= nil and ui.selected[at] == other_row
      and kit.trim(ui.other_text[at]) == ""
    then
      ui.editing = "other"
      moved()
    else
      return "done"
    end
  elseif k == "n" then
    ui.editing = "note"
    moved()
  end
  return nil
end

return M
