-- Presentation of structured built-in results. Model output and hook input
-- still come from the original result block.
local M = {}
local array_marker = getmetatable(rb.json.array({}))

local function field(value, key, kind)
  if type(value) == "table" and type(value[key]) == kind then
    return value[key]
  end
end

local function array_field(value, key)
  local array = field(value, key, "table")
  if array and getmetatable(array) == array_marker then return array end
end

local function one_line(text)
  return (text:gsub("[%c%s]+", " "):gsub("^ ", ""):gsub(" $", ""))
end

local function count(n, singular)
  return tostring(n) .. " " .. singular .. (n == 1 and "" or "s")
end

local function answer_text(value)
  if type(value) == "string" then return value end
  if type(value) == "boolean" then return value and "Yes" or "No" end
  if value == rb.json.null or value == nil then return "No answer" end
  if type(value) == "table" and getmetatable(value) == array_marker and #value > 0 then
    for _, label in ipairs(value) do
      if type(label) ~= "string" then return nil end
    end
    return table.concat(value, ", ")
  end
end

local function questions(payload)
  if payload.declined == true or payload.unavailable == true then
    local message = field(payload, "message", "string")
    return message and { { text = message } }
  end
  local answers = array_field(payload, "answers")
  if not answers or #answers == 0 then return nil end
  local rows = {}
  for _, entry in ipairs(answers) do
    local question = field(entry, "question", "string")
    local answer = question and answer_text(entry.answer)
    if not answer then return nil end
    rows[#rows + 1] = { label = "Q", text = question }
    rows[#rows + 1] = { label = "A", text = answer }
    local other = field(entry, "other", "string")
    if other and other ~= "" then rows[#rows + 1] = { label = "Other", text = other } end
    local note = field(entry, "note", "string")
    if note and note ~= "" then rows[#rows + 1] = { label = "Note", text = note } end
  end
  return rows
end

local function listing(entries, limit, formatter, empty, title, footer)
  if type(entries) ~= "table" then return nil end
  if #entries == 0 then return { { text = empty } } end
  local rows = {}
  if title then rows[#rows + 1] = { text = title, style = "ui.tool.summary" } end
  for i = 1, math.min(limit, #entries) do
    local row = formatter(entries[i])
    if not row then return nil end
    rows[#rows + 1] = row
  end
  if #entries > limit then
    rows[#rows + 1] = { text = (#entries - limit) .. " more in this result", style = "ui.tool.hint" }
  end
  if footer then rows[#rows + 1] = { text = footer, style = "ui.tool.hint" } end
  return rows
end

local function model(row)
  local provider = field(row, "provider", "string")
  local id = field(row, "model", "string")
  if not (provider and id) then return nil end
  local traits = {}
  local window = field(row, "context_window", "number")
  if window then
    local abbreviated = window >= 1000 and string.format("%gk", window / 1000) or tostring(window)
    traits[#traits + 1] = abbreviated .. " context"
  end
  if row.reasoning == true then traits[#traits + 1] = "reasoning" end
  if row.vision == true then traits[#traits + 1] = "vision" end
  if row.tools == true then traits[#traits + 1] = "tools" end
  if row.billing == "subscription" then traits[#traits + 1] = "subscription" end
  local extra = #traits > 0 and table.concat(traits, " · ") or nil
  return { text = provider .. "/" .. id, extra = extra }
end

local function models(payload, limit)
  local entries = array_field(payload, "models")
  local total = field(payload, "total", "number")
  if not (entries and total) then return nil end
  local empty = total == 0 and "No matching models" or "No models on this page"
  local title = count(total, "model")
  if #entries < total then
    title = string.format("%d on this page · %s found", #entries, title)
  end
  local footer = type(payload.next_offset) == "number" and "More models on the next page" or nil
  return listing(entries, limit, model, empty, title, footer)
end

function M.skill_name(text)
  return text:match("^## Skill: ([^\r\n]+)\r?\n")
end

local function skills(text, limit)
  if text:find("^No skills available%.") then
    return { { text = "No skills available" } }
  end
  if not text:find("^Available skills:") then return nil end
  local entries = {}
  for name, description in text:gmatch("\n%- %*%*(.-)%*%*: ([^\n]*)") do
    entries[#entries + 1] = { text = name, extra = description }
  end
  if #entries == 0 then return nil end
  return listing(entries, limit, function(row) return row end, "", count(#entries, "skill"))
end

local function monitor(row)
  local command = field(row, "command", "string")
  local status = field(row, "status", "string")
  if not (command and status) then return nil end
  local timing = type(row.every_seconds) == "number" and "every " .. row.every_seconds .. "s" or nil
  return { label = status, text = command, extra = timing }
end

local function registered_monitor(payload)
  local row = monitor(payload)
  return row and { row }
end

local function monitors(payload, limit)
  return listing(array_field(payload, "monitors"), limit, monitor, "No monitors")
end

local function sessions(payload, limit)
  return listing(array_field(payload, "sessions"), limit, function(session)
    local id = field(session, "session_id", "string")
    if not id then return nil end
    local title = field(session, "title", "string")
    return { label = session.approved and "Approved" or "Session",
      text = title and title ~= "" and title or id, extra = title and title ~= "" and id or nil }
  end, "No other sessions")
end

local function transcript(payload, limit)
  local messages = array_field(payload, "messages")
  if not messages then return nil end
  local first = math.max(1, #messages - limit + 1)
  local rows = { { text = (payload.running and "Running" or "Finished") .. " · "
    .. count(#messages, "message"), style = "ui.tool.summary" } }
  if first > 1 or payload.next_before then
    rows[#rows + 1] = { text = "Earlier messages available", style = "ui.tool.hint" }
  end
  for i = first, #messages do
    local msg = messages[i]
    local role, blocks = field(msg, "role", "string"), array_field(msg, "content")
    if not (role and blocks) then return nil end
    local parts = {}
    for _, block in ipairs(blocks) do
      local name = field(block, "tool", "string")
      local text = field(block, "text", "string")
      if name then
        local output = field(block, "output", "string")
        text = (block.is_error and "Failed · " or "") .. rb.ui.tool_label(name)
          .. (output and output ~= "" and " · " .. output or "")
      end
      if not text then return nil end
      parts[#parts + 1] = text
    end
    rows[#rows + 1] = { label = role, text = table.concat(parts, " · ") }
  end
  return rows
end

local function message(payload, _, input)
  local status = field(payload, "status", "string")
  if not (status and type(payload.action_id) == "string") then return nil end
  local alias = field(payload.resumed, "alias", "string")
  local text = field(input, "message", "string")
  local rows = {}
  if text and text ~= "" then
    rows[1] = { text = text, style = "body" }
  end
  -- Routine acknowledgements stay in the expandable receipt. A cancelled
  -- or otherwise unexpected delivery needs attention in the folded card.
  if #rows == 0 or (status ~= "queued" and status ~= "delivered") then
    rows[#rows + 1] = { text = "Message " .. status }
  end
  if alias then rows[1].extra = "resumed " .. alias end
  return rows
end

local function applied(payload, _, input)
  local parts = {}
  for _, key in ipairs({ "applied", "already_applied", "conflicts", "refused" }) do
    local paths = array_field(payload, key)
    if not paths then return nil end
    parts[#parts + 1] = #paths .. " " .. key:gsub("_", " ")
  end
  local workspace
  if payload.workspace_removed == true then
    workspace = { text = "Workspace removed" }
  elseif payload.workspace_removed == false then
    workspace = { text = "Workspace retained" }
  end
  if field(input, "discard", "boolean") and payload.workspace_removed == true then
    return { workspace }
  end
  return { { text = table.concat(parts, " · ") }, workspace }
end

local function web_result(row)
  local title = field(row, "title", "string")
  local url = field(row, "url", "string")
  if not url then return nil end
  return title and title ~= "" and { text = title, extra = url } or { text = url }
end

local function search(payload, limit)
  return listing(array_field(payload, "results"), limit, web_result, "No search results")
end

local function submission(payload)
  if payload.recorded == true then return { { text = "Result recorded" } } end
end

local function development(payload)
  local state = field(payload, "state", "string")
  local workflow = field(payload.request, "workflow", "string")
  if not (state and workflow) then return nil end
  local detail = field(payload, "detail", "string")
  return { { label = state, text = workflow, extra = detail ~= "" and detail or nil } }
end

local FORMAT_JSON = {
  ask = questions,
  list_models = models,
  web_search = search,
  monitor_register = registered_monitor,
  monitor_cancel = registered_monitor,
  monitor_list = monitors,
  agent_sessions = sessions,
  agent_transcript = transcript,
  agent_send = message,
  agent_message_status = message,
  spawn_apply = applied,
  submit_result = submission,
  development_submit = development,
  development_status = development,
  development_cancel = development,
}

function M.foldable(tool)
  return tool == "use_skill" or tool == "list_skills" or FORMAT_JSON[tool] ~= nil
end

local function rows_for(T, vm, ctx, summary, payload)
  local opts = ctx.opts or {}
  local width = tonumber(ctx.width) or 80
  local rows = {}
  local function add(spans)
    table.insert(spans, 1, { text = T.gutter(opts, #rows == 0), style = "ui.tool.connector" })
    rows[#rows + 1] = { kind = "line", spans = spans }
  end
  for _, row in ipairs(summary) do
    local spans = {}
    local label = row.label and one_line(row.label) .. "  " or ""
    if row.label then
      spans[#spans + 1] = { text = label, style = "ui.tool.label" }
    end
    local text = T.truncate_chars(one_line(row.text), 180)
    spans[#spans + 1] = {
      text = text,
      style = row.style or "ui.tool.output",
    }
    local available = width - rb.ui.text.width(T.gutter(opts, #rows == 0) .. label .. text) - 6
    if row.extra and row.extra ~= "" and available >= 8 then
      spans[#spans + 1] = {
        text = "  ·  " .. rb.ui.text.ellipsize(one_line(row.extra), available),
        style = "ui.tool.summary",
      }
    end
    add(spans)
  end
  local hint = T.hints.details(opts, not vm.fold.open)
  if vm.fold.foldable then add({ { text = hint, style = "ui.tool.hint" } }) end
  if vm.fold.open then
    local text = vm.result.text
    if payload then
      local ok, pretty = pcall(rb.json.encode, payload, { pretty = true })
      if ok then text = pretty end
    end
    for _, row in ipairs(T.output_rows(vm, ctx, text, true, #rows > 0)) do
      rows[#rows + 1] = row
    end
  end
  return rows
end

function M.install(T, dispatch)
  dispatch.summary.ask = function(input)
    local items = field(input, "questions", "table")
    if items and #items > 0 then return count(#items, "question") end
    return ""
  end
  dispatch.summary.list_models = function(input)
    local query = field(input, "query", "string")
    local offset = field(input, "offset", "number")
    local summary = query and T.truncate_chars(one_line(query), 90) or ""
    if offset and offset > 0 then
      return (summary ~= "" and summary .. " · " or "") .. "offset " .. offset
    end
    return summary
  end
  dispatch.summary.use_skill = function(input)
    local name = field(input, "skill", "string")
    return name and T.truncate_chars(one_line(name), 90) or ""
  end
  dispatch.summary.list_skills = function() return "" end
  dispatch.summary.monitor_list = function() return "" end
  dispatch.summary.submit_result = function() return "" end
  dispatch.summary.monitor_register = function(input)
    local command = field(input, "command", "string")
    return command and T.truncate_chars(one_line(command), 90)
  end
  dispatch.summary.agent_sessions = function() return "" end
  dispatch.summary.agent_transcript = function(input)
    return field(input, "spawn_id", "string") or ""
  end
  dispatch.summary.agent_send = function(input)
    local target = field(input, "target", "table")
    if target and target.kind == "parent" then return "Parent" end
    return field(target, "run_id", "string") or ""
  end
  dispatch.summary.spawn_apply = function(input)
    return field(input, "spawn_id", "string") or ""
  end
  dispatch.summary.development_submit = function(input)
    return field(input, "workflow", "string") or ""
  end

  local function input_rows(vm, ctx)
    if vm.input == nil then return nil end
    local ok, text = pcall(rb.json.encode, vm.input, { pretty = true })
    if not ok then return nil end
    local rows = { { kind = "line", spans = {
      { text = T.gutter(ctx.opts, true), style = "ui.tool.connector" },
      { text = "Input", style = "ui.tool.label" },
    } } }
    for _, row in ipairs(T.output_rows(vm, ctx, text, true, true)) do
      rows[#rows + 1] = row
    end
    return rows
  end
  dispatch.body.agent_send = input_rows
  dispatch.body.spawn_apply = input_rows
  dispatch.body.submit_result = input_rows

  local function skill_rows(vm, ctx)
    if vm.result.is_error then return nil end
    local text = vm.result.text
    local name = M.skill_name(text)
    if name then
      -- The correlated header already says "Used skill" and names it.
      local summary = vm.fold.foldable and {} or { { text = "Used skill " .. name } }
      return rows_for(T, vm, ctx, summary)
    end
    local summary = skills(text, T.collapsed_lines(ctx.opts, vm.tool))
    if summary then return rows_for(T, vm, ctx, summary) end
  end
  dispatch.result.use_skill = skill_rows
  dispatch.result.list_skills = skill_rows

  for tool, format in pairs(FORMAT_JSON) do
    dispatch.result[tool] = function(vm, ctx)
      if vm.result.is_error or not vm.result.text:find("^%s*{") then return nil end
      local ok, payload = pcall(rb.json.decode, vm.result.text)
      if not ok or type(payload) ~= "table" then return nil end
      local summary = format(payload, T.collapsed_lines(ctx.opts, vm.tool), vm.input)
      if summary then return rows_for(T, vm, ctx, summary, payload) end
    end
  end
end

return M
