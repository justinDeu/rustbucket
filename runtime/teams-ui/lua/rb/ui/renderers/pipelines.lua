-- Content-block renderers for pipeline / agent-run events.

local encode_value = require("rb.util.tbl").inspect


rb.ui.renderer.register("content.pipeline_event", {
  label = "Pipeline Event",
  render = function(block, ctx)
    local label = block.event_type or "event"
    local pipeline_id = block.pipeline_id or "—"

    return {
      kind = "line",
      spans = {
        { text = "[pipeline] ", style = "pipeline.event.label" },
        { text = pipeline_id .. ": ", style = "pipeline.event" },
        { text = label, style = "pipeline.event" },
      },
    }
  end,
})

rb.ui.renderer.register("content.agent_run_event", {
  label = "Agent Run Event",
  render = function(block, ctx)
    local run_id    = block.run_id or "—"
    local agent_id  = block.agent_id or "—"
    local event_type = block.event_type or "event"

    local status_style = "status.info"
    if event_type == "completed" then
      status_style = "status.ok"
    elseif event_type == "failed" then
      status_style = "status.err"
    elseif event_type == "started" then
      status_style = "status.warn"
    end

    return {
      kind = "line",
      spans = {
        { text = "[run] ",          style = "pipeline.event.label" },
        { text = agent_id .. " ",  style = "team.message.agent" },
        { text = run_id .. ": ",   style = "body.dim" },
        { text = event_type,       style = status_style },
      },
    }
  end,
})

rb.ui.renderer.register("content.shared_context_update", {
  label = "Shared Context Update",
  render = function(block, ctx)
    local key   = block.key or "?"
    local value = block.value

    local value_text
    if value == nil then
      value_text = "(removed)"
    elseif type(value) == "table" then
      value_text = encode_value(value)
    else
      value_text = tostring(value)
    end

    return {
      kind = "line",
      spans = {
        { text = "[ctx] ",       style = "pipeline.event.label" },
        { text = key .. " = ",  style = "context.entry.key" },
        { text = value_text,    style = "context.entry.value" },
      },
    }
  end,
})

-- Extract a human-readable summary of the tool arguments.
-- Shell commands show the command string prominently.
-- File operations show the path.
-- Other tools show key-value pairs.
local function summarize_args(tool_name, args)
  if type(args) ~= "table" then
    if type(args) == "string" then
      return args
    end
    return tostring(args)
  end

  -- Shell tool: show the command string
  if tool_name == "shell" then
    local cmd = args.cmd or args.command or args[1]
    if cmd then
      return cmd
    end
  end

  -- File tools: show the path
  if tool_name == "edit_file" or tool_name == "read_file" or tool_name == "write_file" then
    local path = args.path or args.file_path or args.file
    if path then
      local op = tool_name == "edit_file" and "edit" or
                 tool_name == "read_file" and "read" or "write"
      return op .. ": " .. path
    end
  end

  -- Generic: show first few key-value pairs
  local parts = {}
  local count = 0
  for k, v in pairs(args) do
    if type(v) ~= "table" then
      parts[#parts + 1] = k .. ": " .. tostring(v)
    end
    count = count + 1
    if count >= 3 then
      break
    end
  end
  if #parts > 0 then
    return table.concat(parts, "  ")
  end

  return nil
end


rb.ui.renderer.register("content.approval_request", {
  label = "Approval Request",
  render = function(block, ctx)
    local raw_tool = block.tool_name or "unknown"
    local tool     = rb.ui.tool_label(raw_tool)
    local run_id = block.run_id or ""
    local mode   = block.mode or ""
    local rules  = block.matched_rules
    local args   = block.args

    local summary = summarize_args(raw_tool, args)

    local children = {}

    -- Tool name header
    children[#children + 1] = {
      kind = "line",
      spans = {
        { text = tool, style = "ui.approval.title" },
      },
    }

    -- Command/operation summary (single line, truncated if needed)
    if summary then
      local max_width = (ctx.area and ctx.area.width or 168) - 4
      local text = summary
      if #text > max_width then
        text = text:sub(1, math.max(0, max_width - 1)) .. "\226\128\166"
      end
      children[#children + 1] = {
        kind  = "line",
        spans = {
          { text = text, style = "ui.approval.summary" },
        },
      }
    end

    -- Permission mode and matched rules
    if mode ~= "" then
      children[#children + 1] = {
        kind = "line",
        spans = {
          { text = "mode: ", style = "body.dim" },
          { text = mode,   style = "ui.approval.body" },
        },
      }
    end

    if rules and #rules > 0 then
      local rule_str = table.concat(rules, ", ")
      children[#children + 1] = {
        kind = "line",
        spans = {
          { text = "rules: ", style = "body.dim" },
          { text = rule_str, style = "ui.approval.body" },
        },
      }
    end

    -- Spacer
    children[#children + 1] = {
      kind = "spacer",
      height = 1,
    }

    -- Key hints
    local hint_parts = {
      { text = "[y]", style = "ui.approval.key" },
      { text = " allow", style = "ui.approval.key" },
      { text = "  ", style = "body.dim" },
      { text = "[s]", style = "ui.approval.key" },
      { text = " session", style = "ui.approval.key" },
      { text = "  ", style = "body.dim" },
      { text = "[a]", style = "ui.approval.key" },
      { text = " always", style = "ui.approval.key" },
      { text = "  ", style = "body.dim" },
      { text = "[n]", style = "status.err" },
      { text = " deny", style = "status.err" },
    }
    if run_id ~= "" and run_id ~= "—" then
      hint_parts[#hint_parts + 1] = { text = "  ", style = "body.dim" }
      hint_parts[#hint_parts + 1] = { text = run_id, style = "body.dim" }
    end
    children[#children + 1] = {
      kind = "line",
      spans = hint_parts,
    }

    return {
      kind     = "card",
      style    = "ui.approval.border",
      title    = "permission",
      children = children,
    }
  end,
})
