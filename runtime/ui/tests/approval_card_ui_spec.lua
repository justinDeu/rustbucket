local function ask(u)
  u:receive({ BatchApprovalRequested = { session_id = "s-1", held_allow = {}, items = { {
    approval_id = "call-1", tool_name = "shell", args = { command = "echo CARD" },
    reason = "Review this action", mode = "regular", matched_rules = { "ask-shell" } } } } })
end
local function text(u) return table.concat(u:text(), "\n") end

describe("native approval card", function()
  it("draws the command and sends nothing until a key", function()
    local u = rb.test.ui({ size = { width = 80, height = 24 } })
    ask(u)
    assert.matches(text(u), "run shell")
    assert.matches(text(u), "echo CARD")
    assert.equal(#u:sent(), 0)
  end)

  it("takes labels from rb.opt.ui.approval", function()
    local u = rb.test.ui({ size = { width = 100, height = 24 }, files = {
      ["init.lua"] = 'rb.opt.ui.approval = { labels = { once = "Once-only" } }',
    } })
    ask(u)
    assert.matches(text(u), "Once%-only")
  end)

  it("view() shows the card and answer() approves the pending call", function()
    local u = rb.test.ui({ size = { width = 80, height = 24 } })
    ask(u)
    local ok = u:eval([[
      local v = rb.ui.approval.view()
      assert(v ~= nil and v.v == 1, "a card waits")
      assert(v.id == "call-1" and v.session_id == "s-1")
      assert(v.tool == "shell" and v.verb == "run" and v.target == "shell")
      assert(v.args.command == "echo CARD")
      assert(v.grant ~= nil and v.grant.words == "shell",
        "no grant data: the tool is the words")
      return rb.ui.approval.answer(v.id, { kind = "once" })
    ]])
    assert.truthy(ok, "the answer was taken")
    local sent = u:sent()
    local response = sent[#sent].BatchApprovalResponse
    assert.truthy(response, "the answer went out as one response")
    assert.equal(response.session_id, "s-1")
    assert.truthy(response.decisions["call-1"].approved)
    assert.equal(response.decisions["call-1"].scope, "once")
    assert.equal(nil, u:eval("return rb.ui.approval.view()"), "the batch drained")
  end)
end)
