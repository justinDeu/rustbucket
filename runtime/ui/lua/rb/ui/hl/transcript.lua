-- The transcript surface: the roles, glyphs, cursor and queued messages of
-- the message list. Every group is a default link to a generic one.

local M = {}

---@type table<string, string|table>
M.defaults = {
  ["ui.transcript.user"] = { fg = "accent", bold = true },
  ["ui.transcript.user.prefix"] = "ui.accent",
  ["ui.transcript.user.band"] = { bg = "bg_highlight" },
  ["ui.transcript.assistant"] = { fg = "ok", bold = true },
  ["ui.transcript.assistant.prefix"] = "ui.accent",
  ["ui.transcript.assistant.band"] = "ui.list.selected",
  ["ui.transcript.system"] = "ui.muted",
  ["ui.transcript.glyph"] = "ui.key",
  ["ui.transcript.thinking"] = { fg = "purple", italic = true },
  ["ui.transcript.thinking.label"] = "ui.muted",
  ["ui.transcript.gutter.cursor"] = { bg = "fg", fg = "bg" },
  ["ui.transcript.cursor.line"] = { bg = "bg_highlight" },
  ["ui.transcript.queued"] = { fg = "warn" },
  ["ui.transcript.scrollbar"] = "ui.scrollbar",
  ["ui.transcript.scrollbar.thumb"] = "ui.scrollbar.thumb",
  ["ui.transcript.jump_hint"] = { fg = "accent", bg = "bg_highlight", bold = true },
  ["ui.transcript.jump_hint.count"] = { fg = "fg_alt", bg = "bg_highlight" },
  ["ui.transcript.jump_hint.key"] = { fg = "bg", bg = "accent", bold = true },
}

---Declare every default of `M.defaults`.
function M.register()
  require("rb.ui.hl.declare")(M.defaults)
end

return M
