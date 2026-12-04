describe("selfdev opt-in workflow policy", function()
  it("does not advertise development tools to the model by default", function()
    local s = rb.test.session()
    for _, tool in ipairs(s:tools()) do
      assert.equal(tool.name:match("^development_"), nil)
    end
  end)

  it("requires an explicitly registered workflow and refuses duplicate registration", function()
    local s = rb.test.session({ opts = { selfdev = { enabled = true } } })
    local result = s:eval([[
      local dev = rb.selfdev
      assert(dev == require("rb.selfdev"))
      local unknown = pcall(dev.submit, "missing", "id", {})
      local invalid = pcall(dev.register, "invalid", {})
      dev.register("fixture", function(p) return p.stages end)
      local duplicate = pcall(dev.register, "fixture", function() return {} end)
      return {unknown=unknown, invalid=invalid, duplicate=duplicate}
    ]])
    assert.same(result, {unknown=false, invalid=false, duplicate=false})
  end)
end)
