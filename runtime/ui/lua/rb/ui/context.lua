-- `/context`: where the model's context window goes, in a kit window. A
-- gauge of the used share against the window, then a table of the categories
-- the last request was assembled from: the system prompt, the tool schemas,
-- the transcript and the attachments.
--
-- Everything comes from the status snapshot. The categories are estimates
-- made where the request is built, at the same four characters a token the
-- context figure estimates with, so the shares are a guide and not a bill;
-- a figure the daemon has not reported says so instead of showing a guess.
--
-- `rb.ui.context.rows(state, width)` returns the lines, so a panel or
-- another window can show the same thing.

local M = {}

local function kit()
  return rb.ui.kit
end

local function tokens(n)
  n = math.max(0, math.floor((tonumber(n) or 0) + 0.5))
  local function short(value, unit)
    return (string.format("%.1f", value):gsub("%.0$", "")) .. unit
  end
  if n >= 1000000 then
    return short(n / 1000000, "M")
  elseif n >= 1000 then
    return short(n / 1000, "k")
  end
  return tostring(n)
end

-- The categories, in the order they are listed.
local CATEGORIES = {
  { "system", "system prompt" },
  { "tools", "tools" },
  { "messages", "transcript" },
  { "attachments", "attachments" },
}

local function share(n, total)
  if total <= 0 then
    return "0%"
  end
  return string.format("%d%%", math.floor(n * 100 / total + 0.5))
end

local function total_style(row)
  return row.total and "ui.accent" or nil
end

---The table of categories: tokens and share of the whole, with the sum.
---@param breakdown table? `state.status.breakdown`
---@param width integer
---@return table node
function M.breakdown_table(breakdown, width)
  local k = kit()
  local values, total = {}, 0
  for i, cat in ipairs(CATEGORIES) do
    values[i] = tonumber(breakdown and breakdown[cat[1]]) or 0
    total = total + values[i]
  end
  local rows = {}
  for i, cat in ipairs(CATEGORIES) do
    rows[#rows + 1] = {
      category = cat[2],
      tokens = tokens(values[i]),
      share = share(values[i], total),
    }
  end
  rows[#rows + 1] = { category = "total", tokens = tokens(total), share = "100%", total = true }
  local tbl = k.Table.new({
    columns = {
      { key = "category", title = "category", style = total_style },
      { key = "tokens", title = "tokens", align = "right", style = total_style },
      { key = "share", title = "share", align = "right", style = total_style },
    },
    rows = rows,
    gap = 3,
  })
  return tbl:render({ area = { width = width, height = #rows + 2 } })
end

---The lines of the view for `state` at `width`.
---@param state table
---@param width integer
---@return rb.ui.kit.Line[]
function M.rows(state, width)
  local k = kit()
  local text = k.text
  state = type(state) == "table" and state or {}
  local status = type(state.status) == "table" and state.status or {}
  local context = type(status.context) == "table" and status.context or {}
  local used = tonumber(context.used) or 0
  local window = tonumber(context.window)
  local pct = tonumber(context.percent)
  local lines = {}
  if window and window > 0 then
    lines[#lines + 1] = k.Gauge.new({
      label = "context",
      label_width = 12,
      width = math.max(8, math.min(28, width - 12 - 30)),
      ratio = pct and pct / 100 or used / window,
      text = string.format("%d%%  %s / %s", math.floor((pct or used * 100 / window) + 0.5), tokens(used), tokens(window)),
    }):render({ area = { width = width } })
  elseif used > 0 then
    lines[#lines + 1] = text.line({
      { text = tokens(used), style = "ui.kv.value" },
      { text = "  the model's window is not known", style = "ui.muted" },
    })
  else
    lines[#lines + 1] = text.line({ { text = "no response yet", style = "ui.muted" } })
  end
  lines[#lines + 1] = text.line("")
  lines[#lines + 1] = text.rule(width, { text = "breakdown" })
  local breakdown = type(status.breakdown) == "table" and status.breakdown or nil
  if breakdown then
    lines[#lines + 1] = M.breakdown_table(breakdown, width)
    lines[#lines + 1] = text.line({
      { text = "estimated at four characters a token, as the last request was assembled", style = "ui.muted" },
    })
  else
    lines[#lines + 1] = text.line({
      { text = used > 0 and "not reported yet: a response brings it, a compaction or a rewind clears it" or "no response yet", style = "ui.muted" },
    })
  end
  return lines
end

local open_win

---Open the view, or bring the open one to the front.
---@return rb.ui.kit.Win
function M.open()
  local k = kit()
  if open_win and open_win:is_mounted() then
    open_win:focus()
    return open_win
  end
  local scroll = k.Scroll.new({ rows = {} })
  local win
  win = k.Win.new({
    name = "context",
    style = "dialog",
    title = "context",
    redraw = "manual",
    child = scroll,
    keys = { j = "next", k = "prev", gg = "first", G = "last" },
    render = function(_, ctx)
      local width = math.max(20, (ctx.area and ctx.area.width or 72) - 1)
      scroll:set_rows(M.rows(ctx.state, width))
      return scroll
    end,
  })
  -- The figures all arrive in the status snapshot; nothing else moves them.
  local events = rb.ui.on("server.event", function()
    win:redraw()
  end, { types = { "StatusChanged" } })
  win:on("close", function()
    events:remove()
    if open_win == win then
      open_win = nil
    end
  end)
  open_win = win
  return win:mount()
end

return M
