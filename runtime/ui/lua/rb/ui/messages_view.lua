-- `/messages`: the history ring of `rb.ui.msg` (runtime/doc/msg.md) as a
-- window, in the shape of /jobs and /keys. The newest message is on top; a
-- tab holds everything and one each the errors and the warnings, badged
-- with their counts. `enter` reads a whole message in a popup, `y` copies
-- one (its `detail`, the code a toast points here for, when it has one),
-- and `/messages clear` empties the ring (the command lives in
-- commands.lua).
--
-- The window renders when a message is reported (`rb.ui.msg.on`), on a key
-- and on resize, never per frame: the rows are read out of the ring at each
-- render.

local msg = require("rb.ui.msg")

local M = {}

-- The style of a level, one every theme ships (runtime/themes).
local LEVEL_STYLE = {
  error = "ui.msg.err",
  warn = "ui.msg.warn",
  info = "ui.msg.info",
  debug = "ui.msg.debug",
}

-- The tabs: everything, then one per level worth a count of its own.
local TABS = {
  { id = "", level = nil, label = "All", badge_level = "info", empty = "Nothing yet: what the UI wants to say lands here" },
  { id = "errors", level = "error", label = "Errors", badge_level = "err", empty = "No errors" },
  { id = "warnings", level = "warn", label = "Warnings", badge_level = "warn", empty = "No warnings" },
}

-- The body of a row: the text up to the first newline, a node's stand-in,
-- or the title when the message has no text.
local function first_line(rec)
  local body = rec.text
  if type(body) == "string" and body ~= "" then
    return (body:match("^[^\r\n]*"))
  end
  if rec.node ~= nil then
    return "(a node body)"
  end
  return rec.title ~= nil and tostring(rec.title) or ""
end

---The ring as rows, newest first: when it was said, at what level, who said
---it, and the first line of what it says. `id` is the message's own, so the
---cursor follows a message the ring replaced.
---@return table[]
function M.rows()
  local out = {}
  for _, rec in ipairs(msg.history()) do
    out[#out + 1] = {
      id = rec.id,
      rec = rec,
      time = rec.at ~= nil and os.date("%H:%M:%S", rec.at) or "",
      level = rec.level or "info",
      source = rec.source ~= nil and tostring(rec.source) or "",
      message = first_line(rec),
    }
  end
  return out
end

