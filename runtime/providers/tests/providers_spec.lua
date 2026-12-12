-- The built-in provider catalog: declared, not registered. A catalog entry
-- is known to the session but unusable until the user registers it.

local CATALOG = { "anthropic", "openai-chatgpt", "openai-platform", "synthetic", "zai", "zai-coding" }

describe("the catalog", function()
  it("holds the built-in entries in a session", function()
    local s = rb.test.session()
    for _, name in ipairs(CATALOG) do
      local entry = s:eval("return rb.providers.get('" .. name .. "')")
      assert.truthy(entry, name .. " is in the catalog")
      assert.equal(entry.name, name)
      assert.truthy(entry.kind, name .. " has a kind")
    end
  end)

  it("lists exactly those entries", function()
    local s = rb.test.session()
    local names = s:eval([[
      local out = {}
      for _, name in ipairs(rb.providers.list()) do out[#out + 1] = name end
      table.sort(out)
      return out
    ]])
    assert.same(names, CATALOG)
  end)

  it("registers none of them until the user says so", function()
    local s = rb.test.session()
    -- The session's own init.lua registers `anthropic` and nothing else.
    local registered = s:eval([[
      local out = {}
      for _, name in ipairs(rb.providers.list()) do
        if rb.providers.get(name).registered then out[#out + 1] = name end
      end
      return out
    ]])
    assert.same(registered, { "anthropic" })
  end)

  it("is the table the module hands back, so a plugin can read it", function()
    local s = rb.test.session()
    local n = s:eval([[
      local count = 0
      for _ in pairs(require("rb.providers").catalog) do count = count + 1 end
      return count
    ]])
    assert.equal(n, #CATALOG)
  end)

  it("lets the user register one from init.lua", function()
    local s = rb.test.session({
      files = { [".rustbucket/init.lua"] = 'rb.providers.register("zai")' },
    })
    assert.equal(s:eval("return rb.providers.get('zai').registered"), true)
  end)
end)

-- The daemon's own VM declares the same catalog, from the service half.
describe("the daemon VM", function()
  it("holds the same entries", function()
    local s = rb.test.session()
    local names = s:daemon_eval([[
      local out = {}
      for _, name in ipairs(rb.providers.list()) do out[#out + 1] = name end
      table.sort(out)
      return out
    ]])
    assert.same(names, CATALOG)
  end)

  it("registers what the user's init.lua registers, and no more", function()
    local s = rb.test.session()
    -- The test engine's init.lua registers `anthropic`.
    local registered = s:daemon_eval([[
      local out = {}
      for _, name in ipairs(rb.providers.list()) do
        if rb.providers.get(name).registered then out[#out + 1] = name end
      end
      return out
    ]])
    assert.same(registered, { "anthropic" })
  end)
end)
