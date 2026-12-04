-- The approval surface: the card a call asks the user to let it run
-- (runtime/doc/surfaces.md, "approval"). Every group is a default link to a
-- generic one.

local M = {}

---@type table<string, string|table>
M.defaults = {
  ["ui.approval.border"] = { fg = "warn" },
  ["ui.approval.border.warn"] = "ui.warn",
  ["ui.approval.title"] = { fg = "warn", bold = true },
  ["ui.approval.title.right"] = "ui.muted",
  ["ui.approval.where"] = "ui.muted",
  ["ui.approval.where.outside"] = "ui.warn",
  ["ui.approval.reason"] = "ui.approval.summary",
  ["ui.approval.more"] = "ui.muted",
  ["ui.approval.body"] = "ui.muted",
  ["ui.approval.command"] = { fg = "fg", bold = true },
  ["ui.approval.path"] = { fg = "info" },
  ["ui.approval.summary"] = "ui.text",
  ["ui.approval.always"] = "ui.ok",
  ["ui.approval.key"] = { fg = "ok", bold = true },
  ["ui.approval.key.desc"] = "ui.key.desc",
  ["ui.approval.menu.selected"] = "ui.list.selected",
  ["ui.approval.menu.number"] = "ui.muted",
  ["ui.approval.menu.choice"] = "ui.text",
}

---Declare every default of `M.defaults`.
function M.register()
  require("rb.ui.hl.declare")(M.defaults)
end

return M
