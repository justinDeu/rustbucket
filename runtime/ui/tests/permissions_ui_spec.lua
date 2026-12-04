-- /permissions: the rules in effect, with their sources and marks, and the
-- two actions, print Lua and prune.

local function joined(rows)
  return table.concat(rows, "\n")
end

local function request_of(u, index)
  local sent = u:sent()
  local entry = sent[index or #sent]
  return entry and entry.PluginRequest
end

local VIEW = {
  mode = "regular",
  default = "ask",
  rules = {
    {
      id = "config.user.1", effect = "deny", source = "user", origin = "/home/me/.config/rustbucket/init.lua:3",
      summary = "tool=shell command=git push …", prunable = false,
      lua = 'rb.permissions.deny({ tool = "shell", command = { program = "git", args = { "push" }, allow_extra_args = true } })',
    },
    {
      id = "project-allow-1", effect = "allow", source = "state", origin = "state (project)",
      summary = 'tool=shell command="git push origin"', prunable = true, shadowed_by = "config.user.1",
      lua = 'rb.permissions.allow({ tool = "shell", command = { raw = "git push origin" } })',
    },
  },
}

describe("/permissions", function()
  it("asks the permissions component for the session's rules", function()
    local u = rb.test.ui()
    u:command("/permissions")
    local asked = request_of(u)
    assert.truthy(asked, "a PluginRequest went out")
    assert.equal(asked.plugin, "permissions")
    assert.equal(asked.method, "rules")
  end)

  it("answers /allows the same way", function()
    local u = rb.test.ui()
    u:command("/allows")
    assert.equal(request_of(u).method, "rules")
  end)

  it("lists each rule with where it came from and what beats it", function()
    local u = rb.test.ui({ size = { width = 160, height = 30 } })
    u:command("/permissions")
    u:reply(#u:sent(), VIEW)
    local screen = joined(u:text())
    assert.matches(screen, "mode regular, default ask")
    assert.matches(screen, "init%.lua:3")
    assert.matches(screen, "shadowed by")
    u:press("<Down>")
    screen = joined(u:text())
    assert.matches(screen, "from: state %(project%)")
    assert.matches(screen, "shadowed: config%.user%.1 beats it")
  end)

  it("prints the Lua line of a rule and writes nothing", function()
    local u = rb.test.ui({ size = { width = 200, height = 30 } })
    u:command("/permissions")
    u:reply(#u:sent(), VIEW)
    local before = #u:sent()
    u:press("<Enter>")
    u:press("<Enter>")
    local screen = joined(u:text())
    assert.matches(screen, "Paste into init%.lua")
    assert.truthy(screen:find('rb.permissions.deny({ tool = "shell"', 1, true), screen)
    assert.equal(#u:sent(), before, "printing sends nothing")
  end)

  it("prunes a card answer and asks again for the list", function()
    local u = rb.test.ui({ size = { width = 160, height = 30 } })
    u:command("/permissions")
    u:reply(#u:sent(), VIEW)
    u:press("<Down>")
    u:press("<Enter>")
    u:press("<Down>")
    u:press("<Enter>")
    local asked = request_of(u)
    assert.equal(asked.method, "prune")
    assert.same(asked.params, { id = "project-allow-1" })
    u:reply(#u:sent(), { pruned = true })
    assert.equal(request_of(u).method, "rules", "the list is asked for again")
  end)

  it("offers no prune for a rule written in Lua", function()
    local u = rb.test.ui({ size = { width = 160, height = 30 } })
    u:command("/permissions")
    u:reply(#u:sent(), VIEW)
    u:press("<Enter>")
    local screen = joined(u:text())
    assert.matches(screen, "Print Lua")
    assert.falsy(screen:find("Prune", 1, true), screen)
  end)
end)
