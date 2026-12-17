-- /context uses two scales: the session's last known occupancy against the
-- model window, and estimated sources within the last request's input.
-- rb.ui.context.rows(state, width) also works in other panels.

local M = {}

local function tokens(value)
  return (tostring(math.floor(value)):reverse():gsub("(%d%d%d)", "%1,"):reverse():gsub("^,", ""))
end

local function percent(value, total)
  if value == 0 then
    return "0%"
  elseif value * 100 < total then
    return "<1%"
  elseif value < total and value * 100 > total * 99 then
    return ">99%"
  end
  return string.format("%d%%", math.floor(value * 100 / total + 0.5))
end

local function bar(line, value, total, width, style)
  local filled = math.min(width, math.floor(value * width / total + 0.5))
  if value < total then
    filled = math.min(filled, width - 1)
  end
  -- A sliver marks a nonzero amount too small to fill a cell.
  local sliver = value > 0 and filled == 0
  line:append(sliver and "╺" or string.rep("━", filled), style)
  line:append(string.rep("─", width - filled - (sliver and 1 or 0)), "ui.context.track")
  return line
end

local function capacity_rows(context, width)
  local text = rb.ui.kit.text
  local used = tonumber(context.used) or 0
  local window = tonumber(context.window) or 0
  local header = text.line():append("Last known context", "ui.title")
  if window <= 0 or used <= 0 then
    local known = used > 0 and (tokens(used) .. " used") or "Usage unavailable"
    local capacity = window > 0 and (tokens(window) .. " capacity") or "Capacity unknown"
    if #known + #capacity + 5 <= width then
      return { header, text.line(known .. "  ·  " .. capacity) }
    end
    return { header, text.line(known), text.line(capacity) }
  end

  local share = percent(used, window)
  local style = used > window and "ui.context.over" or "ui.context.used"
  header:append(string.rep(" ", math.max(2, width - header:width() - #share)))
  header:append(share, style)

  local occupied = tokens(used) .. " used"
  local capacity = tokens(window) .. " capacity"
  local use = occupied .. " / " .. capacity
  local remaining = tokens(math.max(0, window - used)) .. " remaining"
  local lines = { header, bar(text.line(), used, window, width, style) }
  if #use + #remaining + 5 <= width then
    lines[#lines + 1] = text.line():append(use):append("  ·  " .. remaining, "ui.muted")
  else
    if #use <= width then
      lines[#lines + 1] = text.line(use)
    else
      lines[#lines + 1] = text.line(occupied)
      lines[#lines + 1] = text.line(capacity)
    end
    lines[#lines + 1] = text.line():append(remaining, "ui.muted")
  end
  if used > window then
    lines[#lines + 1] = text.line():append(tokens(used - window) .. " over capacity", style)
  end
  return lines
end

local MESSAGE_CATEGORIES = {
  { "User messages", "user", "user" },
  { "Assistant", "assistant", "assistant" },
  { "Tool calls", "tool_calls", "tools" },
  { "Tool results", "tool_results", "tools" },
  { "Skill catalog", "skill_list", "skills" },
  { "Loaded skills", "skills", "skills" },
  { "Summary", "summary", "auxiliary" },
  { "Notes", "notes", "auxiliary" },
  { "Mentions", "mentions", "auxiliary" },
  { "Framing", "framing", "auxiliary" },
}

local function categories(breakdown)
  local rows = {}
  local total, label_width = 0, 0
  local function add(label, value, role)
    value = tonumber(value) or 0
    if value > 0 then
      rows[#rows + 1] = { label = label, value = value, style = "ui.context." .. role }
      total = total + value
      label_width = math.max(label_width, #label)
    end
  end

  add("System prompt", breakdown.system, "system")
  add("Tool schemas", breakdown.tools, "tools")
  local parts = breakdown.parts
  local messages = tonumber(breakdown.messages) or 0
  local attributed = 0
  if type(parts) == "table" then
    for _, category in ipairs(MESSAGE_CATEGORIES) do
      attributed = attributed + (tonumber(parts[category[2]]) or 0)
    end
  end

  if attributed > 0 and attributed <= messages then
    for _, category in ipairs(MESSAGE_CATEGORIES) do
      add(category[1], parts[category[2]], category[3])
    end
    add("Other messages", messages - attributed, "auxiliary")
  else
    -- Older records have a single transcript figure.
    add("Transcript", messages, "assistant")
  end
  add("Attachments", breakdown.attachments, "attachments")
  return rows, total, label_width
end

local function request_rows(lines, breakdown, width)
  local text = rb.ui.kit.text
  local title = width >= 30 and "Last request · estimated input" or "Estimated request input"
  lines[#lines + 1] = text.line():append(title, "ui.title")
  if type(breakdown) ~= "table" then
    lines[#lines + 1] = text.line():append("Breakdown unavailable until a response reports it.", "ui.muted")
    return
  end

  local rows, total, label_width = categories(breakdown)
  if total == 0 then
    lines[#lines + 1] = text.line("0 estimated input tokens")
    return
  end
  local total_text = tokens(total)
  local token_width = math.max(#total_text, #"Tokens")
  local share_width = 4
  local graph_width = width - label_width - token_width - share_width - 6
  local compact = graph_width < 3

  local function figures(line, count, share, style)
    return line:append(text.pad(count, token_width, "right"), style):append("  ")
      :append(text.pad(share, share_width, "right"), style)
  end

  if not compact then
    local header = text.line():append(string.rep(" ", label_width + graph_width + 4))
    lines[#lines + 1] = figures(header, "Tokens", "%", "ui.muted")
  end
  for _, row in ipairs(rows) do
    local line = text.line():append(row.label, row.style)
    if compact then
      line:append("  " .. tokens(row.value) .. "  " .. percent(row.value, total))
    else
      line:append(string.rep(" ", label_width - #row.label + 2))
      bar(line, row.value, total, graph_width, row.style):append("  ")
      figures(line, tokens(row.value), percent(row.value, total))
    end
    lines[#lines + 1] = line
  end
  local label = compact and "Total" or "Estimated total"
  local sum = text.line():append(label, "ui.title")
  if compact then
    sum:append("  " .. total_text .. " tokens", "ui.title")
  else
    sum:append(string.rep(" ", label_width + graph_width + 4 - #label))
    figures(sum, total_text, "100%", "ui.title")
  end
  lines[#lines + 1] = sum
end

---The lines of the view for `state` at `width`.
---@param state table
---@param width integer
---@return rb.ui.kit.Line[]
function M.rows(state, width)
  local status = type(state) == "table" and state.status or nil
  status = type(status) == "table" and status or {}
  local context = type(status.context) == "table" and status.context or {}
  local lines = capacity_rows(context, width)
  lines[#lines + 1] = rb.ui.kit.text.line("")
  request_rows(lines, status.breakdown, width)
  return lines
end

local open_win

---Open the view, or bring the open one to the front.
---@return rb.ui.kit.Win
function M.open()
  local k = rb.ui.kit
  if open_win and open_win:is_mounted() then
    open_win:focus()
    return open_win
  end
  local scroll = k.Scroll.new({ rows = {} })
  local win
  win = k.Win.new({
    name = "context",
    style = "dialog",
    title = "Context",
    width = 68,
    redraw = "manual",
    child = scroll,
    keys = { j = "next", k = "prev", gg = "first", G = "last" },
    render = function(_, ctx)
      scroll:set_rows(function(width)
        return M.rows(ctx.state, width)
      end)
      return scroll
    end,
  })
  local events = rb.ui.on("server.event", function()
    win:redraw()
  end, { types = { "StatusChanged" } })
  win:on("close", function()
    events:remove()
    if open_win == win then
      open_win = nil
    end
  end)
  open_win = win
  return win:mount()
end

return M
