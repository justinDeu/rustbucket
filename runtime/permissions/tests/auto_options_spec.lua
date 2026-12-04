-- rb.opt.permissions.modes.auto.allow and .decide, the read deny list inside
-- the workspace, and the tier-0 write rules. Nobody approves anything here
-- (`approve = "none"`), so a call that still asks ends denied.

local function opts(body)
  return "rb.opt.permissions = { modes = { auto = { " .. body .. " } } }"
end

local function shell(s, command)
  return s:turn("run " .. command, {
    { { tool = "shell", input = { command = command } } },
    { { text = "done" } },
  }, { approve = "none" })
end

local function fake_touch()
  local ran = {}
  rb.test.process.fake("touch", function(spec)
    ran[spec.command] = true
    return { code = 0, stdout = "" }
  end)
  return ran
end

describe("auto allow", function()
  it("keeps the dev shell out of the mode's rules by default and adds it on request", function()
    local default = rb.test.session({ mode = "auto" })
    local rules = default:eval("return rb.permissions.get_mode('auto'):clone().rules")
    for _, id in ipairs(rules) do
      assert.falsy(id == "rule.auto-allow-dev-shell")
    end
    local on = rb.test.session({ mode = "auto", init = opts("allow = { dev_shell = true }") })
    local found = false
    for _, id in ipairs(on:eval("return rb.permissions.get_mode('auto'):clone().rules")) do
      found = found or id == "rule.auto-allow-dev-shell"
    end
    assert.truthy(found)
  end)

  it("drops a class's rules when it is false", function()
    local s = rb.test.session({
      mode = "auto",
      init = opts("allow = { workspace_write = false, read_anywhere = false, read_only_shell = false }"),
    })
    for _, id in ipairs(s:eval("return rb.permissions.get_mode('auto'):clone().rules")) do
      assert.falsy(id == "rule.auto-allow-write-file")
      assert.falsy(id == "rule.auto-allow-edit-file")
      assert.falsy(id == "rule.auto-allow-read-anywhere")
      assert.falsy(id == "rule.allow-read-only-shell")
    end
  end)
end)

describe("auto decide", function()
  local DECIDE = opts([[decide = function(req)
    if req.tool == "shell" and req.command:match("^touch allow") then return "allow" end
    if req.tool == "shell" and req.command:match("^touch deny") then return "deny" end
    if req.tool == "shell" and req.command:match("^touch ask") then return "ask" end
    if req.tool == "shell" and req.command:match("^touch boom") then error("boom") end
  end]])

  it("allows, denies and asks a call no rule settled", function()
    local ran = fake_touch()
    local s = rb.test.session({ mode = "auto", init = DECIDE })
    assert.equal(shell(s, "touch allow").stop_reason, "end_turn")
    assert.truthy(ran["touch allow"])
    local denied = shell(s, "touch deny")
    assert.equal(denied.tool_results[1].is_error, true)
    assert.falsy(ran["touch deny"])
    local asked = shell(s, "touch ask")
    assert.equal(asked.stop_reason, "denied", "the card was shown and nobody approved")
    assert.falsy(ran["touch ask"])
  end)

  it("fails closed to a card when the function raises", function()
    local ran = fake_touch()
    local s = rb.test.session({ mode = "auto", init = DECIDE })
    local result = shell(s, "touch boom")
    assert.equal(result.stop_reason, "denied")
    assert.falsy(ran["touch boom"])
  end)

  it("does not run for a call a rule settled", function()
    local s = rb.test.session({
      mode = "auto",
      init = opts([[decide = function(req) return "deny" end]]),
      files = { ["a.txt"] = "x" },
    })
    local result = s:turn("read", {
      { { tool = "read_file", input = { path = "a.txt" } } },
      { { text = "done" } },
    }, { approve = "none" })
    assert.equal(result.stop_reason, "end_turn")
  end)
end)

describe("auto tier 0 writes", function()
  it("reviews a plugin tool that declares category write", function()
    local s = rb.test.session({
      mode = "auto",
      init = [[
        rb.tools.register({
          name = "note_add",
          description = "Add a note.",
          input_schema = { type = "object", properties = {}, additionalProperties = false },
          permission = { category = "write" },
          run = function() return "ok" end,
        })
      ]],
    })
    local result = s:turn("note", {
      { { tool = "note_add", input = {} } },
      { { text = "done" } },
    }, { approve = "none" })
    assert.equal(result.stop_reason, "denied", "not auto-allowed: the reviewer or the owner decides")
  end)

  it("still allows write_file inside the workspace", function()
    local s = rb.test.session({ mode = "auto" })
    local result = s:turn("write", {
      { { tool = "write_file", input = { path = "new.txt", content = "hi" } } },
      { { text = "done" } },
    }, { approve = "none" })
    assert.equal(result.stop_reason, "end_turn")
  end)
end)

describe("the read deny list", function()
  it("asks for a denied file inside the workspace in auto", function()
    local s = rb.test.session({ mode = "auto", files = { [".env"] = "KEY=1\n", ["ok.txt"] = "x" } })
    local denied = s:turn("read env", {
      { { tool = "read_file", input = { path = ".env" } } },
      { { text = "done" } },
    }, { approve = "none" })
    assert.equal(denied.stop_reason, "denied")
    local fine = s:turn("read ok", {
      { { tool = "read_file", input = { path = "ok.txt" } } },
      { { text = "done" } },
    }, { approve = "none" })
    assert.equal(fine.stop_reason, "end_turn")
  end)
end)
