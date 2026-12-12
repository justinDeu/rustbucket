-- The live blocks' boxes (`rb.ui.live.box`): an outline in the palette's
-- role color, a fill tinted by the role's `_bg` tint, and text that stays
-- readable on it. `warn` draws a transient condition (a request that is
-- retrying), `error` a failure that stays. Every theme defines the roles
-- and tints, so every theme draws these without restating them.

local M = {}

---@type table<string, string|table>
M.defaults = {
  ["ui.live.warn.border"] = { fg = "warn" },
  ["ui.live.warn.bg"] = { bg = "warn_bg" },
  ["ui.live.warn.text"] = { fg = "fg", bg = "warn_bg" },
  ["ui.live.warn.dim"] = { fg = "fg_alt", bg = "warn_bg" },
  ["ui.live.warn.countdown"] = { fg = "warn", bg = "warn_bg", bold = true },
  ["ui.live.error.border"] = { fg = "err" },
  ["ui.live.error.bg"] = { bg = "err_bg" },
  ["ui.live.error.text"] = { fg = "fg", bg = "err_bg" },
  ["ui.live.error.dim"] = { fg = "fg_alt", bg = "err_bg" },
}

---Declare every default of `M.defaults`.
function M.register()
  require("rb.ui.hl.declare")(M.defaults)
end

return M
