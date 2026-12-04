-- The spinner surface: the frames a running turn or a busy view draws.
-- `ui.spinner` is itself one of the generic groups, so its default links to
-- another one.

local M = {}

---@type table<string, string|table>
M.defaults = {
  ["ui.spinner"] = "ui.accent",
}

---Declare every default of `M.defaults`.
function M.register()
  require("rb.ui.hl.declare")(M.defaults)
end

return M
