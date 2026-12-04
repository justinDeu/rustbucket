-- Compaction: the `/compact` command, and `core.compact`, the system prompt
-- of the request that writes the summary. Rust keeps the mechanism (what is
-- summarized, the hooks, the boundary); the instructions are here.

local M = {}

-- Your own summary instructions, from the trusted project's `.rustbucket/` first
-- and then the config directory, replace the default.
M.FILE = "COMPACT.md"

function M.install()
  local default = require("rb.prompt").text("compact")
  rb.prompt.core("core.compact", {
    build = function(ctx)
      local text = ctx.read_file(M.FILE)
      return text or default
    end,
  })
  -- Your init.lua runs first: a `compact` command of yours stands, and
  -- this one steps aside.
  local ok, err = pcall(rb.commands.register, "compact", {
    description = "Summarize older messages to free context",
    args = { { name = "instructions", description = "what the summary should keep" } },
    run = function(ctx)
      ctx.compact({ focus = ctx.raw })
    end,
  })
  if not ok and not tostring(err):find("already registered", 1, true) then
    error(err, 0)
  end
end

return M
