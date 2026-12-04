-- The views that draw, registered on `rb.ui.msg.view`: this module is what
-- the component's UI half loads, so a session that replaced it (a file of
-- the same module path in the config directory) ships its own set and the
-- core's `none` stands alone.
--
--   toast       a stack of windows at the top right, newest first
--   mini        one line at the bottom right, the live messages aggregated
--   popup       one focusable window for a long message
--   split       a docked bottom pane that keeps every message as a log
--   transcript  the message is put in the transcript (`rb.ui.transcript.report`)
--   desktop     the terminal notification only (OSC 777, OSC 9 or the bell)
--
-- `none` lives in the core (`rb.ui.msg`): a message that is history and
-- nothing else.

local M = {
  toast = require("rb.ui.msg.views.toast"),
  mini = require("rb.ui.msg.views.mini"),
  popup = require("rb.ui.msg.views.popup"),
  split = require("rb.ui.msg.views.split"),
  transcript = require("rb.ui.msg.views.transcript"),
  desktop = require("rb.ui.msg.views.desktop"),
}

local register = require("rb.ui.msg").view.register
for name, module in pairs(M) do
  register(name, module)
end

return M
