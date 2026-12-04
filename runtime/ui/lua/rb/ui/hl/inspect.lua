-- The inspection surface of `/inspect`: the crosshair over the painted
-- screen, the guides through its row and column, and the cell report float.
-- The float's chrome draws with the generic window groups (`ui.border`,
-- `ui.footer`); these name its own content.

local M = {}

---@type table<string, string|table>
M.defaults = {
  ["ui.inspect.accent"] = "ui.accent",
  ["ui.inspect.cell"] = "ui.accent",
  ["ui.inspect.dim"] = "ui.muted",
  ["ui.inspect.float"] = "ui.normal",
  ["ui.inspect.guide"] = "ui.muted",
  ["ui.inspect.text"] = "ui.text",
  ["ui.inspect.title"] = "ui.title",
}

---Declare every default of `M.defaults`.
function M.register()
  require("rb.ui.hl.declare")(M.defaults)
end

return M
