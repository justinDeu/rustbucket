-- The component loads only with rb.opt.selfdev.enabled = true.
local dev = require("rb.selfdev")
rb.rpc.register("submit", function(p)
  return dev.submit(p.workflow, p.operation_id, p.source, p.params)
end)
rb.rpc.register("status", function(p) return dev.status(p.operation_id) end)
rb.rpc.register("cancel", function(p) return dev.cancel(p.operation_id) end)
