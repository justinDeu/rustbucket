
local function ui(opts)
  opts = opts or {}
  return rb.test.ui(opts)
end

local function screen(u)
  return table.concat(u:text(), "\n")
end

local REPORT = {
  report = {
    sections = {
      {
        name = "config",
        source = "core",
        items = {
          { level = "ok", msg = "ran init.lua", advice = {} },
          { level = "error", msg = "init.lua:3: boom", advice = { "Fix the line." } },
        },
      },
      { name = "plugins", source = "core", items = { { level = "ok", msg = "git 1.0.0 (bundled)", advice = {} } } },
      {
        name = "providers",
        source = "core",
        items = { { level = "warn", msg = "zai-coding (api key): no credential", advice = {} } },
      },
      { name = "type stubs", source = "core", items = { { level = "ok", msg = "12 stub files", advice = {} } } },
      { name = "format", source = "format", items = { { level = "info", msg = "no formatter is configured", advice = {} } } },
    },
  },
  plugins = {},
}

local function opened(opts)
  local u = ui(opts or { size = { width = 120, height = 40 } })
  u:command("/health")
  u:reply(1, REPORT)
  u:frame()
  return u
end

describe("the /health view", function()
  it("asks the session for a run and opens the report on the Overview tab", function()
    local u = ui({ size = { width = 120, height = 40 } })
    u:command("/health")
    local sent = u:sent()
    assert.equal(#sent, 1)
    assert.equal(sent[1].PluginRequest.plugin, "health")
    assert.equal(sent[1].PluginRequest.method, "run")
    u:reply(1, REPORT)
    local text = screen(u)
    assert.truthy(text:find("health", 1, true))
    for _, label in ipairs({ "Overview", "Config", "Plugins", "Providers", "UI", "Types" }) do
      assert.truthy(text:find(label, 1, true), label)
    end
    assert.truthy(text:find("1 error", 1, true))
    assert.truthy(text:find("1 warning", 1, true))
    assert.truthy(text:find("Problems", 1, true))
    assert.truthy(text:find("config  init.lua:3: boom", 1, true))
    assert.truthy(text:find("Fix the line.", 1, true))
    assert.truthy(text:find("providers  zai-coding", 1, true))
  end)

  it("puts problems first and counts them on the tab", function()
    local u = opened()
    local text = screen(u)
    -- The Overview carries every problem; Config and Providers one each.
    assert.truthy(text:find("Overview  2", 1, true), text)
    assert.truthy(text:find("Config  1", 1, true), text)
    assert.truthy(text:find("Providers  1", 1, true), text)
    assert.falsy(text:find("Types  %d"), text)
    u:press("<Tab>")
    text = screen(u)
    local err = text:find("init.lua:3: boom", 1, true)
    local ok = text:find("ran init.lua", 1, true)
    assert.truthy(err and ok and err < ok, text)
  end)

  it("files a plugin's own check under Plugins", function()
    local u = opened()
    u:press("3")
    local text = screen(u)
    assert.truthy(text:find("no formatter is configured", 1, true), text)
    assert.truthy(text:find("git 1.0.0", 1, true), text)
  end)

  it("folds the UI diagnostics into the UI tab", function()
    local u = ui({
      size = { width = 120, height = 40 },
      files = { ["init.lua"] = 'rb.ui.statusline.insert("default", "left", "no_such_segment", {})' },
    })
    u:command("/health")
    u:reply(1, REPORT)
    u:press("5")
    local text = screen(u)
    assert.truthy(text:find("UI diagnostics", 1, true), text)
    assert.truthy(text:find("no segment named 'no_such_segment' is registered", 1, true), text)
    assert.truthy(text:find("wrong-vm calls (ui)", 1, true), text)
  end)

  it("passes the name to the session and shows it in the title", function()
    local u = ui({ size = { width = 120, height = 40 } })
    u:command("/health format")
    assert.equal(u:sent()[1].PluginRequest.params.name, "format")
    u:reply(1, REPORT)
    assert.truthy(screen(u):find("health · format", 1, true))
  end)

  it("scrolls a long tab and closes", function()
    local u = ui({ size = { width = 100, height = 16 } })
    u:command("/health")
    local items = {}
    for i = 1, 40 do
      items[i] = { level = "info", msg = "line " .. i, advice = {} }
    end
    u:reply(1, { report = { sections = { { name = "config", source = "core", items = items } } }, plugins = {} })
    u:press("2")
    assert.truthy(screen(u):find("line 1", 1, true))
    assert.falsy(screen(u):find("line 40", 1, true))
    u:press("G")
    assert.truthy(screen(u):find("line 40", 1, true))
    u:press("q")
    assert.falsy(screen(u):find("line 40", 1, true))
  end)

  it("reruns the checks into the same window with r", function()
    local u = opened()
    u:press("r")
    assert.equal(#u:sent(), 2)
    u:reply(2, { report = { sections = { { name = "config", source = "core", items = {
      { level = "ok", msg = "all fixed", advice = {} },
    } } } }, plugins = {} })
    local text = screen(u)
    assert.truthy(text:find("No problems found", 1, true), text)
    assert.equal(u:eval("return #rb.ui.win.list()"), 1)
  end)

  it("answers to /doctor too", function()
    local u = ui()
    u:command("/doctor")
    assert.equal(u:sent()[1].PluginRequest.method, "run")
  end)

  it("shows a failure to reach the session as a notice", function()
    local u = ui()
    u:command("/health")
    u:reply(1, nil, "the daemon could not be reached")
    assert.truthy(screen(u):find("could not be reached", 1, true))
  end)
end)

describe("/ui-diagnostics", function()
  it("is gone: the UI tab of /health has what it listed", function()
    local u = ui()
    local names = {}
    for _, command in ipairs(u:eval("return rb.ui.command.list()")) do
      names[command.name] = true
    end
    assert.equal(names["ui-diagnostics"], nil)
    assert.equal(names["health"], true)
  end)
end)

describe("the health views in help", function()
  it("list /health and /status under Config & health", function()
    local u = ui()
    local groups = {}
    for _, command in ipairs(u:eval("return rb.ui.command.list()")) do
      groups[command.name] = command.group
    end
    assert.equal(groups.health, "Config & health")
    assert.equal(groups.status, "Config & health")
  end)
end)
