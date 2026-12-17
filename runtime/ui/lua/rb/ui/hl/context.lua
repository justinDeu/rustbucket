-- The /context window. Related sources share a hue, and bar lengths and text
-- carry the same information in monochrome.

local M = {}

---@type table<string, string|table>
M.defaults = {
  ["ui.context.used"] = { fg = "accent", bold = true },
  ["ui.context.over"] = { fg = "err", bold = true },
  ["ui.context.track"] = { fg = "border" },
  ["ui.context.system"] = { fg = "purple" },
  ["ui.context.user"] = { fg = "cyan" },
  ["ui.context.assistant"] = { fg = "blue" },
  ["ui.context.tools"] = { fg = "orange" },
  ["ui.context.skills"] = { fg = "green" },
  ["ui.context.attachments"] = { fg = "yellow" },
  ["ui.context.auxiliary"] = { fg = "fg_alt" },
}

function M.register()
  require("rb.ui.hl.declare")(M.defaults)
end

return M
