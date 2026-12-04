-- Defines the core sections of the system prompt. Each text is a file
-- under prompts/, which Rust embeds as well: the copy it falls back to when
-- this component is off or failed.

local M = {}

-- The base prompt of a top-level session, in the order the model reads it.
M.BASE = {
  "identity",
  "how_to_work",
  "tools",
  "changing_code",
  "verifying",
  "safety",
  "delegating",
  "communicating",
}

local function trim(text)
  return (text:gsub("^%s+", ""):gsub("%s+$", ""))
end

-- The text of prompts/<name>.md as the model reads it: trimmed, with the
-- harness named in place of `{{harness}}`.
function M.text(name)
  local raw = rb.plugin.read("prompts/" .. name .. ".md")
  if raw == nil then
    error("the prompt component has no prompts/" .. name .. ".md")
  end
  local harness = rb.prompt.harness()
  return (trim(raw):gsub("{{harness}}", function()
    return harness
  end))
end

function M.setup(opts)
  for _, name in ipairs(M.BASE) do
    rb.prompt.core("core.base." .. name, { text = M.text(name) })
  end
  rb.prompt.core("core.subagent", { text = M.text("subagent") })
  rb.prompt.core("core.reminders", { text = M.text("reminders") })
  require("rb.prompt.instructions").install(opts)
  require("rb.prompt.env").install(opts)
  require("rb.prompt.compact").install(opts)
end

return M
