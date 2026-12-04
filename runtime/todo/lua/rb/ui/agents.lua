-- Agent roster comes from the daemon's typed RunList and child events,
-- never from text in the parent's tool results.
local M = {}
local agent_focus = require("rb.ui.agent_focus")

function M.rows(state, height)
  local runs = type(state) == "table" and state.runs or nil
  local by_id = type(runs) == "table" and runs.by_id or nil
  local entries = {}
  if type(by_id) == "table" then
    for id, run in pairs(by_id) do
      if type(run) == "table" then entries[#entries + 1] = { id = id, run = run } end
    end
  end
  table.sort(entries, function(a, b) return a.id < b.id end)
  local rows = {}
  local room = math.max(0, height)
  for i, entry in ipairs(entries) do
    if #rows >= room then break end
    local run = entry.run
    local name = agent_focus.name(run.focus or run.agent_id)
    local status = tostring(run.status or "running")
    local mark = status == "running" and "▶" or (status == "succeeded" and "✓" or (status == "cancelled" and "−" or "!"))
    rows[#rows + 1] = { kind = "line", spans = {
      { text = mark .. " " .. name, style = status == "running" and "status.warn" or "body" },
      { text = " " .. status, style = "body.dim" },
    } }
  end
  if #entries > #rows and room > 0 then
    rows[room] = { kind = "text", text = "… " .. (#entries - room + 1) .. " more", style = "body.dim" }
  end
  local jobs = type(state) == "table" and state.jobs or nil
  local items = type(jobs) == "table" and jobs.items or nil
  if type(items) == "table" then
    for _, job in ipairs(items) do
      if #rows >= room then break end
      if type(job) == "table" and job.status == "running" then
        rows[#rows + 1] = { kind = "text", text = "▶ job " .. tostring(job.id or "") .. " running", style = "status.warn" }
      end
    end
  end
  if #entries == 0 and #rows == 0 and room > 0 then
    rows[1] = { kind = "text", text = "No agents.", style = "body.dim" }
  end
  return rows
end

function M.render(ctx)
  local area = ctx.area or {}
  return { kind = "card", border = "rounded", title = "agents", style = "panel.sidebar",
    children = M.rows(ctx.state, math.max(1, (tonumber(area.height) or 10) - 2)) }
end

return M
