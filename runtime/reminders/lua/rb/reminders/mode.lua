-- The permission mode changed. The engine enforces the mode, so the model
-- would learn of it from a denial. The note says it first.
--
-- A switch queues the note and the seam stores it, one per switch: plan,
-- regular, plan is three notes. A compaction summarizes them away, so the
-- first request after one says the mode again when it is not the one the
-- session started in.

local M = {}

M.KEY = "mode"

local TEXT = {
  plan = "The permission mode is now plan. File writes other than the plan file, and shell "
    .. "commands outside the read-only catalog, will be denied. Investigate, then present "
    .. "the plan with exit_plan.",
  regular = "The permission mode is now regular. Shell commands and file writes ask the user first.",
  dangerous = "The permission mode is now dangerous. Tool calls run without asking, within the remaining rules.",
}

local trimmed = require("rb.util.str").trim

-- What the model reads for `name`: the fixed text of a shipped mode, or the
-- label and description a mode of the user's registered.
function M.text(name)
  if TEXT[name] then
    return TEXT[name]
  end
  local label, description = name, ""
  for _, mode in ipairs(rb.permissions.list_modes()) do
    if mode.name == name then
      if type(mode.label) == "string" and mode.label ~= "" then
        label = mode.label
      end
      description = trimmed(mode.description or ""):gsub("%.+$", "")
      break
    end
  end
  if description == "" then
    return "The permission mode is now " .. label .. "."
  end
  return "The permission mode is now " .. label .. ": " .. description .. "."
end

local function note(name)
  return { key = M.KEY, text = M.text(name), on_compact = "reinject" }
end

function M.install()
  -- The mode a session starts in needs no note: nothing changed. It is what
  -- a compaction compares with. The first change says where it came from,
  -- and a request before any change says where the session is.
  local function remember(mode)
    if type(mode) == "string" and mode ~= "" and rb.session.state.get("start_mode") == nil then
      rb.session.state.set("start_mode", mode)
    end
  end

  -- Queue before anything can wait, so the note is in the queue when the
  -- next request drains it.
  rb.on("mode.changed", function(ctx)
    remember(ctx.from)
    rb.inject.queue(note(ctx.to))
  end)

  rb.on("context.inject", function(ctx)
    remember(ctx.mode)
    if ctx.reason ~= "compact" or type(ctx.mode) ~= "string" then
      return nil
    end
    if ctx.mode == rb.session.state.get("start_mode") then
      return nil
    end
    return { note(ctx.mode) }
  end)
end

return M
