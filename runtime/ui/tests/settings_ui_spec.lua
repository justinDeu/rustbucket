-- `/settings`: the window of the values the UI saves, each with where it
-- comes from, and the requests its keys send.

local function ui()
  return rb.test.ui({ size = { width = 120, height = 36 } })
end

local function sent(u, name)
  local out = {}
  for _, request in ipairs(u:sent()) do
    if request[name] then out[#out + 1] = request[name] end
  end
  return out
end

-- The daemon's answer, with init.lua at `dir` setting the theme and
-- settings.json overriding it.
local function answer(dir, extra)
  local fields = {
    { path = "permissions.default_mode", value = "auto", sources = rb.json.array({}), choices = {
      { value = "plan", label = "Plan" },
      { value = "regular", label = "Regular" },
      { value = "auto", label = "Auto" },
    } },
    { path = "permissions.modes.auto.reviewer.model", sources = rb.json.array({}) },
    { path = "permissions.modes.auto.reviewer.provider", sources = rb.json.array({}) },
    { path = "permissions.modes.auto.reviewer.effort", value = "low", sources = rb.json.array({}), choices = {
      { value = "off", label = "off" }, { value = "low", label = "low" }, { value = "high", label = "high" },
    } },
    { path = "themes.default", value = "nord", saved = "nord", sources = {
      { layer = "user", source = "user:" .. dir .. "/init.lua:14", value = "dusk" },
      { layer = "user", source = "settings.json", value = "nord" },
    } },
  }
  for _, field in ipairs(extra or {}) do
    for at, old in ipairs(fields) do
      if old.path == field.path then fields[at] = field end
    end
  end
  return { Settings = { session_id = "s-1", file = dir .. "/settings.json", fields = fields } }
end

local function opened()
  local u = ui()
  u:command("/settings")
  local dir = u:eval("return rb.ui.config_dir()")
  u:receive(answer(dir))
  return u, dir
end

local function screen(u)
  return table.concat(u:text(), "\n")
end

-- The row that names `label`.
local function row(u, label)
  for _, line in ipairs(u:text()) do
    if line:find(label, 1, true) then return line end
  end
  error("no row names " .. label .. "\n" .. screen(u))
end

describe("/settings", function()
  it("asks the daemon for every path its sections show", function()
    local u = ui()
    u:command("/settings")
    local asked = sent(u, "GetSettings")
    assert.equal(1, #asked)
    assert.equal("s-1", asked[1].session_id)
    local paths = table.concat(asked[1].paths, " ")
    for _, path in ipairs({
      "permissions.default_mode", "permissions.modes.auto.reviewer.model",
      "permissions.modes.auto.reviewer.provider", "permissions.modes.auto.reviewer.effort",
      "themes.default", "models.reasoning_effort", "models.delegation", "models.cross_provider",
      "models.child", "models.aliases", "models.agents",
    }) do
      assert.matches(paths, path, 1, true)
    end
    assert.matches(screen(u), "Settings", 1, true)
  end)

  it("shows each value with where it comes from and what it hides", function()
    local u = opened()
    assert.matches(row(u, "Default mode"), "Auto%s+· default")
    assert.matches(row(u, "Model "), "—%s+· not set")
    assert.matches(row(u, "Effort"), "low%s+· default")
    assert.matches(row(u, "Theme"), "nord%s+· settings.json %(overrides init.lua:14: dusk%)")
    assert.matches(screen(u), "✗ Auto is off until a reviewer model is named", 1, true)
    assert.matches(screen(u), "Saved in", 1, true)
    -- Sections stand apart.
    local text = screen(u)
    assert.truthy(text:find("Permissions", 1, true) < text:find("Auto review", 1, true))
    assert.truthy(text:find("Auto review", 1, true) < text:find("Appearance", 1, true))
  end)

  it("uses the available columns for model and theme on a narrow screen", function()
    local u = rb.test.ui({ size = { width = 72, height = 26 } })
    u:command("/settings")
    local dir = u:eval("return rb.ui.config_dir()")
    u:receive(answer(dir, {
      { path = "themes.default", value = "rustbucket", sources = rb.json.array({}) },
      { path = "permissions.modes.auto.reviewer.provider", value = "harness", sources = rb.json.array({}) },
      { path = "permissions.modes.auto.reviewer.model", value = "fake-review", sources = {
        { layer = "user", source = "user:" .. dir .. "/init.lua:14", value = "fake-review" },
      } },
    }))
    assert.matches(row(u, "Model "), "harness / fake%-review%s+· init.lua:14")
    assert.matches(row(u, "Theme"), "rustbucket%s+· default")
  end)

  it("names init.lua alone when only it sets a value, and the project's file", function()
    local u = ui()
    u:command("/settings")
    local dir = u:eval("return rb.ui.config_dir()")
    u:receive(answer(dir, {
      { path = "themes.default", value = "dusk", sources = {
        { layer = "user", source = "user:" .. dir .. "/init.lua:14", value = "dusk" },
      } },
      { path = "permissions.default_mode", value = "plan", sources = {
        { layer = "project", source = "project:/w/app/.rustbucket/init.lua:3", value = "plan" },
      }, choices = { { value = "plan", label = "Plan" } } },
    }))
    assert.matches(row(u, "Theme"), "dusk%s+· init.lua:14")
    assert.matches(row(u, "Default mode"), "Plan%s+· .rustbucket/init.lua:3 %(project%)")
  end)

  it("saves a choice, and x drops what settings.json holds", function()
    local u = opened()
    -- Down to Effort: Default mode, then Model, then Effort.
    u:press("j")
    u:press("j")
    u:press("<Enter>")
    assert.matches(screen(u), "high", 1, true)
    u:press("3")
    local saves = sent(u, "SetSettings")
    assert.equal(1, #saves, screen(u))
    assert.equal("permissions.modes.auto.reviewer.effort", saves[1].changes[1].path)
    assert.equal("high", saves[1].changes[1].value)
    -- Down to Theme, whose value settings.json holds: x removes it.
    u:press("j")
    u:press("x")
    saves = sent(u, "SetSettings")
    assert.equal(2, #saves)
    assert.equal("themes.default", saves[2].changes[1].path)
    assert.equal(nil, saves[2].changes[1].value)
  end)

  it("picks the reviewer from the model list and saves its provider and model", function()
    local u = opened()
    u:receive({ ModelList = {
      provider = "all",
      models = { "anthropic/claude-haiku-4-5", "zai/glm-5" },
      current = "claude-haiku-4-5",
      source = "configured",
    } })
    u:press("j")
    u:press("<Enter>")
    assert.matches(screen(u), "Reviewer model", 1, true)
    u:press("<Down>")
    u:press("<Enter>")
    local saves = sent(u, "SetSettings")
    assert.equal(1, #saves, screen(u))
    local changes = {}
    for _, change in ipairs(saves[1].changes) do changes[change.path] = change.value end
    assert.equal("zai", changes["permissions.modes.auto.reviewer.provider"])
    assert.equal("glm-5", changes["permissions.modes.auto.reviewer.model"])
    assert.equal(0, #sent(u, "SetModel"), "the session's own model stays")
  end)

  it("says why a change was refused", function()
    local u = opened()
    local dir = u:eval("return rb.ui.config_dir()")
    local refused = answer(dir)
    refused.Settings.error = "dangerous is not a mode a session starts in"
    u:receive(refused)
    assert.matches(screen(u), "! dangerous is not a mode a session starts in", 1, true)
  end)
end)

describe("/settings Models", function()
  local function settings()
    return { Settings = { session_id = "s-1", file = "settings.json", fields = {
      { path = "models.reasoning_effort", value = "low" },
      { path = "models.delegation", value = "balanced", choices = {
        { value = "manual", label = "manual" }, { value = "balanced", label = "balanced" },
        { value = "proactive", label = "proactive" }, { value = "orchestrator", label = "orchestrator" },
      } },
      { path = "models.cross_provider", value = false },
      { path = "models.child", value = { model = "auto", effort = rb.json.null } },
      { path = "models.aliases", value = {
        small = { model = "test/fast", effort = "low" }, custom = { effort = "high" },
      } },
      { path = "models.agents", value = { explore = { model = "small", effort = "medium" } }, choices = {
        { value = "explore", label = "explore", description = "Read the codebase" },
        { value = "review", label = "review", description = "Review changes" },
      } },
    } } }
  end

  local function open(size)
    local u = size and rb.test.ui({ size = size }) or ui()
    u:receive({ ModelChanged = { model = "test/active" } })
    u:receive({ ReasoningEffortChanged = { effort = "max" } })
    u:command("/settings")
    u:receive(settings())
    u:press("<Tab>")
    return u
  end

  local function saved(u, path, value)
    local requests = sent(u, "SetSettings")
    assert.truthy(#requests > 0, screen(u))
    local changes = requests[#requests].changes
    assert.equal(1, #changes)
    assert.equal(path, changes[1].path)
    assert.equal(value, changes[1].value)
    assert.equal(0, #sent(u, "SetModel"))
    assert.equal(0, #sent(u, "SetReasoningEffort"))
  end

  it("keeps the live session effort separate from the saved main agent default", function()
    local u = open()
    assert.matches(screen(u), "Main agent")
    assert.matches(row(u, "Current session"), "active.*max.*/model.*/effort")
    assert.matches(row(u, "Default effort"), "low")
    u:press("<Enter>")
    u:press("<Down>")
    u:press("<Enter>")
    saved(u, "models.reasoning_effort", "medium")
    local response = settings()
    response.Settings.fields[1].value = "medium"
    u:receive(response)
    assert.matches(row(u, "Default effort"), "medium")
    assert.matches(row(u, "Current session"), "max")
    u:receive({ ReasoningEffortChanged = { effort = "high" } })
    assert.matches(row(u, "Current session"), "high")
    assert.matches(row(u, "Default effort"), "medium")
    u:press("x")
    saved(u, "models.reasoning_effort", nil)
  end)

  it("edits delegation, automatic provider selection and child defaults", function()
    local u = open()
    u:press("j")
    u:press("<Enter>")
    u:press("4")
    saved(u, "models.delegation", "orchestrator")
    u:press("j")
    u:press("<Enter>")
    saved(u, "models.cross_provider", true)
    u:press("j")
    assert.matches(row(u, "Defaults"), "auto%s+inherit")
    u:press("<Enter>")
    u:press("4")
    saved(u, "models.child.model", "small")
    u:receive(settings())
    u:press("<Right>")
    u:press("<Enter>")
    u:press("<Down>")
    u:press("<Enter>")
    saved(u, "models.child.effort", "off")
    u:press("<Left>")
    u:press("<Enter>")
    u:press("3")
    saved(u, "models.child.model", "auto")
  end)

  it("uses the provider catalog for a tier and resets only its selected cell", function()
    local u = open()
    u:receive({ ModelList = { provider = "all", models = { "test/fast", "test/faster" },
      current = "test/active", source = "configured" } })
    for _ = 1, 4 do u:press("j") end
    assert.matches(row(u, "small"), "test/fast%s+low")
    u:press("<Enter>")
    u:press("2")
    u:press("<Down>")
    u:press("<Enter>")
    saved(u, "models.aliases.small.model", "test/faster")
    u:press("<Right>")
    u:press("x")
    saved(u, "models.aliases.small.effort", nil)
  end)

  it("validates a new alias before opening its model picker", function()
    local u = open()
    u:press("G")
    u:press("k")
    u:press("k")
    for _, name in ipairs({ "a.b", "small", "custom" }) do
      u:press("<Enter>")
      u:paste(name)
      u:press("<Enter>")
      assert.equal(0, #sent(u, "SetSettings"))
    end
    u:press("<Enter>")
    u:paste("my-fast_1")
    u:press("<Enter>")
    u:press("1")
    saved(u, "models.aliases.my-fast_1.model", "inherit")
  end)

  it("edits agents independently, including inherited effort, on a narrow screen", function()
    local u = open({ width = 48, height = 20 })
    u:press("G")
    assert.matches(row(u, "review"), "(default)", 1, true)
    u:press("<Enter>")
    u:press("6")
    saved(u, "models.agents.review.model", "custom")
    u:press("k")
    u:press("<Right>")
    u:press("<Enter>")
    for _ = 1, 3 do u:press("<Up>") end
    u:press("<Enter>")
    saved(u, "models.agents.explore.effort", nil)
    u:press("<Left>")
    u:press("<Enter>")
    u:press("1")
    saved(u, "models.agents.explore.model", "inherit")
    u:press("<Enter>")
    u:press("7")
    saved(u, "models.agents.explore.model", nil)
  end)

  it("confirms before removing both fields of a custom alias", function()
    local u = open()
    for _ = 1, 7 do u:press("j") end
    u:press("<Enter>")
    u:press("3")
    assert.matches(screen(u), "Reset custom")
    u:press("<Enter>")
    assert.equal(0, #sent(u, "SetSettings"))
    u:press("<Enter>")
    u:press("3")
    u:press("r")
    saved(u, "models.aliases.custom", nil)
  end)
end)

describe("/plugins", function()
  local function open()
    local u = ui()
    u:command("/plugins")
    assert.matches(table.concat(sent(u, "GetSettings")[1].paths, " "), "plugins")
    u:receive({ Settings = { session_id = "s-1", file = "settings.json", fields = {
      { path = "plugins", value = {
        { name = "suggestions", version = "1.0.0", editable = true, enabled = false,
          origin = { kind = "bundled" }, description = "Offer a next message",
          options = { { key = "model", kind = "string", editor = "model", value = "small" } } },
      } },
    } } })
    assert.matches(screen(u), "suggestions")
    u:press("<Tab>")
    assert.matches(screen(u), "Default mode")
    u:press("<Tab>")
    assert.matches(screen(u), "Current session")
    u:press("<Tab>")
    assert.matches(screen(u), "suggestions")
    u:press("<Enter>")
    assert.matches(table.concat(u:text(), "\n"), "model%s+small")
    return u
  end

  it("enables the selected plugin", function()
    local u = open()
    u:press("<Enter>")
    local change = sent(u, "SetSettings")[1].changes[1]
    assert.equal("plugins.suggestions.enabled", change.path)
    assert.equal(true, change.value)
  end)

  it("can configure a model before opting in", function()
    local u = open()
    u:press("j")
    u:press("<Enter>")
    u:press("2")
    local changes = sent(u, "SetSettings")[1].changes
    assert.equal("plugins.suggestions.opts.model", changes[1].path)
    assert.equal("session", changes[1].value)
    assert.equal(false, changes[2].value)
  end)
  it("omits runtime components and browses a flat list of plugins", function()
    local u = rb.test.ui({ size = { width = 72, height = 26 } })
    u:command("/plugins")
    u:receive({ Settings = { session_id = "s-1", file = "settings.json", fields = {
      { path = "plugins", value = {
        { name = "internal", version = "1.0", origin = { kind = "runtime" },
          editable = false, enabled = true, description = "Core feature" },
        { name = "project-local", version = "1.0", origin = { kind = "project" },
          editable = false, enabled = true, description = "Workspace feature" },
        { name = "beta", version = "1.0", origin = { kind = "user" },
          editable = true, enabled = false, description = "Second feature" },
        { name = "alpha", version = "1.0", origin = { kind = "user" },
          editable = true, enabled = true, description = "First feature" },
      } },
    } } })
    assert.matches(screen(u), "First feature")
    assert.falsy(screen(u):find("Second feature"))
    assert.falsy(screen(u):find("internal"))
    assert.falsy(screen(u):find("System plugins"))
    assert.matches(screen(u), "project%-local")
    u:press("<Down>")
    assert.matches(screen(u), "Second feature")
    u:press("<Right>")
    u:press("<Left>")
    u:press("j")
    assert.matches(screen(u), "Workspace feature")
    u:press("<Enter>")
    u:press("<Enter>")
    u:press("x")
    assert.equal(0, #sent(u, "SetSettings"))
  end)

  it("uses a single pane on small screens and resets only the selected option", function()
    local u = rb.test.ui({ size = { width = 48, height = 20 } })
    u:command("/plugins")
    u:receive({ Settings = { session_id = "s-1", file = "settings.json", fields = {
      { path = "plugins", value = {
        { name = "alpha", version = "1.0", origin = { kind = "user" },
          editable = true, enabled = false, configured = true, description = "First feature",
          options = { { key = "mode", kind = "string", saved = "fast", value = "fast" } } },
      } },
    } } })
    assert.falsy(screen(u):find("First feature"))
    u:press("<Right>")
    assert.matches(screen(u), "First feature")
    u:press("x")
    assert.equal(0, #sent(u, "SetSettings"))
    u:press("j")
    u:press("x")
    local changes = sent(u, "SetSettings")[1].changes
    assert.equal("plugins.alpha.opts.mode", changes[1].path)
    assert.equal(nil, changes[1].value)
    assert.equal(false, changes[2].value)
    u:press("<Left>")
    u:press("x")
    assert.matches(screen(u), "Reset alpha")
    u:press("<Enter>")
    assert.equal(1, #sent(u, "SetSettings"))
  end)
end)
