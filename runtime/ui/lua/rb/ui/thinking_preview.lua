-- One page of the active thought. The clock advances only the preview,
-- never the stream itself. Expanding always shows the complete text.
local M = {}
local TYPE, HOLD, ERASE = 32, 2200, 16

-- Read one line or screenful from the original stream. Track byte offsets
-- so even a large burst costs only one screenful of animation state.
local function page(text, start, width)
  local first = text:find("%S", start)
  if not first then return {}, nil end
  local stop = utf8.offset(text, width * 4 + 5, first) or (#text + 1)
  local sample = text:sub(first, stop - 1)
  local chars, cells, pos = {}, 0, first
  local bold = false
  for _, glyph in ipairs(rb.ui.text.graphemes(sample)) do
    local bytes = #glyph
    if glyph:find("[\r\n]") and #chars > 0 then break end
    if bold or (glyph == "*" and text:sub(pos, pos + 1) == "**") then
      bold = not bold
    else
      local space = glyph:match("^%s+$")
      if space then glyph = " " end
      local size = rb.ui.text.width(glyph)
      if cells + size > width then
        if #chars == 0 then chars[1], pos = "…", pos + #glyph end
        break
      end
      if not space or chars[#chars] ~= " " then
        chars[#chars + 1] = glyph
        cells = cells + size
      end
    end
    pos = pos + bytes
  end
  if chars[#chars] == " " then chars[#chars] = nil end
  return chars, text:find("%S", pos)
end

function M.frame(s, text, room)
  local now = rb.ui.monotonic_ms()
  if not s.start or s.room ~= room or #text < s.size then
    s.start, s.room, s.size = 1, room, 0
    s.chars, s.next = {}, nil
    s.n, s.due, s.full, s.erasing = 0, now, nil, false
  end
  if #text == 0 then return "" end
  if s.size ~= #text and not s.next then
    s.chars, s.next = page(text, s.start, room - 1)
    s.n = math.min(s.n, #s.chars)
    if s.n < #s.chars then s.full = nil end
  end
  s.size = #text
  if s.full and s.next and now >= s.full + HOLD then s.erasing = true end
  if now >= s.due then
    if s.erasing then
      s.n, s.due = math.max(0, s.n - 1), now + ERASE
      if s.n == 0 then
        s.start, s.next, s.full, s.erasing = s.next, nil, nil, false
        s.size = 0
      end
    elseif s.n < #s.chars then
      s.n, s.due = s.n + 1, now + TYPE
    end
  end
  if s.erasing or s.n < #s.chars or s.size == 0 then
    rb.ui.request_redraw_after(s.due - now)
  else
    s.full = s.full or now
    if s.next then rb.ui.request_redraw_after(s.full + HOLD - now) end
  end
  -- The transcript appends its usual blinking cursor in the reserved cell.
  return table.concat(s.chars, "", 1, s.n)
end

return M
