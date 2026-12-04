-- The popup view: one focusable window for a message too long or too rich
-- for a toast. `q` and `<Esc>` close it, `y` copies the whole text, and the
-- newest message replaces what the window holds: one popup at a time.
--
-- Options a route may set: `width` and `max_height` (outer cells, default
-- 76 and 24). The window takes no focus while it is held (`timeout_ms =
-- false` in the route's options is the usual pair).

local Win = require("rb.ui.kit.win")
local Scroll = require("rb.ui.kit.scroll")
local text = require("rb.ui.kit.text")

local M = {}

-- The message the window holds, and the window.
local current
local win

-- The rows of a message: a rule with its title (or kind and level), then
-- the wrapped text. A node body draws as it is: the window measures it.
local function rows_of(msg, width)
  local out = {}
  local head = type(msg.title) == "string" and msg.title ~= "" and msg.title
    or ((msg.kind or "notify") .. " · " .. (msg.level or "info"))
  out[#out + 1] = text.rule(width, { text = head })
  if type(msg.text) == "string" and msg.text ~= "" then
    for _, line in ipairs(text.wrap(msg.text, width)) do
      out[#out + 1] = line
    end
  elseif type(msg.node) == "table" then
    out[#out + 1] = msg.node
  end
  if msg.source ~= nil and msg.source ~= "" then
    out[#out + 1] = ""
    out[#out + 1] = text.line({ { text = msg.source, style = "ui.muted" } })
  end
  return out
end

-- The whole text of a message, for `y`: its text, or the title when it has
-- none.
local function whole(msg)
  if type(msg.text) == "string" and msg.text ~= "" then
    return msg.text
  end
  return type(msg.title) == "string" and msg.title or ""
end

local function build(msg, opts)
  local width = math.min(math.max(type(opts.width) == "number" and opts.width or 76, 30), 200)
  local max_height = math.min(math.max(type(opts.max_height) == "number" and opts.max_height or 24, 4), 60)
  local scroll = Scroll.new({ rows = rows_of(msg, width - 4), wrap = true })
  return Win.new({
    name = "msg-popup",
    style = "dialog",
    title = text.line({ { text = "message", style = "ui.title" } }),
    width = width,
    max_width = "90%",
    max_height = math.max(max_height, 6),
    redraw = "manual",
    child = scroll,
    keys = {
      y = {
        function()
          if current then
            rb.ui.clipboard.copy(whole(current))
          end
        end,
        desc = "copy",
      },
    },
  }), scroll
end

local function open(msg, opts)
  local fresh, scroll = build(msg, opts or {})
  fresh:on("close", function()
    if win == fresh then
      -- The window was closed from inside (`q`, `<Esc>`): the message it
      -- held goes with it, as dismissed. A close this view itself asked for
      -- has cleared `win` first, and a replace has already moved it on.
      win = nil
      local held = current
      current = nil
      if held ~= nil then
        require("rb.ui.msg").dismiss(held.id)
      end
    end
  end)
  win = fresh
  current = msg
  fresh:mount()
end

---Show a message in the window. The one the window held is replaced: its
---own `dismiss` finds no window here and does nothing.
function M.show(msg, opts)
  if win ~= nil then
    local old = win
    win = nil
    current = nil
    old:unmount()
  end
  open(msg, opts)
end

---The message changed: refill the window it fills.
function M.update(id, msg, _, opts)
  if current == nil or current.id ~= id then
    return
  end
  local width = math.min(math.max(type(opts) == "table" and type(opts.width) == "number" and opts.width or 76, 30), 200)
  current = msg
  local child = win and win.child
  if child then
    child:set_rows(rows_of(msg, width - 4))
  end
end

---Close the window when the message it holds goes.
function M.dismiss(id)
  if current ~= nil and current.id == id and win ~= nil then
    local open_win = win
    win = nil
    current = nil
    open_win:unmount()
  end
end

---Close the window, whatever it holds.
function M.close()
  if win ~= nil then
    local open_win = win
    win = nil
    current = nil
    open_win:unmount()
  end
end

return M
