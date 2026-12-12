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

-- The auto review inset, one family per tone: the bar and the pill's caps
-- in the tone's color over its tint, the pill inverse, the text on the
-- tint. `muted` (skipped, discarded) tints with the highlight ground: the
-- card itself sits on the raised one.
for tone, colors in pairs({
  ok = { "ok", "ok_bg" },
  warn = { "warn", "warn_bg" },
  error = { "err", "err_bg" },
  muted = { "fg_dim", "bg_highlight" },
}) do
  local color, tint = colors[1], colors[2]
  local prefix = "ui.approval.review." .. tone .. "."
  M.defaults[prefix .. "bar"] = { fg = color, bg = tint }
  M.defaults[prefix .. "pill"] = { fg = "bg", bg = color, bold = true }
  M.defaults[prefix .. "bg"] = { fg = "fg", bg = tint }
  M.defaults[prefix .. "title"] = { fg = "fg", bg = tint, bold = true }
  M.defaults[prefix .. "dim"] = { fg = "fg_dim", bg = tint }
end

---Declare every default of `M.defaults`.
function M.register()
  require("rb.ui.hl.declare")(M.defaults)
end

return M
