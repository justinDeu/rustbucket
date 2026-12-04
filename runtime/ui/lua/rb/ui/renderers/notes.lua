-- A note: text the harness, a plugin or a client put in front of the model.
-- Shown where it went in, as a small card that says what it is about and
-- who sent it, with the start of its text. The model read all of it.
--
--   ◇ job · core
--     ⎿ <job id="job_3" status="exited">
--       A background command you started has finished.
--       … 4 more lines

local SHOWN_LINES = 4

local function truncate_chars(s, max)
  s = tostring(s or "")
  local ok, len = pcall(utf8.len, s)
  if not ok or not len or len <= max then
    return s
  end
  local cut = utf8.offset(s, max)
  return (cut and s:sub(1, cut - 1) or s) .. "…"
end

rb.ui.renderer.register("content.reminder", {
  label = "Note",
  render = function(block, ctx)
    if block.kind == "steering_context" then return { kind = "vstack", children = {} } end
    local width = (type(ctx) == "table" and tonumber(ctx.width)) or 80
    local header = {
      { text = "◇ ", style = "body.dim" },
      { text = tostring(block.kind or "note"), style = "body.em" },
      { text = " · " .. tostring(block.source or "?"), style = "body.dim" },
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
    for line in (tostring(block.text or "") .. "\n"):gmatch("(.-)\n") do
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
