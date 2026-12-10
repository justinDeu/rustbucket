local function section(report, name)
  for _, s in ipairs(report.sections) do
    if s.name == name then
      return s
    end
  end
end

local function find(items, level, text)
  for _, item in ipairs(items) do
    if item.level == level and item.msg:find(text, 1, true) then
      return item
    end
  end
end

describe("health", function()
  it("runs the core checks and answers the request with text and counts", function()
    local s = rb.test.session()
    local reply = s:request("run", {})
    assert.truthy(reply.text:find("## config", 1, true))
    assert.truthy(reply.text:find("## plugins", 1, true))
    assert.truthy(reply.counts.ok > 0)
    local names = {}
    for _, sec in ipairs(reply.report.sections) do
      names[#names + 1] = sec.name
    end
    assert.same(names[1], "config")
  end)

  it("lists the config files that ran and the ones that failed with their error", function()
    local s = rb.test.session({ init = "error('boom from the user file')" })
    local reply = s:request("run", {})
    local config = section(reply.report, "config")
    assert.truthy(find(config.items, "error", "boom from the user file"))
    assert.truthy(reply.counts.error >= 1)
  end)

  it("reports a plugin that failed to load and why", function()
    local s = rb.test.session({
      plugin_dirs = { "broken" },
      files = {
        ["broken/plugin.json"] = '{"name":"broken","api":">=99"}',
        ["broken/plugin/a.lua"] = "",
      },
    })
    local reply = s:request("run", {})
    local plugins = section(reply.report, "plugins")
    local text = reply.text
    assert.truthy(text:find("broken", 1, true))
    assert.truthy(plugins ~= nil)
  end)

  it("records a call into a namespace of another VM as code in the wrong VM", function()
    local s = rb.test.session({ init = "rb.ui.keymap.set('insert', '<C-x>', 'input.clear')" })
    local reply = s:request("run", {})
    local sec = section(reply.report, "wrong-vm calls (session)")
    assert.truthy(find(sec.items, "warn", "rb.ui.keymap.set"))
  end)

  it("calls a clean config clean", function()
    local s = rb.test.session()
    local sec = section(s:request("run", {}).report, "wrong-vm calls (session)")
    assert.truthy(find(sec.items, "ok", "no call reached"))
  end)

  it("warns about a plugin that declares options and registers no setup", function()
    local s = rb.test.session({
      plugin_dirs = { "tuned" },
      files = {
        ["tuned/plugin.json"] = '{"name":"tuned","config":{"n":{"type":"integer","default":1}}}',
        ["tuned/plugin/a.lua"] = "-- reads nothing",
      },
    })
    local sec = section(s:request("run", {}).report, "plugin options (session)")
    assert.truthy(find(sec.items, "warn", "tuned declares options"))
  end)

  it("is quiet about a plugin that registers its setup", function()
    local s = rb.test.session({
      plugin_dirs = { "tuned" },
      files = {
        ["tuned/plugin.json"] = '{"name":"tuned","config":{"n":{"type":"integer","default":1}}}',
        ["tuned/plugin/a.lua"] = "rb.plugin.setup(function(opts) end)",
      },
    })
    local sec = section(s:request("run", {}).report, "plugin options (session)")
    assert.falsy(find(sec.items, "warn", "tuned"))
    assert.truthy(find(sec.items, "ok", "no enabled plugin") == nil)
  end)

  it("says what the project trust is", function()
    local s = rb.test.session()
    local sec = section(s:request("run", {}).report, "project trust")
    assert.truthy(sec)
    assert.equal(#sec.items >= 1, true)
  end)

  it("shows providers without a credential value", function()
    local s = rb.test.session()
    local reply = s:request("run", {})
    local sec = section(reply.report, "providers")
    assert.truthy(sec)
    assert.falsy(reply.text:find("sk-", 1, true))
  end)

  -- Regression: the detail of a provider with no credential is a JSON null,
  -- and the section failed on it.
  it("names a provider that sends no credential", function()
    local s = rb.test.session({
      init = [[
        rb.providers.add({
          name = "local",
          kind = "openai-compat",
          base_url = "http://127.0.0.1:8080/v1",
          default_model = "m",
          models = { "m" },
        })
      ]],
    })
    local sec = section(s:request("run", {}).report, "providers")
    assert.truthy(find(sec.items, "ok", "local (openai-compat): no credential needed"))
  end)

  it("reports the type stubs as missing when the daemon has not written them", function()
    local s = rb.test.session()
    local sec = section(s:request("run", {}).report, "type stubs")
    assert.truthy(find(sec.items, "warn", "no type stubs"))
  end)

  it("takes a JSON null as no name", function()
    local s = rb.test.session()
    local reply = s:request("run", { name = rb.json.null })
    assert.equal(reply.report.sections[1].name, "config")
  end)

  it("limits a run to one source", function()
    local s = rb.test.session()
    local reply = s:request("run", { name = "format" })
    assert.equal(#reply.report.sections, 1)
    assert.equal(reply.report.sections[1].name, "format")
    local only_core = s:request("run", { name = "core" })
    assert.equal(only_core.report.sections[1].name, "config")
  end)

  it("runs the health module of a runtime component and of a plugin", function()
    local s = rb.test.session({
      init = "rb.opt.format.formatters_by_ft = { rust = { 'nosuchfmt' } }",
    })
    local reply = s:request("run", { name = "format" })
    assert.truthy(reply.text:find("nosuchfmt", 1, true))
  end)

  it("warns when a configured formatter's program is not installed", function()
    local s = rb.test.session({
      init = [[rb.opt.format.formatters_by_ft = { rust = { "ghost" } }
               rb.opt.format.formatters.ghost = { command = "definitely-not-installed-xyz" }]],
    })
    local format = section(s:request("run", { name = "format" }).report, "format")
    assert.truthy(find(format.items, "warn", "definitely-not-installed-xyz is not on PATH"))
  end)

  it("gives a plugin's check only the plugin's own capabilities", function()
    local s = rb.test.session({
      plugin_dirs = { "nosy" },
      files = {
        ["nosy/plugin.json"] = '{"name":"nosy"}',
        ["nosy/plugin/a.lua"] = "",
        ["nosy/lua/nosy/health.lua"] = "return { check = function(h) h.start('nosy'); h.ok('before'); rb.process.which('git') end }",
      },
    })
    local reply = s:request("run", { name = "nosy" })
    assert.truthy(reply.text:find("OK before", 1, true))
    assert.truthy(reply.text:find("the health check failed", 1, true))
    assert.equal(#reply.report.sections, 1)
    assert.truthy(reply.counts.error >= 1)
  end)

  it("keeps going when one check raises", function()
    local s = rb.test.session({
      plugin_dirs = { "bad" },
      files = {
        ["bad/plugin.json"] = '{"name":"bad"}',
        ["bad/plugin/a.lua"] = "",
        ["bad/lua/bad/health.lua"] = "return { check = function(h) error('check blew up') end }",
      },
    })
    local reply = s:request("run", {})
    assert.truthy(reply.text:find("check blew up", 1, true))
    assert.truthy(reply.text:find("## config", 1, true))
  end)

  it("counts an error so the command line can exit non-zero", function()
    local s = rb.test.session({ init = "error('x')" })
    assert.truthy(s:request("run", {}).counts.error >= 1)
  end)
end)
