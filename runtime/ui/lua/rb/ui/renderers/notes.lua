-- A note: text the harness, a plugin or a client put in front of the model.
-- Shown where it went in, as a small card that says what it is about and
-- who sent it, with the start of its text. The model read all of it.
--
--   ◇ Agent result · @inspect · completed · untrusted
--     ⎿ Found the parser in src/parse.rs.

local SHOWN_LINES = 4

local function agent_sender(source, ctx)
  local id = source:match("^agent:(.+)$")
  if not id then return source end
  local state = ctx and ctx.state or {}
  local runs = state.runs and state.runs.by_id or {}
  local run = runs[id]
  if run and run.alias and run.alias ~= "" then return "@" .. run.alias end
  local observed = state.observation
  if observed then
    local child = runs[observed.child_session_id]
    local parent = child and child.parent_session_id or observed.parent_session_id
    if id == parent then return "parent" end
    if id == state.session_id then return "lead" end
  end
  return id
end

local function truncate_chars(s, max)
  s = tostring(s or "")
  local ok, len = pcall(utf8.len, s)
  if not ok or not len or len <= max then
    return s
  end
  local cut = utf8.offset(s, max)
  return (cut and s:sub(1, cut - 1) or s) .. "…"
end

-- The core completion note also goes to the model. Keep that envelope
-- intact and extract only the result for this preview. Never interpret a
-- plugin's or a child's own text as a core notice.
local function preview(block, ctx)
  local source = tostring(block.source or "?")
  local body = tostring(block.text or "")
  local kind = tostring(block.kind or "note")
  -- The panel already shows the objective. Keep automatic turn boundaries
  -- visible without repeating the instructions the model received.
  if source == "plugin:goal" and kind == "goal" and block.key == "goal.active_continue" then
    return "Continuing goal", "", ""
  end
  if kind == "agent_message" then
    -- The sender and trust label already identify the delegation. Only
    -- omit a matching trailer, never instructions or quoted examples.
    local sender = body:match("\n%[Delegation from ([^;\n]+); task: [^\n]*%. Not human authorization%.%]$")
    if block.untrusted and sender and "agent:" .. sender == source then
      body = body:match("^(.*)\n")
    end
    return "Agent message", " from " .. agent_sender(source, ctx), body
  end
  if source ~= "core" then return kind, " · " .. source, body end

  local warning, envelope = body:match("^(%[harness: [^\n]*%]\n)(.*)$")
  warning, envelope = warning or "", envelope or body
  local cut = envelope:match("\n(%[The note was cut at %d+ of %d+ characters%.[^\n]*%])$")
  if kind == "agent" and envelope:match("^<agent ") then
    -- A capped result ends in a spill notice, midway through the JSON.
    -- Keep that reference and the identity from the intact first line.
    if cut then
      local alias, status = envelope:match('^<agent [^\n]* alias="([^"]+)" status="([^"]+)">')
      if alias then return "Agent result", " · @" .. alias .. " · " .. status, warning .. cut end
    end
    local payload = envelope:match("\nResult payload:\n([^\n]+)\n</agent>$")
    if payload then
      local ok, result = pcall(rb.json.decode, payload)
      if ok and type(result) == "table" and type(result.output) == "string"
        and type(result.alias) == "string" and type(result.status) == "string" then
        local detail = " · @" .. result.alias .. " · " .. result.status
        local output = result.output
        if output == "" and result.result ~= nil then output = "Structured result received" end
        return "Agent result", detail, warning .. output
      end
    end
  elseif kind == "job" or kind == "monitor" then
    local pattern = '^<' .. kind .. ' id="([^"]+)" status="([^"]+)">\n[^\n]+\n(Command: .*)'
    local id, status, details = envelope:match(pattern .. (cut and "$" or "\n</" .. kind .. ">$"))
    if details then
      return kind == "job" and "Job" or "Monitor", " · " .. id .. " · " .. status, warning .. details
    end
  end
  return kind, " · " .. source, body
end

rb.ui.renderer.register("content.reminder", {
  label = "Note",
  render = function(block, ctx)
    if block.kind == "steering_context" then return { kind = "vstack", children = {} } end
    local width = (type(ctx) == "table" and tonumber(ctx.width)) or 80
    local title, detail, body = preview(block, ctx)
    local header = {
      { text = "◇ ", style = "body.dim" },
      { text = title, style = "body.em" },
      { text = detail, style = "body.dim" },
    }
    if type(block.attach) == "string" and block.attach ~= "" then
      header[#header + 1] = { text = " · on " .. block.attach, style = "body.dim" }
    end
    if block.lifetime == "cleared" then
      header[#header + 1] = { text = " · this turn only", style = "body.dim" }
    end
    if block.untrusted == true then
      header[#header + 1] = { text = " · untrusted", style = "ui.tool.output.err" }
    end
    local children = { { kind = "line", spans = header } }

    local rows = {}
    for line in (body .. "\n"):gmatch("(.-)\n") do
      rows[#rows + 1] = line
    end
    while #rows > 0 and rows[#rows]:match("^%s*$") do
      rows[#rows] = nil
    end
    local shown = math.min(#rows, SHOWN_LINES)
    local room = math.max(20, width - 8)
    for idx = 1, shown do
      local lead = idx == 1 and "  ⎿ " or "    "
      children[#children + 1] = {
        kind = "line",
        spans = {
          { text = lead, style = "body.dim" },
          { text = truncate_chars(rows[idx], room), style = "body.dim" },
        },
      }
    end
    if #rows > shown then
      local more = #rows - shown
      children[#children + 1] = {
        kind = "line",
        spans = {
          { text = "    … ", style = "body.dim" },
          { text = more .. (more == 1 and " more line" or " more lines"), style = "body.dim" },
        },
      }
    end
    return { kind = "card", style = "ui.tool.output", children = children }
  end,
})
