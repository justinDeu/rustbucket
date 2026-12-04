-- User policy: core does not name Cargo, a repository, or a target directory.
local M = {}
local workflows = {}
function M.register(name, build)
  assert(type(name) == "string" and name ~= "", "workflow name required")
  assert(type(build) == "function", "workflow builder required")
  assert(not workflows[name], "workflow already registered")
  workflows[name] = build
end
function M.submit(name, operation_id, source, params)
  local build = assert(workflows[name], "unknown selfdev workflow: " .. name)
  local stages = build(params or {})
  assert(type(stages) == "table" and #stages > 0, "workflow must declare stages")
  return rb.development.submit({operation_id=operation_id, workflow=name,
    source=source, params=params or {}, stages=stages})
end
function M.status(id) return rb.development.status(id) end
function M.cancel(id) return rb.development.cancel(id) end
return M
