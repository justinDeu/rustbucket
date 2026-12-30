-- The input surface: the composer at the bottom. The `border` and `prompt`
-- groups carry a variant per state of the box — idle, busy, queued, search,
-- dictation, observe, and plan on top of any of them — which the panel draws
-- stacked on the base (`ui.input.border+ui.input.border.busy`), so a theme
-- styles the base once and a variant only where it differs. Every group is a
-- default link to a generic one.

local M = {}

---@type table<string, string|table>
M.defaults = {
  ["ui.input.border"] = { fg = "border" },
  -- The states that hold the terminal — a turn, messages queued behind one,
  -- the transcript search, dictation — take the focus border.
  ["ui.input.border.busy"] = { fg = "accent" },
  ["ui.input.border.queued"] = "ui.border.focus",
  ["ui.input.border.search"] = "ui.border.focus",
  ["ui.input.border.dictation"] = "ui.border.focus",
  -- A child's view names it in the title; the box reads as the child's.
  ["ui.input.border.observe"] = { fg = "accent" },
  -- Idle and plan mode draw the base border.
  ["ui.input.border.idle"] = "ui.input.border",
  ["ui.input.border.plan"] = "ui.input.border",
  ["ui.input.placeholder"] = "ui.muted",
  ["ui.input.text"] = "ui.text",
  ["ui.input.cursor"] = { bg = "fg", fg = "bg" },
  ["ui.input.image"] = "ui.input.prompt",
  ["ui.input.prompt"] = { fg = "accent", bold = true },
  -- The prompt's variants follow the border's.
  ["ui.input.prompt.busy"] = "ui.input.prompt",
  ["ui.input.prompt.queued"] = "ui.input.prompt",
  ["ui.input.prompt.search"] = "ui.input.prompt",
  ["ui.input.prompt.dictation"] = "ui.input.prompt",
  ["ui.input.prompt.observe"] = "agents.alias",
  ["ui.input.prompt.idle"] = "ui.input.prompt",
  ["ui.input.prompt.plan"] = "ui.input.prompt",
  -- The corner title of the border, and its footer.
  ["ui.input.title"] = "ui.input.prompt",
  ["ui.input.footer"] = "ui.muted",
  -- The selection `rb.ui.input.select` highlights with, as the cursor block.
  ["ui.input.selection"] = "ui.input.cursor",
}

---Declare every default of `M.defaults`.
function M.register()
  require("rb.ui.hl.declare")(M.defaults)
end

return M
