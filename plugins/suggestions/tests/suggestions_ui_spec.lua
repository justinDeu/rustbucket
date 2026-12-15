local function finish(u)
  u:receive("AssistantMessageStart")
  u:receive({ AssistantMessageFinished = { message = {
    id = "answer", role = "Assistant", created_at = 1,
    content = { { type = "text", text = "I found one flaky test." } },
  } } })
  u:receive({ TurnReady = { session_id = "s-1" } })
end

describe("optional prompt suggestions", function()
  it("inserts a visible hint on Tab and leaves Enter to the user", function()
    local u = rb.test.ui()
    finish(u)
    local n = #u:sent()
    assert.equal("suggestions", u:sent()[n].PluginRequest.plugin)
    u:reply(n, { text = "Which test failed?" })
    assert.matches(table.concat(u:text(), "\n"), "Which test failed")
    assert.equal("", u:eval("return rb.ui.input.get().text"))
    u:press("<Tab>")
    assert.equal("Which test failed?", u:eval("return rb.ui.input.get().text"))
    assert.equal(n, #u:sent())
  end)

  it("ignores a late reply after typing begins", function()
    local u = rb.test.ui()
    finish(u)
    local n = #u:sent()
    u:press("x")
    u:reply(n, { text = "Which test failed?" })
    u:press("<Tab>")
    assert.equal("x", u:eval("return rb.ui.input.get().text"))
  end)

  it("does not make a request with a draft", function()
    local u = rb.test.ui()
    u:press("x")
    finish(u)
    for _, entry in ipairs(u:sent()) do
      assert.falsy(entry.PluginRequest and entry.PluginRequest.plugin == "suggestions")
    end
  end)
end)
