require("dictation.ui")

-- Options from the plugin spec in init.lua go to rb.dictation.setup.
-- Explicit rb.opt.ui.dictation fields and UI callbacks apply after setup,
-- including the nested speech-engine configuration.
rb.plugin.setup(function(opts)
  -- `opts` is a read-only view. `next` ignores its metamethods and sees an
  -- empty table, so `pairs` is the test for "any option set".
  for _ in pairs(opts) do
    rb.dictation.setup(opts)
    return
  end
end)
