local update = require("rb.ui.update")

-- The default line shows the swap and self-dev segments on the left, after
-- what is there. A layout or an init.lua UI callback places them by id
-- instead.
rb.plugin.setup(function()
  for _, id in ipairs(update.defaults.segments) do
    rb.ui.statusline.insert("default", "left", id)
  end
end)
