-- Gauge: a bar for a share of a budget, one row high: label, bar, figure.
-- The bar takes the warning color from `levels.warn` and the error color from
-- `levels.err` (shares of 1), so a context window or a rate limit reads at a
-- glance.
--
--   rb.ui.kit.Gauge.new({ label = "context", ratio = 0.42, text = "84k / 200k" })
--   rb.ui.kit.gauge.bar(0.42, 20)       -- the spans of a bar alone

local Component = require("rb.ui.kit.class").Component
local text = require("rb.ui.kit.text")

---@class rb.ui.kit.GaugeOpts
---@field ratio? number 0..1. nil draws an empty track and `unknown`.
---@field value? number With `max`, instead of `ratio`.
---@field max? number
---@field label? string Before the bar.
---@field label_width? integer Cells the label takes. Default its width plus 2.
---@field text? string After the bar. Default the percent.
---@field width? integer Cells of the bar, at most what the row leaves. Default `rb.ui.kit.gauge.max_width`.
---@field levels? { warn?: number, err?: number } Default 0.8 and 0.95.
---@field styles? { label?: string, track?: string, ok?: string, warn?: string, err?: string, text?: string } `ok` is the fill below the warning level.

---@class rb.ui.kit.Gauge: rb.ui.kit.Component
local Gauge = Component:extend("Gauge")

local M = { Gauge = Gauge }

---The widest a bar is unless a gauge says otherwise: wide enough to read,
---short enough that the figure stays near it.
M.max_width = 32

---@param opts rb.ui.kit.GaugeOpts?
function Gauge:init(opts)
  Gauge.super.init(self, opts)
end

---The share, 0..1, or nil when it is not known.
---@return number?
function Gauge:ratio()
  local opts = self.opts
  local ratio = opts.ratio
  if ratio == nil and opts.value and opts.max and opts.max > 0 then
    ratio = opts.value / opts.max
  end
  if ratio == nil or ratio ~= ratio then
    return nil
  end
  return math.max(0, math.min(1, ratio))
end

---Set the share, or `value` of `max`.
---@param ratio number?
---@param max number?
function Gauge:set(ratio, max)
  if max then
    self.opts.value, self.opts.max, self.opts.ratio = ratio, max, nil
  else
    self.opts.ratio = ratio
  end
  self:redraw()
end

---The style name of `ratio` for these levels: `ui.gauge`, `ui.gauge.warn` or
---`ui.gauge.err`.
---@param ratio number?
---@param levels { warn?: number, err?: number }?
---@return string
function M.level_style(ratio, levels)
  levels = levels or {}
  if ratio == nil then
    return "ui.gauge.track"
  elseif ratio >= (levels.err or 0.95) then
    return "ui.gauge.err"
  elseif ratio >= (levels.warn or 0.8) then
    return "ui.gauge.warn"
  end
  return "ui.gauge"
end

---The spans of a bar `width` cells wide filled to `ratio`.
---@param ratio number?
---@param width integer
---@param opts { style?: string, track?: string, levels?: { warn?: number, err?: number } }?
---@return rb.ui.kit.Span[]
function M.bar(ratio, width, opts)
  opts = opts or {}
  width = math.max(0, width)
  local filled = ratio and math.floor(ratio * width + 0.5) or 0
  if ratio and ratio > 0 and filled == 0 and width > 0 then
    filled = 1
  end
  local spans = {}
  if filled > 0 then
    spans[#spans + 1] = { text = string.rep("━", filled), style = opts.style or M.level_style(ratio, opts.levels) }
  end
  if width - filled > 0 then
    spans[#spans + 1] = { text = string.rep("━", width - filled), style = opts.track or "ui.gauge.track" }
  end
  return spans
end

---@param ctx { area: { width: integer } }
---@return rb.ui.kit.Line
function Gauge:render(ctx)
  local width = math.max(1, math.tointeger(ctx.area and ctx.area.width) or 40)
  local opts = self.opts
  local ratio = self:ratio()
  local line = text.line()
  if opts.label then
    local lw = opts.label_width or (text.width(opts.label) + 2)
    line:append(text.pad(opts.label, lw), self:style("label", "ui.kv.key"))
  end
  local figure = opts.text
  if figure == nil then
    figure = ratio and string.format("%d%%", math.floor(ratio * 100 + 0.5)) or "unknown"
  end
  local tail = figure ~= "" and ("  " .. figure) or ""
  local room = math.max(4, width - line:width() - text.width(tail))
  local bar_width = math.min(opts.width or M.max_width, room)
  local levels = opts.levels
  local level = M.level_style(ratio, levels)
  local fill = ratio and self:style(level == "ui.gauge" and "ok" or level:match("[^.]+$"), level)
  for _, span in ipairs(M.bar(ratio, bar_width, { style = fill, track = self:style("track", "ui.gauge.track") })) do
    line:append(span.text, span.style)
  end
  if tail ~= "" then
    line:append(tail, ratio and self:style("text", "ui.kv.value") or "ui.muted")
  end
  return line:truncate(width)
end

M.new = Gauge.new

return M
