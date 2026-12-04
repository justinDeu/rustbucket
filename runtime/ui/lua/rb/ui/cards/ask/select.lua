-- The `select` item of an ask: one of its options is the answer — the row
-- in focus, the recommended one to start. A digit picks a numbered row,
-- Enter and Space accept it and move on, the Other row opens its own input
-- first. Every option row goes through the `question.option` hook, keyed
-- `select`.

local kit = require("rb.ui.cards.ask.kit")

local M = {}

-- The option row the card ships: the pointer, the radio of the answer, the
-- number, the label, and the star on the recommended choice.
local function builtin_option(held, ctx)
  local glyphs = ctx.opts.glyphs
  local style = held.selected
    and "ui.question.option.selected"
    or "ui.question.option"
  local spans = {
    kit.span(held.selected and "› " or "  ", style),
    kit.span(held.selected and glyphs.radio_on or glyphs.radio_off, style),
    kit.span(" " .. held.number .. ".", "ui.question.option.number"),
    kit.span(" " .. held.label, style),
  }
  if held.recommended then
    spans[#spans + 1] =
      kit.span(" " .. glyphs.recommended, "ui.question.option.recommended")
  end
  return kit.row(spans)
end

-- The Other row: a choice of one's own, with the text it carries once it
-- has some, and the input's cursor while it is typed.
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
    kit.span(held.selected and glyphs.radio_on or glyphs.radio_off, style),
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

---Take one key for the `select` item `at`: the arrows and j/k move the
---focus, a digit picks a numbered row, Enter and Space accept the row in
---focus (the Other row opens its input first), n opens the note. Returns
---the string `"done"` when the item asks to be accepted.
---@param vm table The view-model of the question.
---@param state table The card's state.
---@param at integer The item's place in the ask.
---@param key table The chord.
---@return string?
function M.key(vm, state, at, key)
  local ui = state.ui
  local item = vm.items[at]
  local count = kit.rows_of(item)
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
  elseif #k == 1 and k >= "1" and k <= "9" then
    local picked = tonumber(k)
    if picked <= #(item.options or {}) then
      ui.selected[at] = picked
      moved()
    end
  elseif k == "enter" or k == "space" then
    local other_row = item.allow_other and #(item.options or {}) + 1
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
