-- Spinner: the frame of the UI's one spinner clock (`rb.ui.spinner()`,
-- `rb.opt.ui.spinner`), so it keeps no frames of its own. While it spins it
-- asks its window for one render after the clock's interval, through a host
-- timer. Outside a window it asks for a frame (`rb.ui.request_redraw_after`).
--
--   local spin = rb.ui.kit.Spinner.new({ label = "loading" })
--   spin:stop("done")

local Component = require("rb.ui.kit.class").Component
local text = require("rb.ui.kit.text")

---@class rb.ui.kit.SpinnerOpts
---@field label? string After the frame.
---@field styles? { frame?: string, label?: string }

---@class rb.ui.kit.Spinner: rb.ui.kit.Component
---@field spinning boolean
local Spinner = Component:extend("Spinner")

---@param opts rb.ui.kit.SpinnerOpts?
function Spinner:init(opts)
  Spinner.super.init(self, opts)
  self.spinning = true
  self._done = nil
  self._timer = nil
end

---The clock as it stands: the frame that shows now, and its interval.
---@return { frame: string, interval_ms: integer }
function Spinner:clock()
  return rb.ui.spinner()
end

---The frame that shows now, from the one spinner clock.
---@return string
function Spinner:frame()
  return self:clock().frame
end

---Stop spinning and show `label` (default the current label) after a check.
---@param label string?
---@param glyph string? Default `✓`.
function Spinner:stop(label, glyph)
  self.spinning = false
  self._done = { label = label or self.opts.label, glyph = glyph or "✓" }
  if self._timer then
    self._timer:cancel()
    self._timer = nil
  end
  self:redraw()
end

---Spin again.
---@param label string?
function Spinner:start(label)
  self.spinning = true
  self._done = nil
  if label then
    self.opts.label = label
  end
  self:redraw()
end

-- One render after the clock's interval, coalesced: a timer already pending
-- holds.
function Spinner:_tick()
  local interval = self:clock().interval_ms
  local win = self:window()
  if not win then
    rb.ui.request_redraw_after(interval)
    return
  end
  if self._timer and self._timer:pending() then
    return
  end
  self._timer = rb.ui.defer(interval, function()
    self._timer = nil
    if self.spinning then
      win:redraw()
    end
  end)
end

---@return rb.ui.kit.Line
function Spinner:render(_ctx)
  local line = text.line()
  if not self.spinning and self._done then
    line:append(self._done.glyph, "ui.ok")
    if self._done.label then
      line:append(" " .. self._done.label, self:style("label", "ui.kv.value"))
    end
    return line
  end
  line:append(self:frame(), self:style("frame", "ui.spinner"))
  if self.opts.label then
    line:append(" " .. self.opts.label, self:style("label", "ui.kv.value"))
  end
  self:_tick()
  return line
end

return Spinner
