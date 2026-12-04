-- Key hints, in the manner of which-key. After a key that starts a chord, if
-- no key follows within `rb.opt.ui.key_hints.delay_ms`, the kit's clue box
-- (`rb.ui.kit.clue`) lists the keys that can follow and what each does. The
-- client decides when (it costs nothing while no chord waits); the clue box
-- decides what it says, and `rb.ui.kit.clue.opts` its look.
--
--   rb.opt.ui.key_hints = { enabled = true, delay_ms = 400 }
--
-- What a key does is the `desc` of its binding, else the action's name.

local function clue()
  return require("rb.ui.kit").clue
end

rb.ui.on("keys.pending", function(ctx)
  clue().show(ctx)
end)

rb.ui.on("keys.done", function()
  clue().hide()
end)
