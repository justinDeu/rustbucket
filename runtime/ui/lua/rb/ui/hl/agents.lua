-- The agents surface: the `/agents` view of the session's children. Every
-- group is a default link to a generic one.

local M = {}

---@type table<string, string|table>
M.defaults = {
  ["ui.agents.border"] = "ui.border",
  ["ui.agents.title"] = "ui.title",
  ["ui.agents.summary"] = "ui.muted",
  ["ui.agents.name"] = "agents.alias",
  ["ui.agents.meta"] = "agents.meta",
  ["ui.agents.action"] = "agents.action",
  ["ui.agents.hint"] = "agents.hint",
  ["ui.agents.indent"] = "ui.muted",
  ["ui.agents.selected"] = "ui.list.selected",
  ["ui.agents.glyph.running"] = "agents.running",
  ["ui.agents.glyph.succeeded"] = "agents.succeeded",
  ["ui.agents.glyph.failed"] = "agents.failed",
  ["ui.agents.glyph.cancelled"] = "agents.cancelled",
  ["ui.agents.glyph.waiting"] = "agents.waiting",
  ["ui.agents.badge"] = "ui.badge.info",
  ["ui.agents.badge.wt"] = "ui.agents.badge",
  ["ui.agents.badge.fork"] = "ui.agents.badge",
  ["ui.agents.badge.schema"] = "ui.agents.badge",
  ["ui.agents.badge.unapplied"] = "ui.badge.warn",
  ["ui.agents.change.added"] = "diff.ins",
  ["ui.agents.change.removed"] = "diff.del",
  ["ui.agents.change.path"] = "ui.text",
  ["ui.agents.result.key"] = "ui.accent",
  ["ui.agents.result.value"] = "ui.text",
}

---Declare every default of `M.defaults`.
function M.register()
  require("rb.ui.hl.declare")(M.defaults)
end

return M
