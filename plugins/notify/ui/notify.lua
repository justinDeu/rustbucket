rb.plugin.setup(function(opts)
  if opts.terminal == "off" then return end

  if opts.on_turn_end then
    -- TurnReady follows the whole turn, including all its tool calls.
    -- It also follows a cancellation initiated by the user.
    local cancelled
    rb.ui.on("server.event", function(event)
      local session = event.payload.session_id
      if event.type == "TurnCancelled" then
        cancelled = session
      else
        if cancelled ~= session then rb.ui.desktop_notify("Turn finished") end
        cancelled = nil
      end
    end, { types = { "TurnCancelled", "TurnReady" } })
  end

  if opts.on_input then
    rb.ui.on("approval.requested", function(event)
      if #event.items > 0 then rb.ui.desktop_notify("Approval needed") end
    end)
    rb.ui.on("server.event", function()
      rb.ui.desktop_notify("Question waiting")
    end, { types = { "Question" } })
  end
end)
