-- The session half of the health component. The UI's `/health` and the
-- command line's `rustbucket health` ask for a run here, because the facts live in
-- the session's VM: its config files, its plugins, its modules.
local health = require("rb.health")

rb.rpc.register("run", function(params)
  -- A JSON null reaches Lua as rb.json.null, not as nil.
  local name = type(params) == "table" and type(params.name) == "string" and params.name or nil
  local rep = health.run(name)
  local counts = health.report.counts(rep)
  local plugins = {}
  for _, plugin in ipairs(rb.diag.facts().plugins or {}) do
    plugins[#plugins + 1] = {
      name = plugin.name,
      enabled = plugin.enabled,
      declares_config = plugin.declares_config,
      halves = plugin.halves,
    }
  end
  return {
    report = rep,
    counts = counts,
    text = health.format_text(rep),
    -- What the UI needs to check its own half.
    plugins = plugins,
  }
end)
