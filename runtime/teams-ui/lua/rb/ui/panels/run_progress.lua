-- Run-progress panel — shows active agent runs and pipeline progress.

rb.ui.panel.register("run_progress", {
  group = "sidebar",
  description = "Active agent runs and pipeline progress",

  render = function(ctx)
    local state = ctx.state or {}
    local runs = (state.runs and state.runs.by_id) or {}
    local children = {}

    for run_id, run in pairs(runs) do
      local status = run.status or "running"
      local status_style = status == "running" and "status.warn" or "status.dim"
      children[#children + 1] = {
        kind = "line",
        spans = {
          { text = status == "running" and "● " or "○ ", style = status_style },
          { text = run.agent_id or run.agent or run_id, style = "team.message.agent" },
        },
      }
      if run.label then
        children[#children + 1] = { kind = "text", text = "  " .. run.label, style = "body.dim" }
      end
    end

    if #children == 0 then
      children[#children + 1] = {
        kind = "text",
        text = "No active runs.",
        style = "body.dim",
      }
    end

    return {
      kind = "card",
      border = "rounded",
      title = "runs",
      style = "panel.sidebar",
      children = children,
    }
  end,
})
