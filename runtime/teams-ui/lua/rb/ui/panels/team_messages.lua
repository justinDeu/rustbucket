-- Team-messages panel — renders recent inter-agent messages.
local function normalized_team_message(msg)
  local normalized = {}
  for key, value in pairs(msg or {}) do
    normalized[key] = value
  end
  if normalized.from_agent == nil and normalized.from ~= nil then
    normalized.from_agent = normalized.from
  end
  if normalized.text == nil and normalized.body ~= nil then
    normalized.text = normalized.body
  end
  if normalized.direction == nil then
    normalized.direction = "inbound"
  end
  return normalized
end


rb.ui.panel.register("team_messages", {
  group = "sidebar",
  description = "Recent team / inter-agent messages",

  render = function(ctx)
    local state = ctx.state or {}
    local teams_by_id = (state.teams and state.teams.by_id) or {}
    local recent_messages = (state.teams and state.teams.messages) or {}
    local grouped = {}
    local children = {}

    for team_id, team in pairs(teams_by_id) do
      grouped[team_id] = {
        team = team,
        messages = {},
      }
    end

    for _, msg in ipairs(recent_messages) do
      local team_id = msg.team_id or "unknown"
      grouped[team_id] = grouped[team_id] or {
        team = teams_by_id[team_id] or { id = team_id, name = team_id },
        messages = {},
      }
      table.insert(grouped[team_id].messages, msg)
    end

    for team_id, entry in pairs(grouped) do
      local messages = entry.messages or {}
      if #messages > 0 then
        children[#children + 1] = {
          kind = "line",
          spans = {
            { text = "team ", style = "body.dim" },
            { text = (entry.team and entry.team.name) or team_id, style = "team.message.agent" },
          },
        }

        for _, msg in ipairs(messages) do
          local node = nil
          local render_msg = normalized_team_message(msg)
          if rb.ui.renderer and rb.ui.renderer.render then
            node = rb.ui.renderer.render("content.team_message", render_msg, ctx)
          end
          if not node then
            node = {
              kind = "line",
              spans = {
                { text = tostring(render_msg.from_agent or "agent") .. ": ", style = "team.message.agent" },
                { text = render_msg.text or "", style = "team.message" },
              },
            }
          end
          children[#children + 1] = node
        end
      end
    end

    if #children == 0 then
      children[#children + 1] = {
        kind = "text",
        text = "No team messages.",
        style = "body.dim",
      }
    end

    return {
      kind = "card",
      border = "rounded",
      title = "teams",
      style = "panel.sidebar",
      children = children,
    }
  end,
})
