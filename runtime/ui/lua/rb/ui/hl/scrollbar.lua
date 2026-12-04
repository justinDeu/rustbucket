-- The scrollbar surface: the track and thumb a scrollable view draws.
-- Both are themselves generic groups, so their defaults link to other ones.

local M = {}

---@type table<string, string|table>
M.defaults = {
  ["ui.scrollbar"] = { fg = "border_dim" },
  ["ui.scrollbar.thumb"] = { fg = "fg_dim" },
}

---Declare every default of `M.defaults`.
function M.register()
  require("rb.ui.hl.declare")(M.defaults)
end

return M
