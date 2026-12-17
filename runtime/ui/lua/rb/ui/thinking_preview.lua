-- Animate one folded line. The source stays intact for expansion and search.
local M = {}
local TYPE, HOLD, ERASE = 16, 1100, 8

-- Leave room for the cursor and two clear cells at the right edge.
local function columns(room)
  return math.max(1, room - math.min(3, math.floor(room / 4)))
end

-- Keep original byte offsets for paging. Prefer a sentence break within
-- the line, then a word. Only an overlong first word needs a hard cut.
local function page(text, start, width)
  local first = text:find("%S", start)
  if not first then return {}, nil end
  local stop = utf8.offset(text, width * 8 + 17, first) or (#text + 1)
  local sample = text:sub(first, stop - 1)
  local chars, cells, pos = {}, 0, first
  local word, sentence, fit = nil, nil, 0
  local skip = false
  for _, glyph in ipairs(rb.ui.text.graphemes(sample)) do
    local bytes = #glyph
    if glyph:find("[\r\n]") then break end
    if skip or (glyph == "*" and text:sub(pos, pos + 1) == "**") then
      skip = not skip
    else
      local space = glyph:match("^%s+$")
      if space then glyph = " " end
      if space and #chars > 0 and chars[#chars] ~= " " then
        if cells < width then
          word = { n = #chars, at = pos }
          if chars[#chars]:match("[.!?]") then sentence = word end
        end
      end
      if not space or (#chars > 0 and chars[#chars] ~= " ") then
        local size = rb.ui.text.width(glyph)
        if cells + size > width then
          if space and not text:find("%S", pos) then break end
          local cut = sentence or word
          local n = cut and cut.n or fit
          for i = #chars, n + 1, -1 do chars[i] = nil end
          if not sentence then chars[#chars + 1] = "…" end
          -- Do not resume in the middle of a long identifier or URL.
          local next_pos = cut and cut.at or text:find("%s", pos)
          return chars, next_pos and text:find("%S", next_pos)
        end
        chars[#chars + 1] = glyph
        cells = cells + size
        if cells < width then fit = #chars end
      end
    end
    pos = pos + bytes
  end
  if chars[#chars] == " " then chars[#chars] = nil end
  return chars, text:find("%S", pos)
end

function M.clip(text, room)
  local width = columns(room)
  if rb.ui.text.width(text) <= width then return text end
  local chars = page(text, 1, width)
  return table.concat(chars)
end

function M.frame(s, text, room)
  local now = rb.ui.monotonic_ms()
  if not s.start or #text < s.size or text:sub(1, #s.head) ~= s.head then
    s.start, s.size, s.head = 1, -1, text:sub(1, 64)
    s.n, s.due, s.full, s.erasing = 0, now, nil, false
    s.next, s.visible = nil, ""
  end
  if #text == 0 then return "" end
  if s.room ~= room or (s.size ~= #text and not s.next) then
    local chars, next_start = page(text, s.start, columns(room))
    -- A late word can push the chosen break back behind the cursor.
    -- Finish the visible line in place, then erase it normally. Only
    -- resizing can force an immediate cut to a narrower width.
    if s.room == room and next_start and s.n > 0
      and table.concat(chars, "", 1, math.min(s.n, #chars)) ~= s.visible then
      chars = rb.ui.text.graphemes(s.visible)
    end
    s.page_head = text:sub(s.start, s.start + 63)
    s.chars, s.next = chars, next_start
    s.n = math.min(s.n, #s.chars)
    if s.n < #s.chars and not s.erasing then
      -- A stalled provider never earns a burst of catch-up characters.
      if s.full then s.due = now end
      s.full = nil
    end
  end
  s.size, s.room = #text, room
  if s.full and s.next and now >= s.full + HOLD and not s.erasing then
    s.erasing, s.due = true, now
  end
  if now >= s.due then
    if s.erasing then
      -- A 60 Hz display can show about two erasures per frame.
      local steps = math.min(3, 1 + math.floor((now - s.due) / ERASE))
      s.n, s.due = math.max(0, s.n - steps), now + ERASE - ((now - s.due) % ERASE)
      if s.n == 0 then
        s.start, s.next, s.full, s.erasing = s.next or s.start, nil, nil, false
        s.size = -1
      end
    elseif s.n < #s.chars then
      s.n, s.due = s.n + 1, now + TYPE
    end
  end
  if s.erasing or s.n < #s.chars or s.size == -1 then
    rb.ui.request_redraw_after(s.due - now)
  else
    s.full = s.full or now
    if s.next then rb.ui.request_redraw_after(s.full + HOLD - now) end
  end
  s.visible = table.concat(s.chars, "", 1, s.n)
  return s.visible
end

-- Carry exactly the visible excerpt across the first prose/tool delta and
-- commit. Keep only a bounded set of screenfuls, never the reasoning itself.
local live, settled, order = {}, {}, {}
local session
function M.bind(ctx, block, index, active)
  local vm = ctx.vm or {}
  local id = ctx.state and ctx.state.session_id
  if session ~= id then
    live, settled, order, session = {}, {}, {}, id
  end
  local key = tostring(vm.index) .. ":" .. index
  local s = live[key]
  if active then
    if not s then
      s = {}
      live[key] = s
    end
    ctx.preview = s
    return
  end
  local text = block.text or block.thinking or ""
  local saved = vm.message_id and (vm.message_id .. ":" .. index)
  if saved and settled[saved] then
    ctx.excerpt = settled[saved]
  elseif s and s.head and s.start <= #text and text:sub(1, #s.head) == s.head
    and text:sub(s.start, s.start + #s.page_head - 1) == s.page_head then
    ctx.excerpt = s.visible
    if saved then
      settled[saved], live[key] = s.visible, nil
      order[#order + 1] = saved
      if #order > 64 then settled[table.remove(order, 1)] = nil end
    end
  end
end

function M.idle()
  live = {}
end

return M
