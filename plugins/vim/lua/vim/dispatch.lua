-- The vim dispatcher: pending counts and operators, the visual range, the
-- unnamed register, the undo stacks and the dot-repeat descriptors. It
-- moves the input buffer through `rb.ui.input` and follows the surface
-- mode (`rb.ui.on("mode.changed")`, wired by `ui/vim.lua`).
--
-- Undo granularity follows vim: one normal-mode change is one step, and an
-- insert session (from `i`, `a`, `I`, `A`, `o`, `O` or a `c` operator) is
-- one step anchored at its start — `cwfoo<Esc>` undoes as a whole.

local edit = require("vim.edit")

local M = {}

local KIND = {
  f = { back = false, til = false },
  F = { back = true, til = false },
  t = { back = false, til = true },
  T = { back = true, til = true },
}

local S = {
  mode = "insert",     -- "insert" | "normal" | "other" (the surface mode)
  visual = false,
  anchor = nil,        -- the visual anchor, a byte offset
  pending = nil,       -- { count, op, pre, wait, objwait }
  want_col = nil,      -- the column j/k keep across a jump
  reg = nil,           -- the unnamed register
  undo = {}, redo = {},
  insert_anchor = nil, -- the state an insert session started from
  anchor_override = nil, -- the state before a `c`/`o` change, as a whole
  insert_base = nil,   -- the text the box held when the typing began
  pending_change = nil,  -- the descriptor of the change an insert finishes
  last_find = nil,
  last_change = nil,
  clipboard = "none",
  max_undo = 100,
}
M.state = S

local function input()
  return rb.ui.input.get()
end

local function put(text, cursor)
  rb.ui.input.set(text, cursor)
end

local function cplen_at(text, pos)
  local b = edit.byte_at(text, pos)
  if not b then return 1 end
  if b < 0x80 then return 1 end
  if b < 0xE0 then return 2 end
  if b < 0xF0 then return 3 end
  return 4
end

