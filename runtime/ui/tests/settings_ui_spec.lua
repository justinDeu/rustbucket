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
      "themes.default",
    }) do
      assert.matches(paths, path, 1, true)
    end
    assert.matches(screen(u), "Settings", 1, true)
  end)

  it("shows each value with where it comes from and what it hides", function()
    local u = opened()
    assert.matches(row(u, "Default mode"), "Auto%s+· default")
    assert.matches(row(u, "Model"), "—%s+· not set")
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
    assert.matches(row(u, "Model"), "harness / fake%-review%s+· init.lua:14")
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
