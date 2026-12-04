-- The UI half of the kit: `rb.ui.kit` is `require("rb.ui.kit")`, whose fields
-- load their modules on first use.
rb.ui.kit = require("rb.ui.kit")

-- The `ui.*` groups the kit draws with, declared as defaults in palette names.
require("rb.ui.kit.links").register()

-- The flat entry points, as Neovim's `vim.ui.select` and `vim.ui.input`:
-- replace one in `init.lua` and every caller asks your way. A function the
-- user's files set first is kept. Their types are in types/kit.lua.

if type(rb.ui.select) ~= "function" then
  rb.ui.select = function(items, opts, on_choice)
    return rb.ui.kit.Select.open(items, opts, on_choice)
  end
end

if type(rb.ui.confirm) ~= "function" then
  rb.ui.confirm = function(opts, on_choice)
    return rb.ui.kit.Confirm.open(opts, on_choice)
  end
end

if type(rb.ui.prompt) ~= "function" then
  rb.ui.prompt = function(opts, on_done)
    return rb.ui.kit.Prompt.open(opts, on_done)
  end
end
