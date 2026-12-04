-- The mini view: one line at the bottom right, just above the status line,
-- that aggregates what is live. The newest message draws, with a spinner
-- while it reports progress and a count of the others (`+2`); the line
-- comes and goes with the messages, so an idle UI shows nothing.
--
-- No options of its own: the message is the content.

local Win = require("rb.ui.kit.win")
local Spinner = require("rb.ui.kit.spinner")
local text = require("rb.ui.kit.text")

local M = {}

-- The spinner of the line: only its frame is taken, never its own drawing.
local spinner = Spinner.new({})

-- id -> the record last seen for it
local shown = {}
-- The ids in arrival order, oldest first.
local order = {}
local win

-- Where the line sits: over the status line's top right corner when the
-- panel is there, else at the editor's bottom right.
local function geometry()
  if rb.ui.panel.rect("statusline") then
    return { relative = { panel = "statusline" }, anchor = "SE", at = "NE", row = -1, col = -2 }
  end
  return { relative = "editor", anchor = "SE", at = "SE", row = -2, col = -2 }
end

local function newest()
  return shown[order[#order]]
end

-- One line: the spinner (or the glyph of a message that is done), the
-- progress message or the text, the percent, and the count of the rest.
local function render_line()
  local msg = newest()
  if msg == nil then
    return text.line("")
  end
  local progress = msg.progress
  local spinning = progress ~= nil and progress.done ~= true
  local line = text.line()
  if spinning then
    local clock = spinner:clock()
    line:append(clock.frame, "ui.spinner")
    -- The frame is the clock's, so the next one needs the next frame.
    rb.ui.request_redraw_after(clock.interval_ms)
  elseif progress ~= nil and progress.done == true then
    line:append("✓", "ui.ok")
  else
    local style = msg.level == "error" and "ui.err" or (msg.level == "warn" and "ui.warn" or "ui.info")
    line:append("•", style)
  end
  local label = progress ~= nil and type(progress.message) == "string" and progress.message ~= ""
      and progress.message
    or (type(msg.text) == "string" and msg.text or "")
  line:append(" " .. label, "ui.kv.value")
  if progress ~= nil and progress.pct ~= nil then
    line:append((" %d%%"):format(progress.pct), "ui.muted")
  end
  if #order > 1 then
    line:append((" +%d"):format(#order - 1), "ui.muted")
  end
  return line:truncate(58)
end

---The line the view draws now: the newest message as one row. Public for
---the specs.
M.line = render_line

local function mount()
  if win ~= nil then
    return
  end
  local at = geometry()
  win = Win.new({
    border = "none",
    padding = 0,
    focusable = false,
    zindex = 200,
    width = "fit",
    min_width = 8,
    max_width = 60,
    height = 1,
    redraw = "manual",
    relative = at.relative,
    anchor = at.anchor,
    at = at.at,
    row = at.row,
    col = at.col,
    render = render_line,
  })
  win:mount()
end

local function take_down()
  if win == nil then
    return
  end
  local open = win
  win = nil
  open:unmount()
end

---Show a message: it joins the live set, and the newest one draws.
function M.show(msg)
  if shown[msg.id] == nil then
    order[#order + 1] = msg.id
  end
  shown[msg.id] = msg
  mount()
  win:redraw()
end

---The message changed: redraw the line.
function M.update(id, msg)
  if shown[id] == nil then
    return
  end
  shown[id] = msg
  if win then
    win:redraw()
  end
end

---Take a message out of the live set; the line goes when the last one
---leaves.
function M.dismiss(id)
  if shown[id] == nil then
    return
  end
  shown[id] = nil
  for index, one in ipairs(order) do
    if one == id then
      table.remove(order, index)
      break
    end
  end
  if #order == 0 then
    take_down()
  elseif win then
    win:redraw()
  end
end

---Take the line down, whatever is live.
function M.close()
  shown = {}
  order = {}
  take_down()
end

---How many messages the line aggregates.
---@return integer
function M.count()
  return #order
end

return M
