-- The picker surface of the surface contract (runtime/doc/surfaces.md).
--
-- `picker` itself is the shared list machinery: one surface for the groups
-- (`ui.picker.*`, defaults in `rb.ui.hl.picker`), the options
-- (`rb.opt.ui.picker`, schema in runtime/ui/options/picker.json) and the
-- `picker.row` hook that decorates a row's columns when its items load.
-- Each built-in picker is a surface of its own — `picker.file`, `picker.model`,
-- `picker.provider`, `picker.session` — with one `open` hook, so a plugin can
-- hook or replace (rb.ui.replace) what `/model`, `/providers`, `/sessions` and
-- the `@` key open, the way a telescope builtin stands in for a picker.

-- The built-in pickers, in id order. `rb.ui.pickers.open` (Rust) answers each.
local BUILTINS = { "file", "model", "provider", "session" }

rb.ui.surface.define("picker", {
  version = 1,
  groups = {
    "border", "title", "query", "prompt", "item", "match", "dim", "section",
    "hint", "current", "scrollbar",
  },
  hooks = {
    row = "row",
  },
})

for _, id in ipairs(BUILTINS) do
  rb.ui.surface.define("picker." .. id, {
    version = 1,
    hooks = {
      -- An action, not a render: asking again must open again.
      open = { class = "card", cache = false },
    },
    replace = true,
  })
end

-- The shipped openers. Each registers in `rb.ui.pickers.shipped`, the
-- built-in under the `picker.<id>.open` hooks: a plugin's or the user's
-- `rb.ui.replace` of the same surface runs above the hooks, and a restore
-- of it leaves the hooks and then the shipped one.
require("rb.ui.pickers.file")
require("rb.ui.pickers.model")
require("rb.ui.pickers.provider")
require("rb.ui.pickers.session")
