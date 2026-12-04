local git = require("git.ui")

rb.ui.statusline.segment("git", { render = git.render_segment })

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

-- Setup uses init.lua plugin declarations. A later UI callback can replace
-- the statusline panel and place the `git` segment by id.
rb.plugin.setup(function(opts)
  if opts.segment ~= false then
    rb.ui.statusline.insert("default", "left", "git", { after = "cwd" })
  end
  -- A change made in another terminal shows when this one gets focus back.
  rb.ui.on("focus", function(ctx)
    if ctx.focused then
      rb.ui.request("git", "refresh", {}, { on_reply = function() end })
    end
  end)
end)
