-- Vim editing over the prompt input.
--
-- The engine works on the input buffer as `rb.ui.input` shows it: a Lua
-- string and a cursor that is a byte offset on a character boundary. The
-- pure functions here (motions, ranges, objects) take `(text, pos)` and
-- return offsets; the dispatcher (`lua/vim/dispatch.lua`) keeps the mode
-- state — pending counts and operators, the unnamed register, the undo
-- stacks — and moves the buffer through the `rb.ui.input` API. Nothing
-- here touches the transcript: normal mode edits the input box.
--
-- Cursor placement follows vim, adapted to a box that is not a buffer: the
-- cursor sits on a character (insert mode's insertion point is the same
-- offset), never past the last one, and on a newline only when that
-- newline is an empty line of its own.

local M = { _VERSION = "vim plugin 1.0" }

-- ---------------------------------------------------------------------------
-- Codepoints
-- ---------------------------------------------------------------------------

local function byte_at(text, pos)
  return text:byte(pos + 1)
end

local function cp_len(b)
  if b < 0x80 then return 1 end
  if b < 0xE0 then return 2 end
  if b < 0xF0 then return 3 end
  return 4
end

-- Offset of the codepoint after the one at `pos`.
function M.next_cp(text, pos)
  local b = byte_at(text, pos)
  if not b then return math.max(0, #text) end
  return math.min(pos + cp_len(b), #text)
end

-- Offset of the codepoint before `pos`.
function M.prev_cp(text, pos)
  if pos <= 0 then return 0 end
  local p = pos - 1
  while p > 0 do
    local b = byte_at(text, p)
    if b < 0x80 or b >= 0xC0 then break end
    p = p - 1
  end
  return math.max(0, p)
end

M.byte_at = byte_at

-- ---------------------------------------------------------------------------
-- Lines, classes, placement
-- ---------------------------------------------------------------------------

-- Offset of the start of the line `pos` is on. A newline belongs to the
-- line it ends, so a `pos` on one names that line, not the next: the head
-- stops before `pos`.
function M.line_start(text, pos)
  local head = text:sub(1, pos)
  local i = head:find("\n[^\n]*$")
  return i or 0
end

-- Offset of the line's newline, or the end of the text.
function M.line_end(text, pos)
  local rest = text:sub(pos + 1)
  local i = rest:find("\n", 1, true)
  return i and (pos + i - 1) or #text
end

local function line_len(text, pos)
  return M.line_end(text, pos) - M.line_start(text, pos)
end

-- The class a byte belongs to for word motions: "w" runs of word
-- characters, "p" runs of punctuation, "s" whitespace. In `big` (W, B, E)
-- everything that is not whitespace is one class. A position past the end
-- reads as whitespace, so the walks stop there.
local function class_of(b, big)
  if not b or b == 32 or b == 10 or (b >= 9 and b <= 13) then return "s" end
  if big or b >= 0x80 then return "w" end
  if (b >= 48 and b <= 57) or (b >= 65 and b <= 90) or (b >= 97 and b <= 122)
    or b == 95 then
    return "w"
  end
  return "p"
end

local function first_nonblank(text, pos)
  local le = M.line_end(text, pos)
  local p = M.line_start(text, pos)
  while p < le do
    local b = byte_at(text, p)
    if b ~= 32 and not (b >= 9 and b <= 13) then break end
    p = M.next_cp(text, p)
  end
  return p
end

-- Where a normal-mode cursor may sit: on a character, never past the last,
-- and on a newline only when the line is empty.
function M.clamp(text, pos)
  if pos <= 0 or #text == 0 then return 0 end
  if pos >= #text then pos = #text - 1 end
  local b = byte_at(text, pos)
  if b == 10 and pos > 0 and byte_at(text, pos - 1) ~= 10 then
    return M.prev_cp(text, pos)
  end
  return pos
end

-- ---------------------------------------------------------------------------
-- Motions (pure). Each moves `count` times and returns the new offset, or
-- nil when it fails.
-- ---------------------------------------------------------------------------

function M.m_char(text, pos, count, dir)
  local p = pos
  for _ = 1, count do
    if dir < 0 then
      if p <= 0 then break end
      p = M.prev_cp(text, p)
    else
      local n = M.next_cp(text, p)
      if n >= #text then break end
      p = n
    end
  end
  return p
end

function M.m_word_fwd(text, pos, count, big)
  local p = pos
  for _ = 1, count do
    local c = class_of(byte_at(text, p), big)
    while p < #text and class_of(byte_at(text, p), big) == c do
      p = M.next_cp(text, p)
    end
    while p < #text and class_of(byte_at(text, p), big) == "s" do
      p = M.next_cp(text, p)
    end
    if p >= #text then return M.clamp(text, p) end
  end
  return p
end

function M.m_word_back(text, pos, count, big)
  local p = pos
  for _ = 1, count do
    while p > 0 do
      p = M.prev_cp(text, p)
      if class_of(byte_at(text, p), big) ~= "s" then break end
    end
    local c = class_of(byte_at(text, p), big)
    while p > 0 and class_of(byte_at(text, M.prev_cp(text, p)), big) == c do
      p = M.prev_cp(text, p)
    end
  end
  return p
end

function M.m_word_end(text, pos, count, big)
  local p = pos
  for _ = 1, count do
    if p < #text then p = M.next_cp(text, p) end
    while p < #text and class_of(byte_at(text, p), big) == "s" do
      p = M.next_cp(text, p)
    end
    local c = class_of(byte_at(text, p), big)
    while p < #text and class_of(byte_at(text, M.next_cp(text, p)), big) == c do
      p = M.next_cp(text, p)
    end
  end
  return p
end

-- Line `count` (1-based), at its first non-blank. Past the last line stops
-- there; no count is the first line.
function M.m_line_no(text, count)
  local line, p = 1, 0
  while p < #text and line < (count or 1) do
    local le = M.line_end(text, p)
    if le >= #text then break end
    p = le + 1
    line = line + 1
  end
  return first_nonblank(text, p)
end

-- The last line (or line `count`), at its first non-blank.
function M.m_last_line(text, count)
  if count then return M.m_line_no(text, count) end
  local p = 0
  while p < #text do
    local le = M.line_end(text, p)
    if le >= #text then break end
    p = le + 1
  end
  return first_nonblank(text, p)
end

-- One line up or down, keeping the byte column the jump started at.
-- Returns the new offset (nil when there is no such line) and the column
-- to keep for the next jump.
function M.m_vertical(text, pos, count, dir, want_col)
  local p = pos
  local col = want_col or (pos - M.line_start(text, pos))
  local moved = false
  for _ = 1, count do
    if dir < 0 then
      local ls = M.line_start(text, p)
      if ls == 0 then break end
      p = M.line_start(text, ls - 1)
    else
      local le = M.line_end(text, p)
      if le >= #text then break end
      p = le + 1
    end
    moved = true
  end
  if not moved then return nil, col end
  local ls = M.line_start(text, p)
  local usable = line_len(text, p)
  if usable > 0 then usable = usable - 1 end
  return math.min(ls + col, ls + usable), col
end

-- f, F, t, T within the line. `til` lands one short of the match.
function M.m_find(text, pos, ch, count, back, til)
  local p = pos
  for _ = 1, count do
    local le = M.line_end(text, p)
    if back then
      local ls = M.line_start(text, p)
      if ls >= p then return nil end
      local i = text:sub(ls + 1, p):reverse():find(ch:reverse(), 1, true)
      if not i then return nil end
      p = p - i - (#ch - 1)
      if til then
        local n = M.next_cp(text, p)
        if n >= pos then return nil end
        p = n
      end
    else
      local i = text:sub(p + 2, le):find(ch, 1, true)
      if not i then return nil end
      local m = p + i
      if til then
        m = M.prev_cp(text, m)
        if m <= pos then return nil end
      end
      p = m
    end
  end
  return p
end

-- ---------------------------------------------------------------------------
-- Ranges: [a, b) byte offsets for an operator, or nil when the motion
-- fails.
-- ---------------------------------------------------------------------------

local MOTIONS = {
  h = { dir = -1 },
  l = { dir = 1 },
  w = { word = 1, big = false },
  W = { word = 1, big = true },
  b = { word = -1, big = false },
  B = { word = -1, big = true },
  e = { word_end = true, big = false, incl = true },
  E = { word_end = true, big = true, incl = true },
  ["0"] = { line_start = true },
  ["^"] = { nonblank = true },
  ["$"] = { line_end = true, incl = true },
  gg = { line_no = true },
  G = { last_line = true },
}
M.MOTIONS = MOTIONS

local function run_motion(text, pos, id, count)
  local m = MOTIONS[id]
  if not m then return nil end
  if m.dir then return M.m_char(text, pos, count or 1, m.dir) end
  if m.word == 1 then return M.m_word_fwd(text, pos, count or 1, m.big) end
  if m.word == -1 then return M.m_word_back(text, pos, count or 1, m.big) end
  if m.word_end then return M.m_word_end(text, pos, count or 1, m.big) end
  if m.line_start then return M.line_start(text, pos) end
  if m.nonblank then return first_nonblank(text, pos) end
  if m.line_end then
    local le = M.line_end(text, pos)
    if le == M.line_start(text, pos) then return le end
    return M.prev_cp(text, le)
  end
  -- A count names a line for gg; G with no count is the last line.
  if m.line_no then return M.m_line_no(text, count or 1) end
  if m.last_line then return M.m_last_line(text, count) end
  return nil
end
M.run_motion = run_motion

-- A motion plus its inclusive flag, as an operator sees it. `cw` behaves
-- like `ce` on a word character, as in vim.
local function motion_target(text, pos, id, count, op)
  local id = id
  local incl = MOTIONS[id] and MOTIONS[id].incl
  if op == "c" and id == "w" and class_of(byte_at(text, pos), false) ~= "s" then
    id = "e"
    incl = true
  end
  local target = run_motion(text, pos, id, count)
  if not target then return nil end
  if incl then
    target = math.min(target + cp_len(byte_at(text, target) or 32), #text)
  end
  return target, incl
end

function M.op_range(text, pos, id, count, op)
  local target, incl = motion_target(text, pos, id, count, op)
  if not target then return nil end
  local a, b = pos, target
  if target < pos then a, b = target, pos end
  if not incl then
    -- An exclusive motion never takes a newline with it: dw at the end of
    -- a line stops before it.
    local i = text:find("\n", a + 2, true)
    if i and i - 1 < b then b = i - 1 end
  end
  if b <= a then return nil end
  return a, b
end

-- The lines of an operator's doubled form (dd, cc, yy): [a, b) where b is
-- the start of the `count`-th next line, or the end of the text.
function M.op_line_range(text, pos, count)
  local a = M.line_start(text, pos)
  local p = pos
  for _ = 1, count do
    local le = M.line_end(text, p)
    if le >= #text then return a, #text end
    p = le + 1
  end
  return a, p
end

-- ---------------------------------------------------------------------------
-- Text objects: [a, b) or nil.
-- ---------------------------------------------------------------------------

local PAIRS = { ["("] = ")", [")"] = "(", ["["] = "]", ["]"] = "[",
  ["{"] = "}", ["}"] = "{", ["<"] = ">", [">"] = "<" }

local function word_run(text, pos)
  local ls, le = M.line_start(text, pos), M.line_end(text, pos)
  if pos >= le then return pos, pos end
  local c = class_of(byte_at(text, pos), false)
  local a, b = pos, pos
  while a > ls and class_of(byte_at(text, a - 1), false) == c do a = a - 1 end
  while b < le - 1 and class_of(byte_at(text, b + 1), false) == c do b = b + 1 end
  return a, b + 1
end

function M.obj_range(text, pos, kind, inner)
  if kind == "w" then
    local a, b = word_run(text, pos)
    if b <= a then return nil end
    if inner then return a, b end
    local le = M.line_end(text, pos)
    local t = b
    while t < le and class_of(byte_at(text, t), false) == "s" do t = t + 1 end
    if t > b then return a, t end
    local h = a
    while h > M.line_start(text, pos)
      and class_of(byte_at(text, h - 1), false) == "s" do
      h = h - 1
    end
    return h, b
  end
  local close = PAIRS[kind]
  if close then
    local ls, le = M.line_start(text, pos), M.line_end(text, pos)
    local stack = {}
    for p = ls, le - 1 do
      local ch = text:sub(p + 1, p + 1)
      if ch == kind then
        table.insert(stack, p)
      elseif ch == close then
        local open_p = table.remove(stack)
        if open_p and open_p <= pos and pos <= p then
          if inner then return open_p + 1, p end
          return open_p, p + 1
        end
      end
    end
    return nil
  end
  if kind == '"' or kind == "'" or kind == "`" then
    local ls, le = M.line_start(text, pos), M.line_end(text, pos)
    local marks = {}
    for p = ls, le - 1 do
      if text:sub(p + 1, p + 1) == kind then table.insert(marks, p) end
    end
    for i = 1, #marks - 1 do
      local x, y = marks[i], marks[i + 1]
      if (x <= pos and pos < y) or pos == y then
        if inner then return x + 1, y end
        return x, y + 1
      end
    end
    return nil
  end
  return nil
end

return M
