-- Content-block renderer for team_message blocks.

rb.ui.renderer.register("content.team_message", {
  label = "Team Message",
  render = function(block, ctx)
    local agent_label = block.from_agent or "agent"
    local direction   = block.direction == "outbound" and "→" or "←"

    local header = {
      kind = "line",
      spans = {
        { text = direction .. " ",    style = "team.message.glyph" },
        { text = agent_label .. ": ", style = "team.message.agent" },
      },
    }

    local body = {
      kind  = "text",
      text  = block.text or "",
      style = "team.message",
    }

    return {
      kind     = "vstack",
      children = { header, body },
    }
  end,
})
