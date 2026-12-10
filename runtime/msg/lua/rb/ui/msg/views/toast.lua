-- The toast view: a stack of small windows at the top right, in the
-- notification band (zindex 200), newest at the top. A message's rows are
-- wrapped here, once, at a width the view picks, so the height of every
-- window is known before it draws and the stack never overlaps.
--
-- Options a route may set: `max` (how many show at once, default 5, 1..20),
-- `width` (outer cells; the default is 45% of the screen, 48 to 90 cells),
-- `max_lines` (text rows per message, default 6), `top_down` (default true:
-- the newest at the top, the rest pushed down; false stacks the newest
-- under the older ones) and `fade_ms` (how long the last stretch of a
-- toast's time is spent fading into the screen, default 600, 0 for none).
-- The last shown message's `top_down` orders the whole stack.
--
-- A toast is for a short, readable sentence. A message that has a `detail`
-- (code to copy, a long explanation) keeps it in the history: the toast
-- draws a muted hint line that points to `/messages`, where the whole
-- message reads and `y` copies it.
--
-- The last `fade_ms` of the time the core gives a message (`timing`), the
-- window blends toward the screen under it in a few steps (the window's
-- `blend`), then the core takes it down. A screen with no RGB colors under
-- the window cannot blend: the window then stays as it is until it goes.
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

-- The hint a toast with a `detail` ends in.
local DETAIL_HINT = "details: /messages"

-- The fade: the share of a toast's time spent on it is at most a third; it
-- goes in `FADE_STEPS` equal steps of the window's `blend`.
local FADE_MS = 600
local FADE_STEPS = 6
local MIN_STEP_MS = 40

-- The auto width: this share of the screen, between these cells.
local WIDTH_SHARE = 0.45
local MIN_AUTO_WIDTH = 48
local MAX_AUTO_WIDTH = 90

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
  local width = clamp(opts.width, 20, 120, nil)
  if width == nil then
    -- A share of the screen, so a wide terminal reads comfortably, kept off
    -- the screen's own edges.
    local cols = rb.ui.screen().width
    if cols < 1 then
      -- Before the first frame the screen has no size yet.
      cols = 120
    end
    width = math.floor(cols * WIDTH_SHARE)
    width = math.max(MIN_AUTO_WIDTH, math.min(MAX_AUTO_WIDTH, width))
    width = math.max(20, math.min(width, cols - 4))
  end
  return {
    max = clamp(opts.max, 1, 20, 5),
    width = width,
    max_lines = clamp(opts.max_lines, 1, 40, 6),
    top_down = opts.top_down ~= false,
    fade_ms = clamp(opts.fade_ms, 0, 5000, FADE_MS),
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
  if type(msg.detail) == "string" and msg.detail ~= "" then
    rows[#rows + 1] = text.line({ { text = text.ellipsize(DETAIL_HINT, inner), style = "ui.muted" } })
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

-- Stop the fade of a toast, and clear what it has done to the window.
local function stop_fade(entry, reset)
  if entry.fade ~= nil then
    entry.fade:cancel()
    entry.fade = nil
  end
  if reset and entry.blended then
    entry.blended = false
    if entry.win:is_mounted() then
      entry.win:update({ blend = 0 })
    end
  end
end

-- Fade the toast over the last stretch of `timeout` ms (counted from now):
-- `FADE_STEPS` steps of the window's blend, the last one short of gone. The
-- core takes the window down at `timeout`. Nothing for a toast that is held
-- (`timeout` false) or whose time is too short for steps of `MIN_STEP_MS`.
local function schedule_fade(entry, timeout, fade_ms)
  stop_fade(entry, true)
  if type(timeout) ~= "number" or fade_ms <= 0 then
    return
  end
  local span = math.min(fade_ms, timeout // 3)
  local step_ms = span // FADE_STEPS
  if step_ms < MIN_STEP_MS then
    return
  end
  local function step(index)
    entry.fade = nil
    if not entry.win:is_mounted() then
      return
    end
    entry.blended = true
    entry.win:update({ blend = math.floor(index * 100 / (FADE_STEPS + 1)) })
    if index < FADE_STEPS then
      entry.fade = rb.ui.defer(step_ms, function()
        step(index + 1)
      end)
    end
  end
  entry.fade = rb.ui.defer(timeout - step_ms * FADE_STEPS, function()
    step(1)
  end)
end

local function drop(id)
  local entry = shown[id]
  if entry ~= nil then
    stop_fade(entry, false)
  end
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
function M.show(msg, opts, timing)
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
  schedule_fade(entry, timing and timing.timeout_ms, settings.fade_ms)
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
function M.update(id, msg, _, opts, timing)
  M.show(msg, opts, timing)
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
