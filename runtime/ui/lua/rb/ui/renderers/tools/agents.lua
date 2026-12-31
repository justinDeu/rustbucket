-- The agent family of the tool surface (`runtime/doc/surfaces.md`,
-- "tool"): `spawn`, `wait` and `spawn_cancel`, whose results carry the
-- children's status as JSON. Installs the family's built-ins into the
-- dispatch table the surface's init.lua owns:
-- `require("rb.ui.renderers.tools.agents").install(M, dispatch, diff)`.

local agent_focus = require("rb.ui.agent_focus")

local M = {}

-- The result's text with each child named and its answer pretty-printed:
-- one block per run, its alias (or the task's focus name), its status, its
-- recorded result and its output. Returns nil when the text is not the
-- JSON the daemon writes, so the plain rows stand.
local reasons = {
  child_finished = "Agent finished", all_finished = "All agents finished",
  message = "Message received", steer = "Steering received", queued = "Input queued",
  notice = "New notification", timeout = "Wait timed out", nothing_running = "No running agents",
}

local function pretty(input, text, open, tool)
  local guarded = text:match("^%[harness:[^\n]*\n(.*)$")
  local source = guarded or text
  if not (source:match("^%s*{") or source:match("^%s*%[")) then
    return nil
  end
  local ok, payload = pcall(rb.json.decode, source)
  if not ok or type(payload) ~= "table" then
    -- The shared output cap retains both ends and a reference to the
    -- original. A clipped envelope cannot be parsed as JSON.
    local notice = source:match("\n(%[tool output truncated: [^\n]+%])\n")
    if tool == "wait" and notice and not open then return "Wait result shortened\n" .. notice end
    return nil
  end
  local function one(run)
    local focus = run.alias
      or agent_focus.name(type(input) == "table" and input.title,
        type(input) == "table" and input.task)
    local status = tostring(run.status or "running")
    -- A spawn receipt records launch time. "Running" becomes misleading
    -- when the completion arrives later in the transcript.
    if tool == "spawn" and status == "running" and not open then status = "launched" end
    local output = type(run.output) == "string" and run.output or ""
    -- A schema child's recorded object: one compact line while the card is
    -- folded, an indented tree once it is open.
    local result = ""
    if tool == "wait" and not open and type(run.result) == "table" then
      result = "\nStructured result received"
    elseif type(run.result) == "table" then
      local encoded_ok, encoded = pcall(rb.json.encode, run.result, { pretty = open })
      if encoded_ok then
        result = "\n" .. encoded
      end
    end
    return focus .. " · " .. status .. result
      .. (output ~= "" and "\n" .. output or "")
  end
  if payload.spawn_id then
    return one(payload)
  end
  if type(payload.spawns) == "table" or (tool == "wait" and reasons[payload.reason]) then
    local lines = {}
    for _, run in ipairs(payload.spawns or {}) do
      lines[#lines + 1] = one(run)
    end
    if type(payload.reason) == "string" and payload.reason ~= "" then
      table.insert(lines, 1, reasons[payload.reason] or (payload.reason:gsub("_", " ")))
    end
    return #lines > 0 and table.concat(lines, "\n") or "No agents waiting"
  end
  if #payload > 0 then
    local lines = {}
    for _, run in ipairs(payload) do
      lines[#lines + 1] = one(run)
    end
    return table.concat(lines, "\n")
  end
  return nil
end

function M.install(T, dispatch, diff)
  dispatch.summary.spawn = function(input)
    if type(input) ~= "table" then
      return nil
    end
    return agent_focus.name(input.title, input.task)
  end
  dispatch.summary.spawn_cancel = function()
    return "Agent status"
  end
  dispatch.summary.wait = function(input)
    if type(input) == "table" and type(input.ids) == "table" and #input.ids > 0 then
      return T.truncate_chars(table.concat(input.ids, ", "), 120)
    end
    if type(input) == "table" and input["until"] == "all" then
      return "all children"
    end
    return "children, messages, steers"
  end

  local function result_rows(vm, ctx)
    -- An error, or a launch-grouped child (the group's heading already
    -- names them), draws the plain rows.
    if (vm.result.is_error and vm.tool ~= "wait") or vm.grouped == "launch" then
      return nil
    end
    local text = pretty(vm.input, vm.result.text, vm.fold.open, vm.tool)
    -- An agent's answer is worth its length: no elision of the middle.
    return T.output_rows(vm, ctx, text or vm.result.text, true)
  end
  dispatch.result.spawn = result_rows
  dispatch.result.wait = result_rows
  dispatch.result.spawn_cancel = result_rows
end

return M
