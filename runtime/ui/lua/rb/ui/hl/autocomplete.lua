-- The autocomplete surface: the slash-command popup under the input.
-- Every group is a default link to a generic one.

local M = {}

---@type table<string, string|table>
M.defaults = {
  ["ui.autocomplete.border"] = { fg = "border" },
  ["ui.autocomplete.item"] = "ui.text",
  ["ui.autocomplete.selected"] = "ui.list.selected",
  ["ui.autocomplete.description"] = "ui.muted",
  ["ui.autocomplete.selected.description"] = "ui.key",
  ["ui.autocomplete.match"] = { fg = "orange", bold = true },
  ["ui.autocomplete.selected.match"] = { bg = "selection_bg", fg = "orange", bold = true },
  ["ui.autocomplete.icon"] = "ui.key",
  ["ui.autocomplete.kind"] = "ui.muted",
  ["ui.autocomplete.kind.command"] = "ui.autocomplete.kind",
  ["ui.autocomplete.kind.skill"] = "ui.autocomplete.kind",
  ["ui.autocomplete.kind.mcp"] = "ui.autocomplete.kind",
  ["ui.autocomplete.kind.plugin"] = "ui.autocomplete.kind",
  ["ui.autocomplete.kind.file"] = "ui.autocomplete.kind",
  ["ui.autocomplete.kind.dir"] = "ui.autocomplete.kind",
  ["ui.autocomplete.kind.agent"] = "ui.autocomplete.kind",
  ["ui.autocomplete.kind.arg"] = "ui.autocomplete.kind",
}

---Declare every default of `M.defaults`.
function M.register()
  require("rb.ui.hl.declare")(M.defaults)
end

return M
