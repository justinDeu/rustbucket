-- The picker surface: the floating pickers, help and job lists. Every
-- group is a default link to a generic one. A column of a row may name its
-- own group, and a theme may define `ui.picker.col.<name>` for a column
-- name in `rb.opt.ui.picker.columns`; those have no default, so a column
-- without either draws in its row's style.

local M = {}

---@type table<string, string|table>
M.defaults = {
  ["ui.picker.border"] = { fg = "border" },
  ["ui.picker.title"] = { fg = "accent", bold = true },
  ["ui.picker.query"] = "ui.text",
  ["ui.picker.prompt"] = { fg = "info", bold = true },
  ["ui.picker.item"] = "ui.text",
  ["ui.picker.item.selected"] = "ui.list.selected",
  ["ui.picker.match"] = { fg = "orange", bold = true },
  ["ui.picker.dim"] = "ui.muted",
  ["ui.picker.section"] = "ui.title",
  ["ui.picker.hint"] = "ui.muted",
  ["ui.picker.current"] = "ui.ok",
  ["ui.picker.auth.ok"] = "ui.ok",
  ["ui.picker.auth.warn"] = "ui.warn",
  ["ui.picker.auth.err"] = "ui.err",
  ["ui.picker.auth.dim"] = "ui.picker.dim",
  ["ui.picker.col.provider"] = "ui.picker.dim",
  ["ui.picker.col.context"] = "ui.picker.dim",
  ["ui.picker.col.cost"] = "ui.picker.dim",
  ["ui.picker.col.features"] = "ui.picker.dim",
  ["ui.picker.col.updated"] = "ui.picker.dim",
  ["ui.picker.col.messages"] = "ui.picker.dim",
  ["ui.picker.col.cwd"] = "ui.picker.dim",
  ["ui.picker.status"] = "ui.picker.dim",
  ["ui.picker.status.err"] = "ui.err",
  ["ui.picker.scrollbar"] = "ui.scrollbar",
  ["ui.picker.scrollbar.thumb"] = "ui.scrollbar.thumb",
}

---Declare every default of `M.defaults`.
function M.register()
  require("rb.ui.hl.declare")(M.defaults)
end

return M
