-- The toast view: a stack of small windows at the top right, in the
-- notification band (zindex 200), newest at the top. A message's rows are
-- wrapped here, once, at a width the view picks, so the height of every
-- window is known before it draws and the stack never overlaps.
--
-- Options a route may set: `max` (how many show at once, default 5, 1..20),
-- `width` (outer cells, default 48), `max_lines` (text rows per message,
-- default 6) and `top_down` (default true: the newest at the top, the rest
-- pushed down; false stacks the newest under the older ones). The last
-- shown message's `top_down` orders the whole stack.
--
-- A message body the view cannot measure (a `node`) does not draw: the
-- title or the first line stands in. Route node messages to `popup`.

local Win = require("rb.ui.kit.win")
local text = require("rb.ui.kit.text")

local M = {}

local ICON = { debug = "·", info = "•", warn = "▲", error = "✗" }
local STYLE = { debug = "ui.muted", info = "ui.info", warn = "ui.warn", error = "ui.err" }

-- The rounded border and the `{ 0, 1 }` padding the notification style
-- draws around the text.
local CHROME = 4

-- id -> { win = rb.ui.kit.Win, rows = rb.ui.kit.Line[], height = integer, settings = table }
local shown = {}
-- The ids in arrival order, oldest first.
local order = {}
-- The settings of the last show: what lays the stack out with.
local settings = nil

local function opts_of(opts)
  local function clamp(value, low, high, fallback)
    if type(value) ~= "number" or value < low or value % 1 ~= 0 then
      return fallback
    end
    return math.min(value, high)
  end
  return {
    max = clamp(opts.max, 1, 20, 5),
    width = clamp(opts.width, 20, 120, 48),
    max_lines = clamp(opts.max_lines, 1, 40, 6),
    top_down = opts.top_down ~= false,
  }
end

---The body text of a message: its text, or its title when it has none.
---@param msg table
---@return string
function M.body(msg)
  if type(msg.text) == "string" and msg.text ~= "" then
    return msg.text
  end
  return type(msg.title) == "string" and msg.title or ""
end

-- The rows of one message at `width` outer cells: the icon, then the
-- wrapped body, capped at `max_lines` rows.
local function rows_of(msg, width, max_lines)
  local inner = math.max(2, width - CHROME)
  local icon = ICON[msg.level or "info"] or ICON.info
  local style = STYLE[msg.level or "info"] or STYLE.info
  local body = M.body(msg)
  if body == "" then
    return { text.line({ { text = icon .. " ", style = style }, { text = "message", style = "ui.muted" } }) }
  end
  local wrapped = text.wrap(body, inner - 2, { hang = 2 })
  local rows = {}
  for i = 1, math.min(#wrapped, max_lines) do
    local line = wrapped[i]
    if i == 1 then
      local lead = text.line({ { text = icon .. " ", style = style } })
      for _, span in ipairs(line.spans) do
        lead:append(span.text, span.style)
      end
      line = lead
    end
    rows[#rows + 1] = line
  end
  if #wrapped > max_lines then
    local note = (" +%d more"):format(#wrapped - max_lines)
    local last = rows[#rows]
    if last:width() + text.width(note) <= inner then
      last:append(note, "ui.muted")
    else
      rows[#rows] = text.line({
        { text = text.ellipsize(last:text(), inner - text.width(note)) },
        { text = note, style = "ui.muted" },
      })
    end
  end
  return rows
end

-- The title of the window: the message's title, or its source when it has
-- none and one is worth saying.
local function title_of(msg)
  if type(msg.title) == "string" and msg.title ~= "" then
    return msg.title
  end
  if msg.source ~= nil and msg.source ~= "user" and msg.source ~= "" then
    return msg.source
  end
  return nil
end

local function drop(id)
  shown[id] = nil
  for index, one in ipairs(order) do
    if one == id then
      table.remove(order, index)
      break
    end
  end
end

-- Place every window: the first at the top, the next under the one above.
-- With `top_down` the newest is first; without it the oldest keeps its
-- place and the newer ones land under.
local function layout()
  if settings == nil then
    return
  end
  local ids = {}
  for index = 1, #order do
    ids[index] = order[index]
  end
  if settings.top_down then
    local flip = {}
    for index = 1, #ids do
      flip[index] = ids[#ids - index + 1]
    end
    ids = flip
  end
  local row = 1
  for _, id in ipairs(ids) do
    local entry = shown[id]
    if entry ~= nil then
      entry.win:update({ row = row })
      row = row + entry.height
    end
  end
end

---Show a message as one window of the stack. The oldest window beyond
---`max` is closed; the message itself stays in the history until its own
---timer or `dismiss` takes it down, and its later `dismiss` finds no window
---here and does nothing.
function M.show(msg, opts)
  settings = opts_of(opts or {})
  local rows = rows_of(msg, settings.width, settings.max_lines)
  local entry = shown[msg.id]
  if entry == nil then
    local fresh = { rows = rows }
    fresh.win = Win.new({
      style = "notification",
      width = settings.width,
      height = #rows + 2,
      focusable = false,
      redraw = "manual",
      title = title_of(msg),
      render = function()
        return text.stack(fresh.rows)
      end,
    })
    fresh.win:on("close", function()
      if shown[msg.id] == fresh then
        drop(msg.id)
        layout()
      end
    end)
    shown[msg.id] = fresh
    order[#order + 1] = msg.id
    entry = fresh
    fresh.win:mount()
  else
    entry.rows = rows
  end
  entry.height = #rows + 2
  entry.win:update({ height = entry.height, title = title_of(msg) or false })
  entry.win:redraw()
  while #order > settings.max do
    local oldest = order[1]
    local gone = shown[oldest]
    drop(oldest)
    if gone then
      gone.win:unmount()
    end
  end
  layout()
end

---The message changed: redraw its window in place. An id the stack no
---longer holds (dropped by `max`) shows again as new.
function M.update(id, msg, _, opts)
  if shown[id] == nil then
    return M.show(msg, opts)
  end
  M.show(msg, opts)
end

---Take the message's window down and close the gap.
function M.dismiss(id)
  local entry = shown[id]
  if entry == nil then
    return
  end
  entry.win:unmount()
end

---How many windows the stack holds.
---@return integer
function M.count()
  return #order
end

---Take every window down. The messages stay in the history.
function M.close()
  local ids = {}
  for index, id in ipairs(order) do
    ids[index] = id
  end
  for _, id in ipairs(ids) do
    local entry = shown[id]
    drop(id)
    if entry then
      entry.win:unmount()
    end
  end
end

return M
