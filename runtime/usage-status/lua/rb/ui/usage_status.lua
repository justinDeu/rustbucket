-- The usage segments of the statusline: context, cost, limits and cache.
-- Each reads the daemon's status snapshot (`state.status`), so every client
-- shows the same figures. Options reach `configure` from the plugin's setup,
-- and a segment an init.lua UI callback places through `rb.ui.statusline.segment_render`
-- reads the same ones.

local M = {}

M.defaults = {
  segments = { "context", "limits", "cost" },
  group = "left",
  warn_context_pct = 80,
  error_context_pct = 95,
  cost_decimals = 2,
}

local settings = {
  warn_context_pct = M.defaults.warn_context_pct,
  error_context_pct = M.defaults.error_context_pct,
  cost_decimals = M.defaults.cost_decimals,
}

local function whole(value, fallback, min, max)
  local n = math.tointeger(tonumber(value))
  if not n or n < min or n > max then
    return fallback
  end
  return n
end

-- Keep redraws robust even when a caller supplies unvalidated plugin options.
function M.configure(opts)
  settings.warn_context_pct = whole(opts.warn_context_pct, M.defaults.warn_context_pct, 1, 100)
  settings.error_context_pct = whole(opts.error_context_pct, M.defaults.error_context_pct, 1, 100)
  settings.cost_decimals = whole(opts.cost_decimals, M.defaults.cost_decimals, 0, 4)
end

local function status(state)
  local snapshot = state and state.status
  return type(snapshot) == "table" and snapshot or {}
end

-- Token counts as the status line shows them: `842`, `24.1k`, `200k`, `1.2M`.
function M.tokens(n)
  n = math.max(0, math.floor((tonumber(n) or 0) + 0.5))
  local function short(value, unit)
    local text = string.format("%.1f", value)
    return (text:gsub("%.0$", "")) .. unit
  end
  if n >= 1000000 then
    return short(n / 1000000, "M")
  elseif n >= 1000 then
    return short(n / 1000, "k")
  end
  return tostring(n)
end

-- The color of a share of a budget that is used: the body color while there
-- is room, the warning color from `warn` percent and the error color from
-- `error` percent.
local function pressure(used_pct, calm)
  if used_pct >= settings.error_context_pct then
    return "status.err"
  elseif used_pct >= settings.warn_context_pct then
    return "status.warn"
  end
  return calm
end

-- What the last request put in the model's window, as real numbers and then
-- the share: `ctx 24.1k/200k (12%)`. The daemon works the share out and sends
-- it; a window the catalog does not know leaves only the count.
rb.ui.statusline.segment("context", {
  render = function(state)
    local context = status(state).context
    if type(context) ~= "table" then
      return nil
    end
    local used = tonumber(context.used) or 0
    local window = tonumber(context.window)
    local pct = tonumber(context.percent)
    if used <= 0 and not pct then
      return nil
    end
    if not window or window <= 0 or not pct then
      return { text = "ctx " .. M.tokens(used), style = "body" }
    end
    local style = pressure(pct, "body")
    local rest = style == "body" and "body.dim" or style
    return {
      text = string.format("ctx %s/%s (%d%%)", M.tokens(used), M.tokens(window), math.floor(pct + 0.5)),
      style = style,
      spans = {
        { text = "ctx " .. M.tokens(used) .. "/" .. M.tokens(window), style = style },
        { text = " (" .. tostring(math.floor(pct + 0.5)) .. "%)", style = rest },
      },
    }
  end,
})

-- Dollars with the configured decimals below $100, then whole dollars, then
-- thousands. An amount under half the last decimal shows as "less than".
local function money(dollars)
  local decimals = settings.cost_decimals
  local step = 10 ^ -decimals
  if dollars < step / 2 then
    return string.format("<$%." .. decimals .. "f", step)
  elseif dollars < 100 then
    return string.format("$%." .. decimals .. "f", dollars)
  elseif dollars < 10000 then
    return string.format("$%.0f", dollars)
  end
  return string.format("$%.1fk", dollars / 1000)
end

-- The running total in dollars. The daemon prices each response at the model
-- that answered it, so a mid-session switch cannot skew it. Hidden while the
-- total is zero (nothing billed yet, or a plan covers the use) and when the
-- daemon could not price a response.
rb.ui.statusline.segment("cost", {
  render = function(state)
    local dollars = tonumber(status(state).session_cost)
    if not dollars or dollars <= 0 then
      return nil
    end
    return { text = money(dollars), style = "body.dim" }
  end,
})

-- The subscription windows a provider reports, as the share still left in the
-- 5-hour window and in the weekly cap: `5h 40% left`. A window turns to the
-- warning color once 80% of it is used, and to the error color at 95%.
rb.ui.statusline.segment("limits", {
  render = function(state)
    local limits = status(state).rate_limits
    if type(limits) ~= "table" then
      return nil
    end
    local function left(window)
      local pct = type(window) == "table" and tonumber(window.percent_left)
      return pct and math.floor(pct + 0.5) or nil
    end
    local spans = {}
    for _, window in ipairs({ { "5h", left(limits.five_hour) }, { "wk", left(limits.weekly) } }) do
      if window[2] then
        if #spans > 0 then
          spans[#spans + 1] = { text = " · ", style = "ui.statusline.sep" }
        end
        spans[#spans + 1] = {
          text = string.format("%s %d%% left", window[1], window[2]),
          style = pressure(100 - window[2], "body.dim"),
        }
      end
    end
    if #spans == 0 then
      return nil
    end
    local text = {}
    for _, span in ipairs(spans) do
      text[#text + 1] = span.text
    end
    return { text = table.concat(text), style = spans[1].style, spans = spans }
  end,
})

-- The share of the last request's prompt the provider read from its cache.
-- Hidden until a response arrives, and for a provider that reports no cache
-- tokens.
rb.ui.statusline.segment("cache", {
  render = function(state)
    local usage = status(state).last_usage
    if type(usage) ~= "table" then
      return nil
    end
    local read = tonumber(usage.cache_read) or 0
    local write = tonumber(usage.cache_write) or 0
    local prompt = (tonumber(usage.input) or 0) + read + write
    if prompt <= 0 or read + write <= 0 then
      return nil
    end
    return { text = "cache " .. math.floor(read * 100 / prompt + 0.5) .. "%", style = "body.dim" }
  end,
})

return M
