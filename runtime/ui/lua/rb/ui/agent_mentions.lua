-- Addressing a running child agent from the main input: `@alias` in the `@`
-- completion, and a message that starts with `@alias` goes to that child as a
-- steer instead of to the session. Policy only. The host supplies the
-- completion sources (`rb.ui.mention`), the pre-submit hook (`rb.ui.on_submit`)
-- and the steer (`rb.ui.agent.steer`).
local M = {}

-- The running children that have an alias, oldest first.
function M.running()
  local out = {}
  for _, run in ipairs(rb.ui.agent.list()) do
    if run.status == "running" and type(run.alias) == "string" and run.alias ~= "" then
      out[#out + 1] = run
    end
  end
  return out
end

-- `@alias rest` -> alias, rest. The alias may be followed by `:` or `,`.
-- Nothing when the text does not start with a mention or has no message.
function M.split(text)
  local alias, rest = text:match("^%s*@([a-z0-9%-]+)[:,]?%s+(.*%S)%s*$")
  return alias, rest
end

function M.find(alias)
  for _, run in ipairs(M.running()) do
    if run.alias == alias then return run end
  end
end

rb.ui.mention.register("agents", function(_, ctx)
  -- Only the first word of a message addresses an agent.
  if (ctx.input or ""):sub(1, ctx.trigger or 0):find("%S") then return {} end
  local entries = {}
  for _, run in ipairs(M.running()) do
    entries[#entries + 1] = {
      label = "@" .. run.alias,
      insert = run.alias .. " ",
      detail = "agent · " .. (run.model or run.agent_id or "agent"),
    }
  end
  return entries
end)

rb.ui.on_submit(function(text)
  local alias, message = M.split(text)
  local run = alias and M.find(alias)
  if run then
    return { steer = { child_id = run.id, message = message } }
  end
end)

return M
