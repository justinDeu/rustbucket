-- The statusline surface: the base row, the mode badges, the permission
-- mode and the git state. Every group is a default link to a generic one.

local M = {}

---@type table<string, string|table>
M.defaults = {
  ["ui.statusline.bg"] = "ui.muted",
  ["ui.statusline.mode.normal"] = { bg = "accent", fg = "bg", bold = true },
  ["ui.statusline.mode.insert"] = { bg = "ok", fg = "bg", bold = true },
  ["ui.statusline.mode.visual"] = { bg = "warn", fg = "bg", bold = true },
  ["ui.statusline.mode.approval"] = { bg = "warn", fg = "bg", bold = true },
  ["ui.statusline.mode.search"] = { bg = "orange", fg = "bg", bold = true },
  ["ui.statusline.mode.codeblock"] = "ui.accent",
  -- A picker has no badge of its own: it draws as the normal mode.
  ["ui.statusline.mode.picker"] = { bg = "purple", fg = "bg", bold = true },
  ["ui.statusline.sep"] = { fg = "border" },
  -- `ui.statusline.seg.<id>` (a segment's base, stacked under its spans)
  -- has no default of its own: an undefined base resolves to nothing, so
  -- stacking it changes no pixel until a theme defines one.
  ["ui.statusline.git.dirty"] = "ui.warn",
  ["ui.statusline.perm.plan"] = "ui.key",
  ["ui.statusline.perm.regular"] = "ui.muted",
  ["ui.statusline.perm.auto"] = "ui.warn",
  ["ui.statusline.perm.dangerous"] = { fg = "err", bold = true },
}

---Declare every default of `M.defaults`.
function M.register()
  require("rb.ui.hl.declare")(M.defaults)
end

return M
