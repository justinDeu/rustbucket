local git = require("git.ui")

-- This command wins the name `diff` over the daemon command of the plugin,
-- which serves the clients that have no UI. It runs at once, also during a
-- turn: the diff is a read the session answers without taking its turn slot.
rb.ui.command.register("diff", {
  group = "Tools",
  description = "Show the uncommitted changes, or what git diff prints for your arguments",
  arg_hint = "[git diff arguments]",
  palette = true,
  during_turn = "run",
  slash = true,
  run = function(ctx)
    git.show_diff(ctx.args)
    return nil
  end,
})
