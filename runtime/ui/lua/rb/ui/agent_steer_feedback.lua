-- What the user hears about a steer. The host sends it quietly: an accepted
-- or delivered steer says nothing here, and one that never reached the child
-- (it ended first) is a short notice.
rb.ui.on("server.event", function(ctx)
  local receipt = ctx.payload or {}
  if receipt.status ~= "cancelled" then return end
  local who = receipt.child_id
  for _, run in ipairs(rb.ui.agent.list()) do
    if run.id == receipt.child_id and run.alias and run.alias ~= "" then
      who = run.alias
    end
  end
  rb.ui.notify({
    text = "Not delivered to " .. tostring(who) .. ": the agent ended first",
    level = "warn",
  })
end, { types = { "ChildSteerReceipt" } })
