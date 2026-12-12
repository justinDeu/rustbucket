-- How big the question cards draw, from the options (`rb.opt.ui.question`)
-- and the screen: one place for the form card and the model's ask card.

local M = {}

---The card's width on a screen `screen_w` wide: `bounds.ratio` percent of
---it, held between `bounds.min` and `bounds.max`, and never past the screen
---less a cell of margin on each side.
---@param bounds table `{ min, max, ratio? }`, the `width` option.
---@param screen_w integer
---@return integer
function M.width(bounds, screen_w)
  local want = math.floor(screen_w * (bounds.ratio or 100) / 100)
  local width = math.min(bounds.max, math.max(bounds.min, want))
  return math.max(1, math.min(width, screen_w - 2))
end

---The card's height: its content's `natural` rows, raised to the floor the
---`height` option sets (`bounds.ratio` percent of the screen, at least
---`bounds.min` rows, a row of margin top and bottom at most), and never
---past the screen.
---@param natural integer
---@param bounds table `{ min, ratio }`, the `height` option.
---@param screen_h integer
---@return integer
function M.height(natural, bounds, screen_h)
  local floor = math.max(bounds.min, math.floor(screen_h * bounds.ratio / 100))
  floor = math.min(floor, math.max(1, screen_h - 2))
  return math.min(math.max(natural, floor), screen_h)
end

return M
