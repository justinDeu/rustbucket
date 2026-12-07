-- rb.permissions.allow, ask and deny: rules written in config that hold in
-- every mode, and what /permissions asks this component for.

local DENY_PUSH = [[rb.permissions.deny({
  tool = "shell",
  command = { program = "git", args = { "push" }, allow_extra_args = true },
  reason = "no pushes from here",
})]]

local function row_of(view, source)
  for _, row in ipairs(view.rules) do
    if row.source == source then
      return row
    end
  end
end

describe("a rule the config wrote", function()
  it("denies in dangerous mode too, with its reason", function()
    rb.test.process.fake("git", function() return {} end)
    local s = rb.test.session({ mode = "dangerous", init = DENY_PUSH })
    local result = s:turn("push it", {
      { { tool = "shell", input = { command = "git push origin main" } } },
      { { text = "done" } },
    })
    assert.equal(result.tool_results[1].is_error, true)
    assert.matches(result.tool_results[1].output, "no pushes from here")
  end)

  it("from a trusted project, allows what regular mode asks about", function()
    local ran = 0
    rb.test.process.fake("make", function()
      ran = ran + 1
      return {}
    end)
    local s = rb.test.session({
      mode = "regular",
      files = {
        [".rustbucket/init.lua"] = [[rb.permissions.allow({ tool = "shell", command = { program = "make", allow_extra_args = true } })]],
      },
    })
    local result = s:turn("build", {
      { { tool = "shell", input = { command = "make all" } } },
      { { text = "done" } },
    }, { approve = "none" })
    assert.equal(result.stop_reason, "end_turn", "nothing asked")
    assert.equal(ran, 1)
  end)
end)

describe("the rules /permissions lists", function()
  it("name the file and line of a config rule and its Lua", function()
    local s = rb.test.session({ init = DENY_PUSH })
    local view = s:request("rules")
    assert.equal(view.mode, "regular")
    assert.equal(view.default, "ask")
    local row = row_of(view, "user")
    assert.truthy(row, "the user's rule is listed")
    assert.equal(row.effect, "deny")
    assert.matches(row.origin, "init%.lua:%d+")
    assert.equal(row.prunable, false)
    assert.matches(row.lua, '^rb%.permissions%.deny%(')
    assert.truthy(row_of(view, "mode"), "the mode's rules are listed too")
  end)

  it("prune only card answers", function()
    local s = rb.test.session({ init = DENY_PUSH })
    local view = s:request("rules")
    assert.equal(s:request("prune", { id = row_of(view, "user").id }).pruned, false)
    assert.errors(function()
      s:request("prune", {})
    end, "prune takes")
  end)
end)
