-- The clue box, as mini.clue: while a chord waits, a small window at the
-- bottom right lists the keys that can follow and what each does. It takes
-- no focus and no keys. One window serves every chord: `show` fills it,
-- `hide` takes it down.
--
--   rb.ui.on("keys.pending", function(ctx) rb.ui.kit.clue.show(ctx) end)
--   rb.ui.on("keys.done", function() rb.ui.kit.clue.hide() end)
--
-- `ctx` is the `keys.pending` context: `typed` (the title) and `next`, rows
-- of `{ key, action?, desc?, more }`. `clue.opts` sets its look; patch it in
-- `init.lua`.

local M = {}

---@class rb.ui.kit.ClueOpts
---@field max_rows integer Rows listed; the rest are counted. Default 12.
---@field min_width integer Default 20.
---@field max_width integer Default 70.
---@field row integer Offset from the bottom edge. Default -1.
---@field col integer Offset from the right edge. Default -1.
---@field zindex integer Default 250, over other windows.
---@field win table More `rb.ui.kit.Win` fields.
M.opts = {
  max_rows = 12,
  min_width = 20,
  max_width = 70,
  row = -1,
  col = -1,
  zindex = 250,
  win = {},
}

M.win = nil
M.hints = nil

---Show the keys `ctx.next` lists, titled `ctx.typed`. No rows hides it.
---@param ctx { typed?: string, next?: rb.ui.kit.HintRow[] }
---@return rb.ui.kit.Win?
function M.show(ctx)
  local rows = ctx and ctx.next or {}
  if #rows == 0 then
    M.hide()
    return nil
  end
  local kit = require("rb.ui.kit")
  local opts = M.opts
  if not M.hints then
    M.hints = kit.KeyHints.new({ layout = "column", max_rows = opts.max_rows })
  end
  M.hints.opts.max_rows = opts.max_rows
  M.hints:set_rows(rows)
  local width = math.max(opts.min_width, math.min(opts.max_width, M.hints:preferred_width() + 4))
  local spec = {
    title = ctx.typed,
    width = width,
  }
  if M.win and M.win:is_mounted() then
    M.win:update(spec)
    M.win:redraw()
    return M.win
  end
  spec.name = "clue"
  spec.anchor = "SE"
  spec.at = "SE"
  spec.row = opts.row
  spec.col = opts.col
  spec.height = "fit"
  spec.max_height = "50%"
  spec.focusable = false
  spec.enter = false
  spec.zindex = opts.zindex
  spec.redraw = "manual"
  spec.default_keys = false
  spec.child = M.hints
  for key, value in pairs(opts.win or {}) do
    spec[key] = value
  end
  M.win = kit.Win.new(spec)
  return M.win:mount()
end

---Take the box down.
function M.hide()
  if M.win then
    M.win:unmount()
  end
end

---Whether the box is up.
---@return boolean
function M.visible()
  return M.win ~= nil and M.win:is_mounted()
end

return M
