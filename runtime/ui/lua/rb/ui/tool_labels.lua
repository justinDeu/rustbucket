-- Tool label mapping: the human-readable label of each built-in tool.
-- `rb.ui.tool_label(name)` reads the table this file fills. A name with no
-- entry gets a title-cased fallback, and a tool of an MCP server reads as
-- "server · tool"; both are in the binding, so a tool a plugin adds needs no
-- entry here.

local LABELS = {
  shell      = "Shell",
  read_file  = "Read",
  write_file = "Write",
  edit_file  = "Edit",
  grep       = "Grep",
  glob       = "Glob",
  spawn            = "Agent",
  spawn_apply      = "Apply agent changes",
  spawn_cancel     = "Stop agent",
  agent_sessions   = "List agent sessions",
  agent_transcript = "Agent transcript",
  agent_send       = "Send agent message",
  agent_message_status = "Agent message status",
  submit_result    = "Submit result",
  wait             = "Wait",
  monitor_cancel   = "Stop monitor",
  monitor_list     = "Monitors",
  monitor_register = "Monitor",
  exit_plan  = "Plan",
  web_fetch  = "Fetch",
  web_search = "Web search",
  use_skill  = "Use skill",
  list_skills = "List skills",
  list_models = "List models",
}

for name, label in pairs(LABELS) do
  rb.ui.tool_label.set(name, label)
end

return { tool_label = rb.ui.tool_label }
