-- Pipeline-progress panel — renders pipeline stage trees.

rb.ui.panel.register("pipeline_progress", {
  group = "sidebar",
  description = "Pipeline stage progress",

  render = function(ctx)
    local state = ctx.state or {}
    local pipelines = (state.pipelines and state.pipelines.by_id) or {}
    local children = {}

    for pipe_id, pipe in pairs(pipelines) do
      children[#children + 1] = {
        kind = "line",
        spans = {
          { text = "⬡ ", style = "pipeline.event.label" },
          { text = pipe.label or pipe_id, style = "pipeline.event" },
          { text = "  " .. (pipe.status or "available"), style = "status.dim" },
        },
      }

      local nodes = pipe.nodes or pipe.stages or {}
      for _, stage in ipairs(nodes) do
        local stage_style = "pipeline.stage.pending"
        if stage.status == "done" or stage.status == "completed" then
          stage_style = "pipeline.stage.done"
        elseif stage.status == "active" or stage.status == "running" then
          stage_style = "pipeline.stage.active"
        end
        children[#children + 1] = {
          kind = "line",
          spans = {
            { text = "  ○ ", style = stage_style },
            { text = stage.label or stage.name or stage.id or "stage", style = stage_style },
          },
        }
      end
    end

    if #children == 0 then
      children[#children + 1] = {
        kind = "text",
        text = "No pipelines loaded.",
        style = "body.dim",
      }
    end

    return {
      kind = "card",
      border = "rounded",
      title = "pipelines",
      style = "panel.sidebar",
      children = children,
    }
  end,
})
