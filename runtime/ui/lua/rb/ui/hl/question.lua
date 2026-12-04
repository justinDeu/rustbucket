-- The question surface: the card a plugin question or an MCP elicitation
-- draws (`rb.ui.cards.question`). No theme defines these, so what the card
-- shows is exactly the generic each group links to. The dotted parts cannot
-- go in the surface definition's `groups` (one word each), so the whole set
-- is declared here.

local M = {}

---@type table<string, string|table>
M.defaults = {
  ["ui.question.border"] = "ui.border",
  ["ui.question.title"] = "ui.title",
  ["ui.question.source"] = "ui.muted",
  ["ui.question.body"] = "ui.text",
  ["ui.question.option"] = "ui.text",
  ["ui.question.option.selected"] = "ui.list.selected",
  ["ui.question.option.number"] = "ui.key",
  ["ui.question.option.recommended"] = "ui.ok",
  ["ui.question.field.label"] = "ui.accent",
  ["ui.question.field.value"] = "ui.text",
  ["ui.question.field.error"] = "ui.err",
  ["ui.question.switch.on"] = "ui.ok",
  ["ui.question.switch.off"] = "ui.muted",
  ["ui.question.tab"] = "ui.tabs.inactive",
  ["ui.question.tab.active"] = "ui.tabs.active",
  ["ui.question.tab.done"] = "ui.ok",
  ["ui.question.preview"] = "ui.muted",
  ["ui.question.other"] = "ui.accent",
  ["ui.question.note"] = "ui.text",
  ["ui.question.footer"] = "ui.footer",
}

---Declare every default of `M.defaults`.
function M.register()
  require("rb.ui.hl.declare")(M.defaults)
end

return M
