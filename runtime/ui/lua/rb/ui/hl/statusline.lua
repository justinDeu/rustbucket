-- The statusline surface: the base row, the mode badges, the permission
-- mode and the git state. Every group is a default link to a generic one, so
-- every theme colors them from its own palette.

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
  -- The git segment: the branch name, the mark of a clean tree and of a dirty
  -- one with its count, files in conflict, commits ahead of and behind the
  -- upstream, a rebase or merge under way, and a state the last read failed
  -- to refresh.
  ["ui.statusline.git.branch"] = "ui.muted",
  ["ui.statusline.git.clean"] = "ui.ok",
  ["ui.statusline.git.dirty"] = "ui.warn",
  ["ui.statusline.git.conflict"] = { fg = "err", bold = true },
  ["ui.statusline.git.ahead"] = "ui.ok",
  ["ui.statusline.git.behind"] = "ui.warn",
  ["ui.statusline.git.op"] = { fg = "warn", bold = true },
  ["ui.statusline.git.stale"] = "ui.muted",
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
