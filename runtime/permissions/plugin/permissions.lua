-- The default permission policy. Rules come first, since the modes list them
-- by id, then the classifiers the rules read tags from.
require("rb.permissions.read_only_shell")
require("rb.permissions.dev_shell")
require("rb.permissions.rules")
require("rb.permissions.modes")

-- What /permissions shows (runtime/ui's rb.ui.permissions), asked by the UI
-- half: every rule in effect with its source, and pruning a card answer.
rb.rpc.register("rules", function()
  return rb.permissions.effective()
end)
rb.rpc.register("prune", function(params)
  if type(params) ~= "table" or type(params.id) ~= "string" then
    error("prune takes { id = <rule id> }")
  end
  return { pruned = rb.permissions.prune(params.id) }
end)
