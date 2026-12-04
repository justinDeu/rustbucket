-- What every part of the ask card draws and answers with: the node
-- primitives, the word an Other answer carries, and the row hook wrapper.
-- It requires only `rb.ui.visible`, so the card's modules and its item
-- files share it without a cycle.

local visible = require("rb.ui.visible")

local M = {}

-- The word an Other answer carries (`rb_schema::question::OTHER`): the
-- engine checks the label, the card sends the word.
M.OTHER = "Other"

function M.span(text, style)
  local out = { text = visible(text) }
  if style then
    out.style = style
  end
  return out
end

function M.row(spans, style)
  local out = { kind = "line", spans = spans }
  if style then
    out.style = style
  end
  return out
end

function M.blank_row()
  return { kind = "spacer", height = 1 }
end

-- `text` without the space at either end.
function M.trim(text)
  return (text or ""):match("^%s*(.-)%s*$")
end

-- The character a chord types, SHIFT folded in as the terminal does (a
-- typed capital is its lowercase key plus the bit); nil when the chord
-- types nothing. One character, not one byte: a typed letter of any script
-- lands in the text.
function M.char_of(k, key)
  if key.ctrl or key.alt then
    return nil
  end
  if k == "space" then
    return " "
  end
  if utf8.len(k) == 1 then
    return key.shift and k:upper() or k
  end
  return nil
end

-- How many rows the item's list holds: its options, plus the Other row
-- when it takes one.
function M.rows_of(item)
  return #(item.options or {}) + (item.allow_other and 1 or 0)
end

function M.bump(state)
  state.rev = state.rev + 1
end

-- One option row through its hook: ask options have no ids, so the hook is
-- keyed by the item's type and the vm says which item and row it is. A
-- plain string comes back as one styled row; nil and false drop the row.
function M.option_row(held, ctx, room, builtin)
  local drawn = rb.ui.hook.call("question.option", held.type, held, builtin, room)
  if type(drawn) == "string" then
    drawn = { kind = "text", text = drawn, style = "ui.question.option" }
  end
  if drawn ~= nil and drawn ~= false then
    return drawn
  end
  return nil
end

return M
