-- `/usage`: the account-wide limits each provider reports, one tab per
-- provider. Session token totals are in `/status`; this view reads only the
-- usage snapshot (`state.provider_usage`), so an init.lua can replace it.
--
-- The window renders on open, on a key, and when a usage event arrives
-- (`redraw = "manual"`). The tabs are rebuilt only when a report came in.

local M = {}

-- `3h`, `7d`, `90s`: the length of a limit window.
local function span(seconds)
  if seconds % 86400 == 0 then
    return math.floor(seconds / 86400) .. "d"
  elseif seconds % 3600 == 0 then
    return math.floor(seconds / 3600) .. "h"
  end
  return seconds .. "s"
end

-- `in 2h`, `in 3d`, `now`: how far off `epoch_s` is.
local function from_now(epoch_s)
  local left = epoch_s - os.time()
  if left <= 0 then
    return "now"
  elseif left < 3600 then
    return "in " .. math.ceil(left / 60) .. "m"
  elseif left < 86400 then
    return "in " .. math.ceil(left / 3600) .. "h"
  end
  return "in " .. math.ceil(left / 86400) .. "d"
end

---The rows of one limit window: a gauge of the share used, then its length
---and its reset. A figure the provider did not send says so.
---@param label string
---@param window table?
---@param width integer
---@return table[]
function M.window_rows(label, window, width)
  local kit = rb.ui.kit
  local key_width = 10
  if type(window) ~= "table" then
    return kit.text.kv_lines({ { label, { { text = "not reported", style = "ui.muted" } } } }, {
      width = width,
      key_width = key_width,
    })
  end
  local left = tonumber(window.percent_left)
  local rows = {
    kit.Gauge.new({
      label = label,
      label_width = key_width + 2,
      width = math.max(8, math.min(28, width - key_width - 2 - 18)),
      ratio = left and (1 - left / 100) or nil,
      text = left and string.format("%g%% remaining", left) or "percentage unknown",
    }):render({ area = { width = width } }),
  }
  local facts = {}
  local seconds = tonumber(window.limit_window_seconds)
  if seconds and seconds > 0 then
    facts[#facts + 1] = { "", { { text = span(seconds) .. " window", style = "ui.muted" } } }
  end
  local epoch = tonumber(window.reset_at_ms)
  if epoch and epoch > 0 then
    local at = math.floor(epoch / 1000)
    facts[#facts + 1] = { "", {
      { text = "resets " .. os.date("!%Y-%m-%d %H:%M UTC", at), style = "ui.kv.value" },
      { text = " (" .. from_now(at) .. ")", style = "ui.muted" },
    } }
  else
    facts[#facts + 1] = { "", { { text = "reset unknown", style = "ui.muted" } } }
  end
  for _, line in ipairs(kit.text.kv_lines(facts, { width = width, key_width = key_width })) do
    rows[#rows + 1] = line
  end
  return rows
end

---The rows of one provider's report at `width`.
---@param item table? `state.provider_usage[name]`
---@param width integer
---@return table[]
function M.provider_rows(item, width)
  local muted = function(s)
    return { { text = s, style = "ui.muted" } }
  end
  if type(item) ~= "table" then
    return { muted("No usage report") }
  elseif item.state == "error" then
    return { { { text = "Error: ", style = "ui.err" }, { text = tostring(item.detail or "unavailable"), style = "ui.kv.value" } } }
  elseif item.state == "absent" then
    return { muted("No usage report") }
  elseif item.state ~= "available" then
    return { muted("Usage not supported by this provider") }
  end
  local detail = type(item.detail) == "table" and item.detail or {}
  local primary = detail.five_hour
  local label = (type(primary) == "table" and tonumber(primary.limit_window_seconds) == 18000) and "five-hour" or "primary"
  local rows = M.window_rows(label, primary, width)
  rows[#rows + 1] = ""
  for _, row in ipairs(M.window_rows("weekly", detail.weekly, width)) do
    rows[#rows + 1] = row
  end
  return rows
end

---The tabs for `state`: one per provider, by name, a failed report badged.
---@param state table
---@return rb.ui.kit.Tab[]
function M.tabs(state)
  local kit = rb.ui.kit
  local usage = type(state) == "table" and type(state.provider_usage) == "table" and state.provider_usage or {}
  local names = {}
  for name in pairs(usage) do
    names[#names + 1] = name
  end
  table.sort(names)
  local tabs = {}
  for _, name in ipairs(names) do
    local item = usage[name]
    local failed = type(item) == "table" and item.state == "error"
    tabs[#tabs + 1] = {
      id = name,
      label = name,
      badge = failed and "!" or nil,
      badge_level = "err",
      component = kit.Scroll.new({
        rows = function(width)
          return M.provider_rows(item, width)
        end,
      }),
    }
  end
  if #tabs == 0 then
    tabs[1] = {
      id = "",
      label = "providers",
      component = kit.Scroll.new({ rows = {}, empty = "No registered providers reported yet" }),
    }
  end
  return tabs
end

local open_view

---Open the view, or bring the open one forward.
---@return rb.ui.kit.Win
function M.open()
  local kit = rb.ui.kit
  if open_view and open_view.win:is_mounted() then
    open_view.win:focus()
    return open_view.win
  end
  local view = { stale = true }
  view.tabs = kit.Tabs.new({ tabs = M.tabs({}) })
  view.win = kit.Win.new({
    name = "usage",
    style = "float",
    title = "usage",
    redraw = "manual",
    child = view.tabs,
    keys = {
      gg = "first",
      G = "last",
      r = {
        function()
          rb.ui.action.run("usage.refresh")
          rb.ui.schedule(function()
            view.win:redraw()
          end)
        end,
        desc = "refresh",
      },
    },
    render = function(_, ctx)
      local state = ctx.state or {}
      if view.stale then
        view.stale = false
        view.tabs:set_tabs(M.tabs(state))
      end
      if not state.provider_usage_pending then
        return view.tabs
      end
      return kit.layout.col({
        kit.text.line({
          { text = "Loading provider usage… ", style = "ui.warn" },
          { text = "the report below may be stale", style = "ui.muted" },
        }),
        { child = view.tabs, size = { grow = 1 } },
      })
    end,
  })
  local events = rb.ui.on("server.event", function()
    view.stale = true
    view.win:redraw()
  end, { types = { "ProviderUsageList", "ProviderUsageInvalidated", "ProviderUsageFailed" } })
  view.win:on("close", function()
    events:remove()
    if open_view == view then
      open_view = nil
    end
  end)
  open_view = view
  return view.win:mount()
end

return M
