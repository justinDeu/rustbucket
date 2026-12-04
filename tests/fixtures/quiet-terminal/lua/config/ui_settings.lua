-- Pure UI declarations; callbacks are installed by appearance.setup.
local M = {}
function M.apply()
  rb.opt.ui.theme = { name = 'quiet-terminal' }
  rb.opt.ui.layout = { name = 'quiet-terminal' }
  rb.opt.ui.mouse = { enabled = false }
  rb.opt.ui.dictation = { enabled = false }
  rb.opt.ui.panels = { default_hidden = {
    'team_messages', 'run_progress', 'pipeline_progress', 'shared_context',
  } }
  -- Keep all shipped safety/navigation bindings; add only in appearance.setup.
  rb.opt.ui.statusline = { id = 'default', separator = ' · ',
    left = { 'permission_mode', 'quiet_hints', 'connection' },
    center = {}, right = {},
  }
end
return M