---The whole message as rows for the popup: what it is, then all of it.
---@param rec table A history record.
---@param width integer
---@return table[]
function M.detail(rec, width)
  local text = rb.ui.kit.text
  local facts = {
    { "level", tostring(rec.level or "info") },
    { "kind", tostring(rec.kind or "notify") },
    { "source", rec.source ~= nil and tostring(rec.source) or nil },
    { "at", rec.at ~= nil and os.date("%Y-%m-%d %H:%M:%S", rec.at) or nil },
  }
  if tonumber(rec.updates or 0) > 0 then
    facts[#facts + 1] = { "updates", tostring(rec.updates) }
  end
  if rec.dismissed then
    facts[#facts + 1] = { "dismissed", "yes" }
  end
  local rows = {}
  for _, line in ipairs(text.kv_lines(facts, { width = width, key_width = 8 })) do
    rows[#rows + 1] = line
  end
  rows[#rows + 1] = text.rule(width)
  if rec.title ~= nil then
    rows[#rows + 1] = { { text = tostring(rec.title), style = "ui.msg.title" } }
  end
  local body = 0
  if type(rec.text) == "string" then
    for line in (rec.text .. "\n"):gmatch("(.-)\n") do
      rows[#rows + 1] = line
      body = body + 1
    end
  end
  if body == 0 then
    rows[#rows + 1] = rec.node ~= nil
        and { { text = "(a node body: the view that drew it renders it)", style = "ui.muted" } }
        or { { text = "(no text)", style = "ui.muted" } }
  end
  -- What a toast was too short to hold: the code to copy, the long
  -- explanation. `y` copies exactly this.
  if type(rec.detail) == "string" and rec.detail ~= "" then
    rows[#rows + 1] = text.rule(width)
    for line in (rec.detail .. "\n"):gmatch("(.-)\n") do
      rows[#rows + 1] = { { text = line, style = "ui.kv.value" } }
    end
  end
  return rows
end

-- The whole message in a box of its own, over the list.
local function open_detail(rec)
  local kit = rb.ui.kit
  kit.Win.new({
    name = "message",
    style = "dialog",
    title = rec.title ~= nil and tostring(rec.title) or "message",
    child = kit.Scroll.new({
      rows = function(width)
        return M.detail(rec, width)
      end,
    }),
  }):mount()
end

-- Copy the message, and say what happened. A message with a `detail` copies
-- that: it is what the toast pointed here for.
local function copy(rec)
  local body = type(rec.text) == "string" and rec.text or tostring(rec.title or "")
  if type(rec.detail) == "string" and rec.detail ~= "" then
    body = rec.detail
  end
  if body == "" then
    rb.ui.notify({ text = "nothing to copy", level = "warn" })
  elseif rb.ui.clipboard.copy(body) then
    rb.ui.notify({ text = "copied message" })
  else
    rb.ui.notify({ text = "copy failed", level = "warn" })
  end
end

local function columns()
  return {
    { key = "time", title = "time", width = 8, style = "ui.muted" },
    {
      key = "level",
      title = "level",
      width = 5,
      style = function(row)
        return LEVEL_STYLE[row.level] or LEVEL_STYLE.info
      end,
    },
    { key = "source", title = "source", width = 12, style = "ui.muted" },
    { key = "message", title = "message", width = { grow = 1 } },
  }
end

-- Fill the tabs from the ring and badge each with its count.
local function refill(tabbed, tables)
  local rows = M.rows()
  local counts = {}
  for _, row in ipairs(rows) do
    counts[row.level] = (counts[row.level] or 0) + 1
  end
  for _, def in ipairs(TABS) do
    local kept = rows
    if def.level ~= nil then
      kept = {}
      for _, row in ipairs(rows) do
        if row.level == def.level then
          kept[#kept + 1] = row
        end
      end
    end
    tables[def.id]:set_rows(kept)
    local count = def.level == nil and #rows or (counts[def.level] or 0)
    tabbed:set_badge(def.id, count > 0 and count or nil, def.badge_level)
  end
end

-- The window that is open, so a second /messages brings it forward.
local open_win

---Open the view over the history ring, or bring the open one forward.
---@return rb.ui.kit.Win
function M.open()
  local kit = rb.ui.kit
  if open_win and open_win:is_mounted() then
    open_win:focus()
    return open_win
  end
  local tables, tabs = {}, {}
  for _, def in ipairs(TABS) do
    local tbl = kit.Table.new({
      selectable = true,
      empty = def.empty,
      columns = columns(),
    })
    tbl:on("submit", function(_, row)
      if row ~= nil then
        open_detail(row.rec)
      end
    end)
    tables[def.id] = tbl
    tabs[#tabs + 1] = { id = def.id, label = def.label, component = tbl }
  end
  local tabbed = kit.Tabs.new({ tabs = tabs })
  local function selected()
    local tab = tabbed:active()
    return tab ~= nil and tab.component:selected() or nil
  end
  local win
  win = kit.Win.new({
    name = "messages",
    style = "float",
    title = "messages",
    redraw = "manual",
    child = tabbed,
    keys = {
      y = {
        function()
          local row = selected()
          if row ~= nil then
            copy(row.rec)
          end
        end,
        desc = "copy",
      },
    },
    render = function()
      refill(tabbed, tables)
      return tabbed
    end,
  })
  -- What the ring holds changes as messages are reported.
  local events = msg.on(function()
    win:redraw()
  end)
  win:on("close", function()
    events.remove()
    if open_win == win then
      open_win = nil
    end
  end)
  open_win = win
  return win:mount()
end

return M
