-- `/cost`: what the session has spent, in a kit window. One table row per
-- response the session booked — when, on which model, the tokens as they
-- were billed, and what they cost — with a total row per model under them
-- and the session's total at the foot.
--
-- The rows come from the daemon's ledger (`state.cost`): the command asks
-- for a report, and each response's usage event appends the row it booked.
-- A price the catalog does not have says "unknown", never $0.
--
-- `rb.ui.cost.rows(state)` returns the table rows, so a panel or another
-- window can show the same thing.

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

local function money(dollars)
  if dollars == 0 then
    return "$0.00"
  elseif dollars < 0.005 then
    return "<$0.01"
  elseif dollars < 100 then
    return string.format("$%.2f", dollars)
  elseif dollars < 10000 then
    return string.format("$%.0f", dollars)
  end
  return string.format("$%.1fk", dollars / 1000)
end

-- `sonnet-4-6` from `anthropic/claude-sonnet-4-6`.
local function short_model(model)
  model = tostring(model or "")
  return model:match("([^/]+)$") or model
end

local function cache_tokens(usage)
  local read = tonumber(usage and usage.cache_read_tokens) or 0
  local write = tonumber(usage and usage.cache_creation_tokens) or 0
  return read + write
end

-- `unknown`, never a guess: a cost is nil until the catalog prices the model.
local function cost_span(value)
  if tonumber(value) == nil then
    return { text = "unknown", style = "ui.muted" }
  end
  return money(value)
end

local function total_style(row)
  return row.total and "ui.accent" or nil
end

local function columns()
  return {
    { key = "time", title = "time", width = 8, style = total_style },
    { key = "model", title = "model", width = { grow = 1 }, style = total_style },
    { key = "input", title = "in", align = "right", style = total_style },
    { key = "output", title = "out", align = "right", style = total_style },
    { key = "cache", title = "cache", align = "right", style = total_style },
    { key = "cost", title = "cost", align = "right", style = total_style, format = cost_span },
  }
end

local function row_of(time, entry, total)
  local usage = type(entry) == "table" and type(entry.usage) == "table" and entry.usage or {}
  return {
    time = time or "",
    model = short_model(entry and entry.model),
    input = tokens(usage.input_tokens),
    output = tokens(usage.output_tokens),
    cache = tokens(cache_tokens(usage)),
    cost = entry and entry.cost_usd or nil,
    total = total or nil,
  }
end

---The table rows for `state`: one per booked response, newest last, then a
---total row per model, in the order the daemon sums them.
---@param state table
---@return table[]
function M.rows(state)
  local cost = type(state) == "table" and type(state.cost) == "table" and state.cost or {}
  local rows = {}
  for _, turn in ipairs(type(cost.turns) == "table" and cost.turns or {}) do
    local at = tonumber(turn.at_ms)
    rows[#rows + 1] = row_of(at and os.date("%H:%M:%S", math.floor(at / 1000)) or "", turn)
  end
  for _, model in ipairs(type(cost.models) == "table" and cost.models or {}) do
    rows[#rows + 1] = row_of(nil, model, true)
  end
  return rows
end

---The line at the foot: how many turns the ledger holds and the session's
---own total, which is unknown while any response went unpriced.
---@param state table
---@return rb.ui.kit.Line
function M.footer(state)
  local text = kit().text
  local cost = type(state) == "table" and type(state.cost) == "table" and state.cost or {}
  local n = type(cost.turns) == "table" and #cost.turns or 0
  local total = tonumber(cost.session_cost)
  local spans = {
    { text = string.format("%d turn%s booked", n, n == 1 and "" or "s"), style = "ui.muted" },
  }
  if n > 0 then
    if total ~= nil then
      spans[#spans + 1] = { text = "  ·  session " .. money(total), style = "ui.kv.value" }
    else
      spans[#spans + 1] = { text = "  ·  session cost unknown", style = "ui.muted" }
    end
  end
  return text.line(spans)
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
  local tbl = k.Table.new({ columns = columns(), empty = "No responses booked yet" })
  local win
  win = k.Win.new({
    name = "cost",
    style = "float",
    title = "cost",
    redraw = "manual",
    child = tbl,
    keys = { j = "next", k = "prev", gg = "first", G = "last" },
    render = function(_, ctx)
      local state = ctx.state or {}
      tbl:set_rows(M.rows(state))
      if #tbl:rows() == 0 then
        return tbl
      end
      local width = math.max(20, ctx.area and ctx.area.width or 72)
      return k.layout.col({
        { child = tbl, size = { grow = 1 } },
        k.text.rule(width, { style = "ui.rule" }),
        M.footer(state),
      })
    end,
  })
  -- A response appends its row; the report the command asked for replaces
  -- the ledger. Nothing else moves the figures.
  local events = rb.ui.on("server.event", function()
    win:redraw()
  end, { types = { "UsageUpdated", "CostReport" } })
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
