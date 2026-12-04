local view = require("rb.health.view")

rb.ui.command.register("health", {
  description = "Check the config, the plugins, the providers and the UI",
  aliases = { "doctor" },
  group = "Config & health",
  palette = true,
  during_turn = "run",
  slash = true,
  args = { { name = "name", required = false } },
  run = function(ctx)
    local name = ctx.args[1]
    if name == "" then
      name = nil
    end
    view.request(name)
  end,
})
