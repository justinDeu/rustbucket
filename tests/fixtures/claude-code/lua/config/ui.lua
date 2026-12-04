local settings = require('config.ui_settings')
settings.apply()
-- Themes, layouts and the statusline are the UI VM's; elsewhere rb.ui takes
-- the calls and drops them, but the setup also reads UI state.
if rb.vm.kind == 'ui' then
  require('config.appearance').setup()
end