local function push_undo(state)
  local top = S.undo[#S.undo]
  if top and top.text == state.text and top.cursor == state.cursor then
    return
  end
  table.insert(S.undo, state)
  if #S.undo > S.max_undo then table.remove(S.undo, 1) end
end

-- One normal-mode change: the state before it goes on the undo stack.
local function apply(new_text, new_cursor)
  local cur = input()
  push_undo({ text = cur.text, cursor = cur.cursor })
  S.redo = {}
  put(new_text, new_cursor)
end

local function reg_set(text)
  S.reg = text
  if S.clipboard == "unnamedplus" and text ~= "" then
    rb.ui.clipboard.copy(text)
  end
end

local function reg_get()
  if S.clipboard == "unnamedplus" then
    local t = rb.ui.clipboard.text()
    if t and t ~= "" then return t end
  end
  return S.reg
end

local function leave_visual()
  if not S.visual then return end
  S.visual = false
  S.anchor = nil
  rb.ui.input.select()
end

-- What the visual mode covers: the anchor to the cursor, the cursor's own
-- character included. The anchor is clamped to the text: the box can change
-- under an open selection (an input key of its own, like `<C-w>`), and a
-- stale anchor must never name an offset that is no longer there.
local function clamped_anchor(text)
  local n = #text
  if S.anchor >= n then return n == 0 and 0 or edit.prev_cp(text, n) end
  return S.anchor
end

local function visual_range(text, pos)
  local a = clamped_anchor(text)
  if pos < a then
    return pos, a + cplen_at(text, a)
  end
  return a, pos + cplen_at(text, pos)
end

local function select_visual(text, pos)
  if not S.visual or not S.anchor then return end
  local a, b = visual_range(text, pos)
  if a >= b then
    -- Nothing of the selection is left: drop it rather than select nothing.
    leave_visual()
    return
  end
  -- An edit under the selection can leave the anchor inside a character;
  -- dropping the selection beats raising into the user's face.
  if not pcall(rb.ui.input.select, a, b) then
    leave_visual()
  end
end

local function to_insert(at)
  leave_visual()
  S.pending = nil
  S.want_col = nil
  local cur = input()
  if cur.cursor ~= at then
    put(cur.text, at)
    cur = input()
  end
  if S.anchor_override then
    S.insert_anchor = S.anchor_override
    S.anchor_override = nil
  elseif not S.insert_anchor then
    S.insert_anchor = { text = cur.text, cursor = cur.cursor }
  end
  -- The typing this session adds is measured from what the box holds now:
  -- after a `c` the deletion has already happened, after an `o` the line is
  -- already open. The anchor above still names the state before it all, for
  -- undo.
  S.insert_base = cur.text
  rb.ui.action.run("mode.insert_return")
end

-- The text one insert session added, when it added one contiguous run.
local function insert_descriptor(old, new)
  if #new < #old then return nil end
  local i = 0
  while i < math.min(#old, #new) and old:byte(i + 1) == new:byte(i + 1) do
    i = i + 1
  end
  local j = 0
  while j < math.min(#old - i, #new - i)
    and old:byte(#old - j) == new:byte(#new - j) do
    j = j + 1
  end
  if i + j < #old then return nil end
  return new:sub(i + 1, #new - j)
end

local function range_for(del, text, pos, count)
  if del.kind == "op" then
    return edit.op_range(text, pos, del.motion, count or del.count, del.op)
  end
  if del.kind == "opobj" then
    return edit.obj_range(text, pos, del.obj, del.inner)
  end
  if del.kind == "opline" then
    return edit.op_line_range(text, pos, count or del.count)
  end
  return nil
end

-- Finish an operator over [a, b).
local function finish_op(op, text, a, b, line_form, desc)
  if op == "c" and line_form then
    -- `cc` clears the line's text and keeps the line: the newline stays,
    -- as it does in vim, so what is typed forms a line of its own.
    b = math.min(b, edit.line_end(text, a))
  end
  reg_set(text:sub(a + 1, b))
  if op == "y" then
    -- A yank changes nothing; on its line form the cursor follows vim to
    -- the start of the first yanked line.
    if line_form then put(text, edit.clamp(text, a)) end
    return
  end
  local new = text:sub(1, a) .. text:sub(b + 1)
  if op == "d" then
    apply(new, edit.clamp(new, a))
    S.last_change = desc
    return
  end
  -- `c`: the deletion and what is typed next are one change and one undo
  -- step, anchored before the deletion.
  S.anchor_override = { text = text, cursor = input().cursor }
  S.pending_change = desc
  put(new, a)
  to_insert(a)
end

-- Run one change. The key paths build a descriptor and hand it here, and
-- `.` hands the same descriptor back, so both behave identically.
local function run(desc)
  local count = desc.count
  local cur = input()
  local text = cur.text
  local pos = edit.clamp(text, cur.cursor)

  if desc.kind == "op" or desc.kind == "opobj" or desc.kind == "opline" then
    local a, b = range_for(desc, text, pos, count)
    if not a then return end
    finish_op(desc.op, text, a, b, desc.kind == "opline", desc)
    return
  end

  if desc.kind == "chars" then
    local ls, le = edit.line_start(text, pos), edit.line_end(text, pos)
    local a, b = pos, pos
    if desc.dir < 0 then
      for _ = 1, (count or 1) do
        if a <= ls then break end
        a = edit.prev_cp(text, a)
      end
    else
      for _ = 1, (count or 1) do
        if b >= le then break end
        b = edit.next_cp(text, b)
      end
    end
    if b <= a then return end
    reg_set(text:sub(a + 1, b))
    apply(text:sub(1, a) .. text:sub(b + 1), a)
    S.last_change = desc
    return
  end

  if desc.kind == "put" then
    local reg = reg_get()
    if not reg or reg == "" then return end
    local at = desc.before and pos or edit.next_cp(text, pos)
    if #text == 0 then at = 0 end
    local chunk = reg:rep(count or 1)
    local new = text:sub(1, at) .. chunk .. text:sub(at + 1)
    apply(new, edit.clamp(new, at + #chunk - 1))
    S.last_change = desc
    return
  end

  if desc.kind == "r" then
    local le = edit.line_end(text, pos)
    local b = pos
    for _ = 1, (count or 1) do
      b = edit.next_cp(text, b)
      if b > le then return end
    end
    local rep = desc.ch:rep(count or 1)
    apply(text:sub(1, pos) .. rep .. text:sub(b + 1), edit.clamp(text, pos + #rep - 1))
    S.last_change = desc
    return
  end

  if desc.kind == "tilde" then
    local le = edit.line_end(text, pos)
    local b = pos
    for _ = 1, (count or 1) do
      local n = edit.next_cp(text, b)
      if n > le then break end
      b = n
    end
    local piece = text:sub(pos + 1, b)
    local flipped = piece:gsub("%a", function(c)
      local lo = c:lower()
      return lo == c and c:upper() or lo
    end)
    apply(text:sub(1, pos) .. flipped .. text:sub(b + 1), edit.clamp(text, b))
    S.last_change = desc
    return
  end

  if desc.kind == "J" then
    -- A count names the lines joined (2J is one join), a space goes between
    -- two lines unless the first ends in whitespace or is empty, and the
    -- cursor lands on the join.
    local new, at = text, pos
    for _ = 1, (count and count - 1 or 1) do
      local ls, le = edit.line_start(new, at), edit.line_end(new, at)
      if le >= #new then return end
      local line_text = new:sub(ls + 1, le)
      local rest = (new:sub(le + 2):gsub("^%s*", ""))
      local joiner = (#line_text == 0 or line_text:match("%s$")) and "" or " "
      new = new:sub(1, le) .. joiner .. rest
      at = edit.clamp(new, le)
    end
    apply(new, at)
    S.last_change = desc
    return
  end

  if desc.kind == "insert" then
    if not desc.text or desc.text == "" then return end
    local new = text:sub(1, pos) .. desc.text .. text:sub(pos + 1)
    apply(new, edit.clamp(new, pos + #desc.text - 1))
    S.last_change = desc
    return
  end

  if desc.kind == "ci" then
    local a, b = range_for(desc.del, text, pos, count)
    if not a then return end
    if desc.del.kind == "opline" then
      -- The `cc` the change came from: the newline stays.
      b = math.min(b, edit.line_end(text, a))
    end
    reg_set(text:sub(a + 1, b))
    local new = text:sub(1, a) .. desc.ins .. text:sub(b + 1)
    apply(new, edit.clamp(new, a + #desc.ins - 1))
    S.last_change = desc
    return
  end

  if desc.kind == "oi" then
    local at = desc.side == "above" and edit.line_start(text, pos)
      or edit.line_end(text, pos)
    local new = text:sub(1, at) .. "\n" .. desc.ins .. text:sub(at + 1)
    apply(new, edit.clamp(new, at + 1 + #desc.ins - 1))
    S.last_change = desc
    return
  end
end
M.run = run

local function open_line(dir)
  local cur = input()
  local text = cur.text
  local pos = edit.clamp(text, cur.cursor)
  local at = dir > 0 and edit.line_end(text, pos) or edit.line_start(text, pos)
  local at_cursor = dir > 0 and at + 1 or at
  S.anchor_override = { text = text, cursor = cur.cursor }
  S.pending_change = { kind = "open", side = dir > 0 and "below" or "above" }
  put(text:sub(1, at) .. "\n" .. text:sub(at + 1), at_cursor)
  to_insert(at_cursor)
end

-- One motion of the cursor, in normal or visual mode. `id` is a MOTIONS
-- key, "j", "k", ";", "," or "gg".
local function do_motion(id, count)
  local cur = input()
  local text = cur.text
  local pos = edit.clamp(text, cur.cursor)
  local target
  if id == "j" or id == "k" then
    target, S.want_col = edit.m_vertical(text, pos, count or 1,
      id == "j" and 1 or -1, S.want_col)
  elseif id == ";" or id == "," then
    local lf = S.last_find
    if not lf then return end
    local k = KIND[lf.kind]
    -- `,` repeats the find the other way round: only the direction flips
    -- (`,` of `f` is `F`, of `t` is `T`), not whether it stops short.
    local back = id == "," and not k.back or k.back
    target = edit.m_find(text, pos, lf.ch, count or 1, back, k.til)
  else
    target = edit.run_motion(text, pos, id, count)
  end
  if not target then return end
  if S.visual then
    -- The set clears the selection the mirror holds, so the cursor moves
    -- first and the selection is laid over it after.
    put(text, target)
    select_visual(text, target)
  else
    -- j and k keep the column the jump set above; every other motion
    -- forgets it.
    if id ~= "j" and id ~= "k" then S.want_col = nil end
    put(text, edit.clamp(text, target))
  end
end

local function do_find(kind, ch, count)
  local cur = input()
  local text = cur.text
  local pos = edit.clamp(text, cur.cursor)
  local k = KIND[kind]
  S.last_find = { kind = kind, ch = ch }
  local target = edit.m_find(text, pos, ch, count or 1, k.back, k.til)
  if not target then return end
  if S.visual then
    put(text, target)
    select_visual(text, target)
  else
    put(text, target)
  end
end

-- d, x, c and y over the visual range.
local function visual_op(op)
  local cur = input()
  local text = cur.text
  local pos = edit.clamp(text, cur.cursor)
  if not S.anchor then leave_visual(); return end
  local a, b = visual_range(text, pos)
  if op == "y" then
    reg_set(text:sub(a + 1, b))
    leave_visual()
    put(text, edit.clamp(text, a))
    return
  end
  reg_set(text:sub(a + 1, b))
  local new = text:sub(1, a) .. text:sub(b + 1)
  if op == "d" then
    apply(new, edit.clamp(new, a))
    leave_visual()
    -- A visual change is not repeatable with `.` here.
    S.last_change = nil
    return
  end
  -- c: delete and take the typing that follows as one change. The typing is
  -- one undo step with the deletion, but a visual range cannot be replayed
  -- with `.` here, so the session ends with no repeatable change.
  S.anchor_override = { text = text, cursor = cur.cursor }
  S.pending_change = { kind = "none" }
  put(new, a)
  to_insert(a)
end

local function char_of(key)
  if key == "<Enter>" then return "\n" end
  if utf8.len(key) == 1 then return key end
  return nil
end

function M.undo()
  leave_visual()
  S.pending = nil
  local cur = input()
  local top = table.remove(S.undo)
  if not top then return end
  table.insert(S.redo, { text = cur.text, cursor = cur.cursor })
  put(top.text, top.cursor)
end

function M.redo()
  leave_visual()
  S.pending = nil
  local cur = input()
  local top = table.remove(S.redo)
  if not top then return end
  table.insert(S.undo, { text = cur.text, cursor = cur.cursor })
  put(top.text, top.cursor)
end

function M.esc()
  if S.pending then
    S.pending = nil
    return
  end
  if S.visual then
    leave_visual()
    return
  end
  -- What Esc does in normal mode without this plugin: interrupt for the
  -- oldest queued input, else return to insert mode.
  rb.ui.action.run("input.interrupt_queue")
end

function M.submit()
  rb.ui.action.run("input.submit")
end

-- A key the runtime owns (search, folds, help, paging): it goes where it
-- always went, unless a count, an operator or a char wait is open, in
-- which case vim would have taken it.
function M.key_or_forward(key, action)
  if S.mode ~= "normal" or not (S.pending or S.visual) then
    if action then
      rb.ui.action.run(action)
    end
    return
  end
  M.feed(key)
end

-- A key the input owns outright: the runtime's Ctrl bindings of insert mode,
-- which edit the input or the session rather than the text. Whatever vim
-- state is open — a count, an operator waiting for its motion — is dropped
-- and the action runs; a key that leaves the surface's normal mode clears
-- the rest (visual mode, the register bookkeeping) itself.
function M.key_owned(action)
  S.pending = nil
  rb.ui.action.run(action)
end

-- The one entry point of the normal-mode keys.
function M.feed(key)
  if S.mode ~= "normal" then return end
  local cur = input()
  local text = cur.text
  local pos = edit.clamp(text, cur.cursor)
  local p = S.pending or {}

  -- A char is expected: the target of f/F/t/T, the replacement of r, or
  -- the object after an operator's i/a.
  if p.wait then
    local wait = p.wait
    S.pending = nil
    if key == "<Esc>" then return end
    local ch = char_of(key)
    if not ch then return end
    if wait == "r" then
      run({ kind = "r", ch = ch, count = p.count })
    else
      do_find(wait, ch, p.count)
    end
    return
  end
  if p.objwait then
    local inner, op = p.objwait == "i", p.op
    S.pending = nil
    if key == "<Esc>" or key == "<Enter>" then return end
    if not char_of(key) then return end
    local a, b = edit.obj_range(text, pos, key, inner)
    if not a then return end
    finish_op(op, text, a, b, false,
      { kind = "opobj", op = op, obj = key, inner = inner, count = p.count })
    return
  end

  -- A count. A leading 0 is the line-start motion.
  local digit = key:match("^[0-9]$")
  if digit and (digit ~= "0" or p.count) then
    p.count = (p.count or 0) * 10 + tonumber(digit)
    S.pending = p
    return
  end

  -- The second g of gg.
  if p.pre == "g" then
    S.pending = nil
    if key == "g" then
      do_motion("gg", p.count)
    end
    return
  end

  -- An operator is open: its motion, its doubled form, or a text object.
  if p.op then
    if key == "<Esc>" then
      S.pending = nil
      return
    end
    if key == p.op then
      S.pending = nil
      local desc = { kind = "opline", op = p.op, count = p.count or 1 }
      run(desc)
      return
    end
    if key == "i" or key == "a" then
      p.objwait = key
      return
    end
    if key == "v" then
      S.pending = nil
      return
    end
    if KIND[key] then
      p.wait = key
      return
    end
    if edit.MOTIONS[key] then
      local count = p.count
      S.pending = nil
      run({ kind = "op", op = p.op, motion = key, count = count })
      return
    end
    S.pending = nil
    return
  end

  -- Keys that never take a count and must see the pending state as it is
  -- (Esc clears it, u and <C-r> reset it themselves) run before the count
  -- is taken off.
  if key == "<Esc>" then
    M.esc()
    return
  end
  if key == "<Enter>" then
    S.pending = nil
    M.submit()
    return
  end
  if key == "v" then
    S.pending = nil
    if S.visual then
      leave_visual()
    else
      S.visual = true
      S.anchor = pos
      select_visual(text, pos)
    end
    return
  end
  if key == "u" then
    M.undo()
    return
  end
  if key == "<C-r>" then
    M.redo()
    return
  end

  -- d, x, c and y over the visual selection act on it at once, as they do
  -- in vim's charwise visual mode.
  if S.visual and (key == "d" or key == "x" or key == "c" or key == "y") then
    S.pending = nil
    visual_op(key == "x" and "d" or key)
    return
  end

  -- Nothing pending. The count read here is spent by the key below: it is
  -- taken off the pending state first, so it cannot leak into the next key.
  local count = p.count
  S.pending = nil
  if key == "g" then
    S.pending = { pre = "g", count = count }
    return
  end
  if KIND[key] then
    S.pending = { wait = key, count = count }
    return
  end
  if key == ";" or key == "," then
    do_motion(key, count)
    return
  end
  if key == "h" or key == "<Left>" then
    do_motion("h", count)
    return
  end
  if key == "l" or key == "<Right>" then
    do_motion("l", count)
    return
  end
  if key == "j" or key == "<Down>" then
    do_motion("j", count)
    return
  end
  if key == "k" or key == "<Up>" then
    do_motion("k", count)
    return
  end
  if edit.MOTIONS[key] then
    do_motion(key, count)
    return
  end
  if key == "d" or key == "c" or key == "y" then
    S.pending = { op = key, count = count }
    return
  end
  if key == "x" then
    run({ kind = "chars", dir = 1, count = count or 1 })
    return
  end
  if key == "X" then
    run({ kind = "chars", dir = -1, count = count or 1 })
    return
  end
  if key == "D" then
    run({ kind = "op", op = "d", motion = "$", count = count })
    return
  end
  if key == "C" then
    run({ kind = "op", op = "c", motion = "$", count = count })
    return
  end
  if key == "p" then
    run({ kind = "put", before = false, count = count })
    return
  end
  if key == "P" then
    run({ kind = "put", before = true, count = count })
    return
  end
  if key == "." then
    if S.last_change then
      run(setmetatable({ count = count or S.last_change.count },
        { __index = S.last_change }))
    end
    return
  end
  if key == "~" then
    run({ kind = "tilde", count = count })
    return
  end
  if key == "J" then
    run({ kind = "J", count = count })
    return
  end
  if key == "r" then
    S.pending = { wait = "r", count = count }
    return
  end
  if key == "i" then
    to_insert(pos)
    return
  end
  if key == "a" then
    to_insert(#text > 0 and edit.next_cp(text, pos) or pos)
    return
  end
  if key == "I" then
    to_insert(edit.run_motion(text, pos, "^"))
    return
  end
  if key == "A" then
    to_insert(edit.line_end(text, pos))
    return
  end
  if key == "o" then
    open_line(1)
    return
  end
  if key == "O" then
    open_line(-1)
    return
  end
end

-- `rb.ui.on("mode.changed")`: the insert bookkeeping (one undo step and
-- one dot-repeat per session) and the cursor placement of normal mode.
function M.on_mode(to)
  if to == "insert" then
    S.mode = "insert"
    leave_visual()
    S.pending = nil
    if not S.insert_anchor then
      local cur = input()
      S.insert_anchor = { text = cur.text, cursor = cur.cursor }
      S.insert_base = cur.text
    end
    return
  end
  if to == "normal" then
    S.mode = "normal"
    if S.insert_anchor then
      local cur = input()
      if cur.text ~= S.insert_anchor.text or cur.cursor ~= S.insert_anchor.cursor then
        push_undo(S.insert_anchor)
        S.redo = {}
        local ins = insert_descriptor(S.insert_base or S.insert_anchor.text, cur.text)
        if ins then
          local pc = S.pending_change
          if pc and pc.kind == "open" then
            S.last_change = { kind = "oi", side = pc.side, ins = ins }
          elseif pc and pc.kind ~= "none" then
            S.last_change = { kind = "ci", del = pc, ins = ins }
          elseif not pc then
            S.last_change = { kind = "insert", text = ins }
          else
            S.last_change = nil
          end
        else
          S.last_change = nil
        end
      end
      S.insert_anchor = nil
      S.insert_base = nil
      S.pending_change = nil
    end
    local cur = input()
    local fixed = edit.clamp(cur.text, cur.cursor)
    if fixed ~= cur.cursor then
      put(cur.text, fixed)
    end
    return
  end
  S.mode = "other"
  leave_visual()
  S.pending = nil
  S.insert_anchor = nil
  S.insert_base = nil
  S.pending_change = nil
end

-- A runtime key sequence started (a `z` prefix): a char wait that is open
-- will never see its char, so drop it.
function M.on_keys_pending()
  if S.pending and (S.pending.wait or S.pending.pre) then
    S.pending = nil
  end
end

function M.setup(opts)
  opts = opts or {}
  S.clipboard = opts.clipboard == "unnamedplus" and "unnamedplus" or "none"
  -- The mode the UI starts in (insert) never arrives as a `mode.changed`,
  -- so the session's undo baseline is taken here, while the box is still
  -- as the user left it.
  if not S.insert_anchor then
    local cur = input()
    S.insert_anchor = { text = cur.text, cursor = cur.cursor }
    S.insert_base = cur.text
  end
  if opts.start_mode == "normal" then
    rb.ui.action.run("mode.normal_enter")
  end
end

return M
