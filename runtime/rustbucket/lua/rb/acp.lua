-- Register a fixed, trusted external agent as a daemon process tool.
-- Only the prompt comes from the model, on stdin. The normal command gate
-- sees the executable and every argument before a program is started.
local M = {}

function M.register(spec)
  assert(type(spec) == "table", "acp.register expects a table")
  assert(type(spec.binary) == "string" and spec.binary:sub(1, 1) == "/", "absolute RustBucket binary required")
  assert(type(spec.agent) == "string" and spec.agent:sub(1, 1) == "/", "absolute ACP agent path required")
  assert(spec.args == nil or type(spec.args) == "table", "agent arguments must be a list")
  local args = { "acp", "client", "--", spec.agent }
  for _, arg in ipairs(spec.args or {}) do
    assert(type(arg) == "string", "agent arguments must be strings")
    args[#args + 1] = arg
  end
  rb.tools.register({
    name = spec.name,
    description = spec.description,
    input_schema = {
      type = "object",
      properties = { prompt = { type = "string" } },
      required = { "prompt" },
      additionalProperties = false,
    },
    permission = { category = "execute", default_effect = "ask" },
    command = { program = spec.binary, args = args, stdin_param = "prompt" },
    timeout_ms = spec.timeout_ms or 300000,
  })
end

return M
