-- The default layer of the highlight groups: what the UI draws with when
-- neither the theme nor the user defines a group. Each entry is a link to
-- another group or a spec in palette names, declared with `default = true`.
-- A group a theme or the user defines wins over every default, whatever the
-- order of the calls, and the first default of a name stands, so a plugin's
-- own default for one of these names changes nothing here.
--
-- `rb.ui.hl.base` holds the content vocabulary and the older names. Each
-- surface's groups live in their own file beside it (`rb.ui.hl.<surface>`).
-- The generic `ui.*` groups the kit draws with are the kit's
-- (`rb.ui.kit.links`), declared first because the UI depends on the kit.

local M = {}

-- The content vocabulary first, then the surfaces in name order.
local SURFACES = {
  "base",
  "agents",
  "approval",
  "autocomplete",
  "context",
  "input",
  "live",
  "inspect",
  "notice",
  "picker",
  "question",
  "scrollbar",
  "settings",
  "spinner",
  "statusline",
  "tool",
  "transcript",
}

---Declare every default of each surface's file.
function M.register()
  for _, surface in ipairs(SURFACES) do
    require("rb.ui.hl." .. surface).register()
  end
end

return M
