-- The tool surface: the cards tool calls and jobs draw in the transcript.
-- Every group is a default link to a generic one, so a theme that styles
-- only the generics still draws the surface coherently.

local M = {}

---@type table<string, string|table>
M.defaults = {
  ["ui.tool.glyph.pending"] = { fg = "warn" },
  ["ui.tool.glyph.streaming"] = "ui.muted",
  ["ui.tool.glyph.ok"] = "ui.ok",
  ["ui.tool.glyph.err"] = "ui.err",
  ["ui.tool.label"] = { fg = "accent", bold = true },
  ["ui.tool.summary"] = "ui.muted",
  ["ui.tool.connector"] = "ui.muted",
  ["ui.tool.output"] = { bg = "bg_alt" },
  ["ui.tool.output.err"] = "ui.err",
  ["ui.tool.hint"] = "ui.muted",
  ["ui.tool.notice"] = "ui.muted",
  ["ui.tool.auto"] = "ui.muted",
  ["ui.tool.prompt"] = "ui.key.desc",
  ["ui.tool.cmd"] = { fg = "fg_alt" },
  ["ui.tool.job.id"] = "ui.tool.summary",
  ["ui.tool.job.live"] = "ui.tool.glyph.pending",
  ["ui.tool.diff.gutter"] = "ui.muted",
  ["ui.tool.diff.lineno"] = "diff.lineno",
}

---Declare every default of `M.defaults`.
function M.register()
  require("rb.ui.hl.declare")(M.defaults)
end

return M
