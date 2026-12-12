-- The notice that a mode cannot run for want of a reviewer
-- (`rb.ui.mode_notice`): the approval card's frame and colors, so a warning
-- the user must act on reads as one. Every group is a default link.

local M = {}

---@type table<string, string|table>
M.defaults = {
  ["ui.mode_notice.border"] = "ui.approval.border",
  ["ui.mode_notice.title"] = "ui.approval.title",
  ["ui.mode_notice.right"] = "ui.approval.title.right",
  ["ui.mode_notice.footer"] = "ui.muted",
  ["ui.mode_notice.text"] = "ui.approval.summary",
  ["ui.mode_notice.muted"] = "ui.muted",
  ["ui.mode_notice.key"] = "ui.approval.key",
  ["ui.mode_notice.code"] = "ui.approval.path",
}

---Declare every default of `M.defaults`.
function M.register()
  require("rb.ui.hl.declare")(M.defaults)
end

return M
