-- Leaving a session: a session lives while a client holds it, so moving this
-- client to another session ends the one on show when no other client holds
-- it. The runtime asks here before it leaves one that still has work running
-- for it: background agents, monitors, jobs or a team. Yes leaves, and that
-- work stops with the session. Anything else stays.
--
-- A file at the same module path in the config directory replaces it. Its
-- `confirm(ctx)` gets `ctx.work` (`agents`, `monitors`, `jobs`, `teams`,
-- counts) and `ctx.session_id`, and returns the `session.leave` ui action
-- for a yes and `session.stay` for anything else, now or from a callback.

local M = {}

local function counted(n, one, many)
  if n == 1 then return "1 " .. one end
  return string.format("%d %s", n, many)
end

--- What stops, as one line: "2 agents, 1 monitor and 1 job".
---@param work table
---@return string
function M.describe(work)
  local parts = {}
  if (work.agents or 0) > 0 then parts[#parts + 1] = counted(work.agents, "agent", "agents") end
  if (work.monitors or 0) > 0 then parts[#parts + 1] = counted(work.monitors, "monitor", "monitors") end
  if (work.jobs or 0) > 0 then parts[#parts + 1] = counted(work.jobs, "job", "jobs") end
  if (work.teams or 0) > 0 then parts[#parts + 1] = counted(work.teams, "team", "teams") end
  if #parts == 0 then return "nothing" end
  if #parts == 1 then return parts[1] end
  return table.concat(parts, ", ", 1, #parts - 1) .. " and " .. parts[#parts]
end

function M.confirm(ctx)
  local work = ctx.work or {}
  -- Only l leaves: Enter starts on no choice, so a habitual Enter stays.
  rb.ui.confirm({
    title = "Leave this session",
    message = {
      { text = "No other client holds this session, so it ends when you leave it.", style = "ui.warn" },
      "Leaving stops its " .. M.describe(work) .. ".",
    },
    choices = { "&Leave and stop them", "&Stay" },
    default = false,
  }, function(choice)
    if choice == 1 then
      return { kind = "ui_action", action = "session.leave" }
    end
    return { kind = "ui_action", action = "session.stay" }
  end)
  return nil
end

return M
