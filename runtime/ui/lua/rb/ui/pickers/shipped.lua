-- The shipped openers of the built-in pickers, by picker id. Each of
-- `file.lua`, `model.lua`, `provider.lua` and `session.lua` registers its own
-- here. The host's `rb.ui.pickers.open` reads this table as the built-in at
-- the bottom of the `picker.<id>.open` chain, under the hooks.
return {}
