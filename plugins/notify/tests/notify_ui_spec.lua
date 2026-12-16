local function listening()
  local u = rb.test.ui()
  u:eval([[
    alerts = {}
    rb.ui.desktop_notify = function(text) alerts[#alerts + 1] = text end
  ]])
  return u
end

describe("terminal notifications", function()
  it("notifies once when ready, skipping cancelled turns", function()
    local u = listening()
    u:receive({ TurnCancelled = { session_id = "s-1" } })
    u:receive({ TurnReady = { session_id = "s-1" } })
    u:receive("AssistantMessageStart")
    assert.same({}, u:eval("return alerts"))
    u:receive({ TurnReady = { session_id = "s-1" } })
    assert.same({ "Turn finished" }, u:eval("return alerts"))
  end)

  it("asks for attention without sending private details to the terminal", function()
    local u = listening()
    u:receive({ BatchApprovalRequested = { session_id = "s-1", held_allow = {}, items = { {
      approval_id = "a1", tool_name = "shell", args = { command = "echo private" },
      reason = "Review this action", mode = "regular", matched_rules = {},
    } } } })
    u:receive({ Question = { question = {
      id = "q1", session_id = "s-1", kind = "trust", title = "Trust this workspace?",
      body = "Private path", default = "skip",
      options = { { id = "trust", label = "Trust" }, { id = "skip", label = "Skip" } },
    } } })
    assert.same({ "Approval needed", "Question waiting" }, u:eval("return alerts"))
  end)
end)
