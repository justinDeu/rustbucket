-- The content vocabulary (`body.*`, `markdown.*`, `syntax.*`, `diff.*`) and
-- the older group names (`command.*`, `status.*`, `agents.*`, ...), declared
-- in the default layer in palette names. The generic `ui.*` groups are the
-- kit's (`rb.ui.kit.links`). A theme is a palette: these resolve through it at draw
-- time, so every theme draws them without restating them. A theme's own
-- `styles` and the user's `rb.ui.hl.set` both win over these.
--
-- Palette keys these use, which every theme defines:
--   ground  bg_dim bg_alt bg bg_raised bg_highlight selection_bg selection_fg
--           border_dim border fg_dim fg_alt fg cursor
--   hues    red orange yellow green teal cyan blue purple
--   roles   accent ok warn err info, and the tints ok_bg warn_bg err_bg info_bg

local M = {}

---@type table<string, string|table>
M.defaults = {
  -- Body text
  ["body"] = { fg = "fg" },
  ["body.dim"] = { fg = "fg_dim" },
  ["body.em"] = { fg = "fg", bold = true },
  ["markdown.heading"] = { fg = "cyan", bold = true },
  ["markdown.code.inline"] = { fg = "fg_alt", bg = "bg_raised" },
  ["markdown.code.block"] = { bg = "bg_raised" },
  ["markdown.code"] = { fg = "fg_alt", bg = "bg_raised" },

  -- Markdown
  ["markdown.heading.1"] = { fg = "cyan", bold = true, underline = true },
  ["markdown.heading.2"] = { fg = "blue", bold = true },
  ["markdown.heading.3"] = { fg = "purple", bold = true },
  ["markdown.strong"] = { bold = true },
  ["markdown.emphasis"] = { italic = true },
  ["markdown.strike"] = { strikethrough = true, fg = "fg_dim" },
  ["markdown.link"] = { fg = "blue", underline = true },
  ["markdown.link.target"] = { fg = "fg_dim" },
  ["markdown.image"] = { fg = "purple", italic = true },
  ["markdown.quote"] = { fg = "fg_alt", italic = true },
  ["markdown.quote.bar"] = { fg = "border" },
  ["markdown.list.bullet"] = { fg = "cyan" },
  ["markdown.list.number"] = { fg = "cyan" },
  ["markdown.task.done"] = { fg = "green" },
  ["markdown.task.todo"] = { fg = "fg_dim" },
  ["markdown.rule"] = { fg = "border" },
  ["markdown.table.border"] = { fg = "border" },
  ["markdown.table.header"] = { fg = "fg", bold = true },
  ["markdown.html"] = { fg = "fg_dim" },
  ["markdown.code.lang"] = { fg = "fg_dim", italic = true },
  ["markdown.alert.note"] = { fg = "info", bold = true },
  ["markdown.alert.tip"] = { fg = "ok", bold = true },
  ["markdown.alert.important"] = { fg = "purple", bold = true },
  ["markdown.alert.warning"] = { fg = "warn", bold = true },
  ["markdown.alert.caution"] = { fg = "err", bold = true },

  -- Syntax highlighting groups for fenced code and diff cards
  ["syntax.comment"] = { fg = "fg_dim", italic = true },
  ["syntax.string"] = { fg = "green" },
  ["syntax.string.escape"] = { fg = "cyan" },
  ["syntax.string.special"] = { fg = "teal" },
  ["syntax.number"] = { fg = "orange" },
  ["syntax.constant"] = { fg = "orange" },
  ["syntax.keyword"] = { fg = "purple" },
  ["syntax.operator"] = { fg = "cyan" },
  ["syntax.punctuation"] = { fg = "fg_alt" },
  ["syntax.function"] = { fg = "blue" },
  ["syntax.macro"] = { fg = "cyan" },
  ["syntax.type"] = { fg = "cyan" },
  ["syntax.variable"] = { fg = "fg" },
  ["syntax.property"] = { fg = "teal" },
  ["syntax.tag"] = { fg = "red" },
  ["syntax.attribute"] = { fg = "yellow" },
  ["syntax.argument"] = { fg = "fg" },
  ["syntax.option"] = { fg = "cyan" },
  ["syntax.path"] = { fg = "teal" },
  ["syntax.envvar"] = { fg = "cyan" },
  ["diff.ins.line"] = { bg = "ok_bg" },
  ["diff.del.line"] = { bg = "err_bg" },
  ["syntax.dim"] = { dim = true },

  -- Search highlighting (transcript match substrings)
  ["search.match"] = { bg = "warn", fg = "bg" },
  ["search.match.active"] = { bg = "orange", fg = "bg", bold = true },

  -- Status indicators
  ["status.ok"] = { fg = "ok" },
  ["status.warn"] = { fg = "warn" },
  ["status.err"] = { fg = "err" },
  ["status.dim"] = { fg = "fg_dim" },
  ["status.info"] = { fg = "info" },

  -- Slash command results
  ["command.echo"] = { fg = "fg_dim", italic = true },
  ["command.ok"] = { fg = "ok" },
  ["command.warn"] = { fg = "warn" },
  ["command.err"] = { fg = "err" },
  ["command.key"] = { fg = "info" },
  ["command.desc"] = { fg = "fg" },
  ["command.heading"] = { fg = "fg", bold = true },

  -- Cards
  ["panel.empty"] = { bg = "bg_alt", fg = "fg_dim" },
  ["panel.transcript"] = { fg = "accent" },
  ["panel.sidebar"] = { bg = "bg_alt", fg = "accent" },

  -- edit_file diff rows
  ["diff.header"] = { fg = "fg_dim" },
  ["diff.hunk"] = { fg = "info" },
  ["diff.context"] = { fg = "fg_dim" },
  ["diff.ins"] = { fg = "ok" },
  ["diff.ins.gutter"] = { fg = "ok", bold = true },
  ["diff.del"] = { fg = "err" },
  ["diff.del.gutter"] = { fg = "err", bold = true },
  ["diff.lineno"] = { fg = "fg_dim" },

  -- Team / pipeline messages
  ["team.message"] = { fg = "purple" },
  ["team.message.agent"] = { fg = "purple", bold = true },
  ["team.message.glyph"] = { fg = "info" },
  ["pipeline.event"] = { fg = "info" },
  ["pipeline.event.label"] = { fg = "info", bold = true },
  ["pipeline.stage.done"] = { fg = "ok" },
  ["pipeline.stage.active"] = { fg = "warn" },
  ["pipeline.stage.pending"] = { fg = "fg_dim" },

  -- Shared context
  ["context.entry.key"] = { fg = "accent" },
  ["context.entry.value"] = { fg = "fg" },

  -- First screen
  ["welcome.key"] = { fg = "info" },

  -- Todo checklist
  ["todo.header"] = { fg = "fg_dim" },
  ["todo.pending"] = { fg = "fg" },
  ["todo.active"] = { fg = "accent", bold = true },
  ["todo.done"] = { fg = "fg_dim", strikethrough = true },

  -- Inline agent list under the status line
  ["agents.main"] = { fg = "fg", bold = true },
  ["agents.alias"] = { fg = "accent", bold = true },
  ["agents.meta"] = { fg = "fg_dim" },
  ["agents.action"] = { fg = "fg_dim" },
  ["agents.hint"] = { fg = "fg_dim" },
  ["agents.selected"] = { bg = "selection_bg", fg = "fg", bold = true },
  -- The marker of the agent on screen: main, or the child whose view is open.
  ["agents.current"] = { fg = "accent", bold = true },
  ["agents.running"] = { fg = "warn" },
  ["agents.succeeded"] = { fg = "ok" },
  ["agents.failed"] = { fg = "err" },
  ["agents.cancelled"] = { fg = "fg_dim" },
  ["agents.waiting"] = { fg = "accent" },

}

---Declare every default of `M.defaults`.
function M.register()
  require("rb.ui.hl.declare")(M.defaults)
end

return M
