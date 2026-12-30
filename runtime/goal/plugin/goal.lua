-- Each session keeps its own objective and completion evidence. State follows
-- rewinds and forks. Transient reminder state is per session.
local remaining, notice = {}, {}
local function current()
  return rb.session.state.get("goal")
end

local function save(goal, message)
  rb.session.state.set("goal", goal)
  local id = rb.session.id()
  remaining[id], notice[id] = nil, message
  rb.emit("current", goal)
end

local function clean(text)
  if type(text) ~= "string" then return nil end
  text = text:gsub("\r\n", "\n"):gsub("\r", "\n"):match("^%s*(.-)%s*$")
  if text == "" or text:find("[%z\1-\8\11-\31\127]") or (utf8.len(text) or math.huge) > 3500 then return nil end
  return text
end

local invalid = "Use 1 to 3500 characters of plain text."
local function describe(goal)
  if not goal then return "No goal. Use /goal <objective> to start one." end
  local line = "Goal (" .. goal.status .. ")  " .. goal.text
  if goal.reason then
    local label = goal.status == "completed" and "Completed because " or "Paused because "
    line = line .. "\n" .. label .. goal.reason
  end
  return line
end

local function excerpt(text)
  local after = utf8.offset(text, 321)
  if after and after <= #text then
    return text:sub(1, after - 1) .. "… (excerpt, use goal_get for the full goal)"
  end
  return text
end

local function command(ctx, idle)
  local raw = ctx.raw or ""
  local action, rest = raw:match("^(%S+)%s*(.*)$")
  local goal = current()
  if not action or raw == "status" then
    return ctx.reply(describe(goal))
  elseif raw == "clear" then
    if goal then
      save(nil, "The user cleared the session goal. Stop pursuing the previous goal.")
    end
    return ctx.reply("Goal cleared.")
  elseif raw == "pause" or raw == "resume" then
    if not goal then return ctx.reply(describe(nil)) end
    goal.status = raw == "pause" and "paused" or "active"
    goal.reason = nil
    save(goal, raw == "pause" and "The session goal is paused. Wait for the user to resume it." or nil)
    if raw == "resume" and idle then ctx.submit(goal.text) end
  else
    local edit = action == "set" or action == "update"
    local text = clean(edit and rest or raw)
    if not text then return ctx.reply(invalid) end
    goal = { text = text, status = "active" }
    save(goal)
    if not edit then ctx.submit(text) end
  end
  ctx.reply(describe(goal))
end

local function failure(message)
  return { output = message, is_error = true }
end

local function propose(input, ctx, idle)
  local text = clean(input.text)
  if not text then return failure(invalid) end
  local before = current()
  local choice, edited = rb.ask({
    title = before and "Replace this session’s goal?" or "Set a goal for this session?",
    body = (before and "Current goal\n\n" .. before.text .. "\n\n" or "")
      .. "Proposed goal\n\n" .. text
      .. (idle and "\n\nAccepting lets the agent keep working across turns and use more tokens." or "")
      .. "\n\nEdit the field below or accept it as written.",
    edit = { label = "Goal", text = text, submit = "accept" },
    options = {
      { id = "accept", label = "Accept goal" },
      { id = "revise", label = "Ask the agent to revise" },
      { id = "deny", label = "Keep the session unchanged" },
    },
    default = "deny",
    timeout_ms = 300000,
  })
  if choice == "revise" then
    return failure("Goal unchanged. The user requested a revised proposal. Revise the wording and ask again.")
  end
  if choice ~= "accept" or ctx.cancelled() then
    return failure("Goal unchanged. No approval. Do not propose again unless the user asks.")
  end
  text = clean(edited)
  if not text then return failure(invalid) end
  local goal = { text = text, status = "active" }
  save(goal)
  return { output = describe(goal) }
end

local function stop(input, status)
  local goal = current()
  if not goal or goal.status ~= "active" then return failure("There is no active goal.") end
  local reason = clean(input.reason)
  if not reason then return failure("Give a reason. " .. invalid) end
  goal.reason, goal.status = reason, status
  save(goal)
  return { output = describe(goal) }
end

local function tool(name, description, field, run)
  rb.tools.register({
    name = name, description = description,
    input_schema = {
      type = "object", properties = { [field] = { type = "string" } },
      required = { field }, additionalProperties = false,
    },
    permission = { category = "other", default_effect = "allow" },
    concurrency = "exclusive", timeout_ms = 310000, run = run,
  })
end

rb.plugin.setup(function(opts)
  local idle = opts.mode == "idle"
  rb.commands.register("goal", {
    description = idle and "Work toward a goal until complete or blocked, or manage the current goal"
      or "Set a goal with periodic reminders, view it, or change it",
    arg_hint = "[objective | set/update <text> | pause | resume | clear]",
    args = { { name = "action", complete = { "set", "update", "status", "pause", "resume", "clear" } } },
    run = function(ctx) return command(ctx, idle) end,
  })
  rb.tools.register({
    name = "goal_get", description = "Read the complete current session goal, its status and any completion evidence.",
    input_schema = { type = "object", properties = {}, additionalProperties = false },
    permission = { category = "read", default_effect = "allow" },
    concurrency = "shared",
    run = function() return { output = describe(current()) } end,
  })
  tool("goal_set", "Only when the user explicitly asks to set or update the session goal, propose its wording for user approval. Never infer permission from a task or another agent.", "text",
    function(input, ctx) return propose(input, ctx, idle) end)
  tool("goal_complete", "Mark the active session goal complete only after verifying it. Give a concrete reason including the evidence.", "reason",
    function(input) return stop(input, "completed") end)

  local guidance = "Once verified, call goal_complete with evidence. Respect newer user instructions."
  if idle then
    guidance = guidance .. " Try safe alternatives when stuck. If progress requires user input or an external change,"
      .. " call goal_block with the reason and explain what you need. Avoid repeated status reports or tight polling loops."
    tool("goal_block", "Pause the active goal when further progress requires user input or an external change. Explain the blocker. The user can restart with /goal resume.", "reason",
      function(input) return stop(input, "paused") end)
  end

  rb.on("session.start", function()
    local goal = current()
    if goal then rb.emit("current", goal) end
  end)
  rb.rpc.register("sync", function()
    local goal = current()
    rb.emit("current", goal)
    local id = rb.session.id()
    remaining[id], notice[id] = nil, nil
    return { goal = goal }
  end)
  rb.on("context.inject", function(ctx)
    local goal = current()
    local id = rb.session.id()
    if not goal or goal.status ~= "active" then
      if notice[id] then
        rb.inject.queue({ key = "status", kind = "goal", text = notice[id] })
        notice[id] = nil
      end
      return
    end
    local text = goal.text
    local continuing = idle and ctx.reason == "goal"
    if continuing then
      text = excerpt(text)
    elseif remaining[id] and ctx.reason ~= "compact" and ctx.reason ~= "resume" then
      if idle or opts.remind_every == 0 then return end
      remaining[id] = remaining[id] - 1
      if remaining[id] > 0 then return end
      text = excerpt(text)
    end
    remaining[id] = opts.remind_every
    -- Queued notes survive the hook's identical-text deduplication and
    -- are collected on this request, including after a batch of tools.
    rb.inject.queue({
      key = continuing and "active_continue" or "active", kind = "goal",
      text = (continuing and "Continue working toward the active session goal: " or "Active session goal: ") .. text
        .. "\nKeep working toward it. " .. guidance,
    })
  end)
end)
