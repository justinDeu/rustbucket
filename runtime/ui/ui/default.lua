-- The default UI. Renderers and panels register first, the layouts that
-- place the panels last. Every module name is stable: an init.lua UI callback can
-- require("rb.ui.panels.transcript") and the like.
require("rb.ui.hl_defaults").register()
require("rb.ui.tool_labels")
require("rb.ui.welcome")
require("rb.ui.markdown")
require("rb.ui.cards.question")
require("rb.ui.renderers.transcript")
require("rb.ui.renderers.tools")
require("rb.ui.renderers.compaction")
require("rb.ui.renderers.notes")
require("rb.ui.renderers.command")
require("rb.ui.panels.transcript")
require("rb.ui.panels.input")
require("rb.ui.panels.statusline")
require("rb.ui.statusline")
require("rb.ui.jobs")
require("rb.ui.retry_status")
require("rb.ui.mode_notice")
require("rb.ui.mcp")
require("rb.ui.keymaps")
require("rb.ui.key_hints")
require("rb.ui.turns")
require("rb.ui.palette")
require("rb.ui.pickers")
require("rb.ui.commands")
require("rb.ui.settings")
require("rb.ui.inspect")
require("rb.ui.agent_mentions")
require("rb.ui.agent_steer_feedback")
require("rb.ui.agent_list")
require("rb.ui.panels.recap")
require("rb.ui.layouts.default")
require("rb.ui.layouts.focus")

rb.plugin.setup(function(opts)
  for _, name in ipairs({ "rb.ui.panels.transcript", "rb.ui.panels.input" }) do
    local panel = require(name)
    -- A user's replacement module need not expose the bundled setup helper.
    if type(panel) == "table" and type(panel.setup) == "function" then
      panel.setup(opts)
    end
  end
end)
