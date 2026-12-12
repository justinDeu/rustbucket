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

-- A text field's caret: the glyph that marks where typing goes, and the
-- cell the terminal cursor takes while the card holds the keys.
M.CURSOR = "▏"

function M.caret(style)
  return { text = M.CURSOR, style = style, caret = true }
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

-- `rows` blank rows in one node, or nil when there are none.
function M.gap(rows)
  if rows == nil or rows < 1 then
    return nil
  end
  return { kind = "spacer", height = rows }
end

-- The rows of an input's text, wrapped the way the main input box wraps
-- (`rb.ui.text.wrap_input`) into `room` columns and capped to `o.max_rows`.
-- The cursor, when `o.cursor` is set, is a glyph that goes into the text
-- before it wraps, so it takes a cell of its own and always lands on a row
-- that shows: past the cap, an input that holds the keys shows its last
-- rows, one that does not shows its first and ends in an ellipsis.
--
-- `o.prefix` leads the first row and the rows after it hang under it;
-- `o.style` dresses the rows, `o.cursor_style` the row the cursor is on;
-- `o.min_rows` pads with blank rows. An empty text with `o.placeholder`
-- shows the placeholder in `o.placeholder_style`.
function M.input_rows(text, room, o)
  local prefix = o.prefix or ""
  local lead = rb.ui.text.width(prefix)
  local width = math.max(1, room - lead)
  local pad = string.rep(" ", lead)
  local shown = visible(text or "")
  local style = o.style
  local hint = false
  if shown == "" and o.placeholder then
    shown = visible(o.placeholder)
    style = o.placeholder_style or style
    hint = true
  end
  if o.cursor then
    shown = shown .. M.CURSOR
  end
  local lines = rb.ui.text.wrap_input(shown, width)
  local from, to = 1, #lines
  local cut = false
  if o.max_rows and #lines > o.max_rows then
    if o.cursor then
      from = #lines - o.max_rows + 1
    else
      to = o.max_rows
      cut = true
    end
  end
  local out = {}
  for at = from, to do
    local line = lines[at]
    if cut and at == to then
      line = rb.ui.text.ellipsize(line .. "…", width)
    end
    local dressed = o.cursor and not hint and at == #lines and o.cursor_style
      or style
    local row = (at == 1 and prefix or pad) .. line
    if o.cursor and at == #lines then
      -- Only the mark appended before wrapping owns the terminal cursor.
      -- An answer can contain the same glyph.
      out[#out + 1] = M.row({ M.span(row:sub(1, -#M.CURSOR - 1), dressed), M.caret(dressed) })
    else
      out[#out + 1] = M.row({ M.span(row, dressed) })
    end
  end
  -- The cap wins over the floor, whatever the options say.
  local floor = math.min(o.min_rows or 0, o.max_rows or math.huge)
  while #out < floor do
    out[#out + 1] = M.blank_row()
  end
  return out
end

-- One option's row or rows: the `lead` spans (pointer, mark, number), then
-- the `label` wrapped into what is left of `room`, the later rows hung
-- under the first one's text. `tail` (`{ text, style }`, the recommended
-- star) ends the last row, or starts a row of its own when it does not fit.
function M.option_rows(lead, label, style, room, tail)
  local lead_width = 0
  for _, span in ipairs(lead) do
    lead_width = lead_width + rb.ui.text.width(span.text)
  end
  local width = math.max(1, room - lead_width)
  local lines = rb.ui.text.wrap_input(visible(label), width)
  local pad = string.rep(" ", lead_width)
  local rows = {}
  for at, line in ipairs(lines) do
    local spans = {}
    if at == 1 then
      for _, span in ipairs(lead) do
        spans[#spans + 1] = span
      end
    else
      spans[1] = M.span(pad, style)
    end
    spans[#spans + 1] = M.span(line, style)
    rows[#rows + 1] = spans
  end
  if tail then
    local last = rows[#rows]
    local used = rb.ui.text.width(lines[#lines]) + lead_width
    if used + 1 + rb.ui.text.width(tail.text) > room then
      rows[#rows + 1] = { M.span(pad, style), M.span(tail.text, tail.style) }
    else
      last[#last + 1] = M.span(" " .. tail.text, tail.style)
    end
  end
  for at, spans in ipairs(rows) do
    rows[at] = M.row(spans)
  end
  return M.stack(rows)
end

-- The Other row of a list: the pointer, the mark of the choice (`mark`, the
-- radio or the check), the label, and the text it carries once it has some
-- — wrapped under the label, with the cursor while it is typed. `ctx.width`
-- is the columns the list draws in.
function M.other_row(held, ctx, mark)
  local style = held.selected
    and "ui.question.option.selected"
    or "ui.question.other"
  local lead = (held.selected and "› " or "  ") .. mark .. " " .. held.label
  if not held.editing and held.text == "" then
    return M.row({ M.span(lead, style) })
  end
  return M.stack(M.input_rows(held.text, ctx.width, {
    prefix = lead .. ": ",
    style = style,
    cursor = held.editing,
    max_rows = ctx.opts.input.max_rows,
  }))
end

-- One node for `rows`: the row itself when there is one, else a column.
function M.stack(rows)
  if #rows == 1 then
    return rows[1]
  end
  return { kind = "vstack", children = rows }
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
