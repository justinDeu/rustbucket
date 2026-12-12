-- `/settings` (`rb.ui.settings`): the rows of its window. Every group is a
-- default link to a generic one.

local M = {}

---@type table<string, string|table>
M.defaults = {
  ["ui.settings.row"] = "ui.list.item",
  ["ui.settings.row.selected"] = "ui.list.selected",
  ["ui.settings.label"] = "ui.kv.key",
  ["ui.settings.value"] = { fg = "fg", bold = true },
  ["ui.settings.unset"] = "ui.muted",
  ["ui.settings.source"] = "ui.muted",
  ["ui.settings.override"] = "ui.warn",
  ["ui.settings.path"] = "ui.approval.path",
  ["ui.settings.note"] = "ui.muted",
  ["ui.settings.note.ok"] = "ui.ok",
  ["ui.settings.note.warn"] = "ui.warn",
  ["ui.settings.error"] = "ui.err",
}

---Declare every default of `M.defaults`.
function M.register()
  require("rb.ui.hl.declare")(M.defaults)
end

return M
