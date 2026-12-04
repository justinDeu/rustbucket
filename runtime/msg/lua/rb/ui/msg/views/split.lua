-- The split view: a docked bottom pane that keeps the messages routed to
-- it, newest at the end and in view, as a live log. It opens with the first
-- message and stays for the session: routing a message here is the choice
-- of a pane that is always there, like noice's split.
--
-- Options a route may set: `height` (rows of the pane, default 10, 3..30)
-- and `max` (rows kept, the oldest dropped, default 1000).
--
-- `dismiss` changes nothing here: the log is the point, and it is the
-- history of the message layer (`/messages`) that a clear empties.

local Win = require("rb.ui.kit.win")
local Scroll = require("rb.ui.kit.scroll")
local text = require("rb.ui.kit.text")

local M = {}

local ICON = { debug = "·", info = "•", warn = "▲", error = "✗" }
local STYLE = { debug = "ui.muted", info = "ui.info", warn = "ui.warn", error = "ui.err" }

local win
local scroll
-- The rows the log holds, oldest first.
local rows = {}
-- id -> the row object the message logged.
local logged = {}
local max_rows = 1000

local function mount(opts)
  if win ~= nil then
    return
  end
  local height = 10
  if type(opts.height) == "number" and opts.height >= 3 and opts.height % 1 == 0 then
    height = math.min(opts.height, 30)
  end
  if type(opts.max) == "number" and opts.max >= 10 and opts.max % 1 == 0 then
    max_rows = math.min(opts.max, 10000)
  end
  scroll = Scroll.new({ rows = rows, follow = true })
  win = Win.new({
    name = "msg-split",
    style = "split",
    height = height,
    title = text.line({ { text = "messages", style = "ui.title" } }),
    redraw = "manual",
    child = scroll,
  })
  win:mount()
end

-- One row of the log: the glyph, the time, the first line of the text.
local function row_of(msg)
  local line = text.line()
  local level = msg.level or "info"
  line:append((ICON[level] or ICON.info) .. " ", STYLE[level] or STYLE.info)
  line:append(os.date("%H:%M", msg.at or os.time()) .. " ", "ui.muted")
  local body = type(msg.text) == "string" and msg.text ~= "" and msg.text
    or (type(msg.title) == "string" and msg.title or "")
  body = body:gsub("\n.*", "")
  line:append(body ~= "" and body or "message")
  return line
end

---Log a message and open the pane with it.
function M.show(msg, opts)
  mount(opts or {})
  local row = logged[msg.id]
  if row == nil then
    row = row_of(msg)
    logged[msg.id] = row
    -- The scroll holds the same list this does: appending through it, the
    -- one row lands once and the view it holds stays put.
    if #rows >= max_rows then
      table.remove(rows, 1)
      scroll:set_rows(rows)
    end
    scroll:append({ row })
  end
  win:redraw()
end

---The message changed: the row it logged is rewritten in place.
function M.update(id, msg)
  local row = logged[id]
  if row == nil then
    return
  end
  local fresh = row_of(msg)
  logged[id] = fresh
  for index = #rows, 1, -1 do
    if rows[index] == row then
      rows[index] = fresh
      break
    end
  end
  if scroll then
    scroll:set_rows(rows)
  end
  if win then
    win:redraw()
  end
end

---Nothing to take down: the log keeps what it logged.
function M.dismiss() end

---Close the pane. What was logged is kept, and the next message opens it
---again.
function M.close()
  if win ~= nil then
    local open = win
    win = nil
    scroll = nil
    open:unmount()
  end
end

---The rows the log holds, for the specs.
---@return table[]
function M.rows()
  return rows
end

return M
