-- The command set after the cleanup: one /agents, no panel toggles, lines
-- that cannot run are answered and never sent, confirms, groups in help.

local function joined(rows)
  return table.concat(rows, "\n")
end

local function ui(init)
  return rb.test.ui({ size = { width = 110, height = 40 }, files = { ["init.lua"] = init or "" } })
end

local function requests(u, name)
  local out = {}
  for _, request in ipairs(u:sent()) do
    if request[name] then out[#out + 1] = request[name] end
  end
  return out
end

local function run(id, alias, status, extra)
  local row = {
    run_id = id, parent_session_id = "s-1", agent = "explore", focus = alias,
    status = status, background = true, alias = alias,
    model = "anthropic/claude-sonnet-5-5",
  }
  for key, value in pairs(extra or {}) do row[key] = value end
  return row
end

local function two(u)
  u:receive({ RunList = { runs = {
    run("c2", "explorer", "succeeded", { started_at = os.time() - 30, elapsed_ms = 20000 }),
    run("c1", "reviewer", "running", { started_at = os.time() - 63 }),
  } } })
end

describe("/agents", function()
  it("says so when the session has no children", function()
    local u = ui()
    u:command("/agents")
    local text = joined(u:text())
    assert.matches(text, "No agents")
    assert.matches(text, "/agents types lists the definitions")
  end)

  it("lists the agent definitions with `types`", function()
    local u = ui()
    u:command("/agents types")
    assert.equal(1, #requests(u, "ListAgents"))
  end)

  it("refuses a word it does not know", function()
    local u = ui()
    u:command("/agents bogus")
    assert.matches(joined(u:text()), "usage: /agents %[types%]")
    assert.equal(0, #requests(u, "ListAgents"))
  end)
end)

describe("a known command with extra words", function()
  it("never reaches the model", function()
    local u = ui()
    u:command("/exit foo")
    assert.equal(0, #requests(u, "SubmitInput"))
    local text = joined(u:text())
    assert.matches(text, "/exit takes no arguments")
    assert.matches(text, "usage: /exit")
  end)

  it("answers a plugin command that takes none the same way", function()
    local u = ui([[
      rb.ui.command.register("noargs", { description = "x", slash = true, palette = true, args = {},
        run = function() return { kind = "notice", text = "ran" } end })
    ]])
    u:command("/noargs now please")
    assert.equal(0, #requests(u, "SubmitInput"))
    assert.matches(joined(u:text()), "usage: /noargs")
    assert.falsy(joined(u:text()):find("ran", 1, true))
  end)

  it("still sends a path-like line that is no command as a message", function()
    local u = ui()
    u:command("/foo/bar is a file")
    assert.equal(1, #requests(u, "SubmitInput"))
  end)
end)

describe("a required argument", function()
  it("is checked before the command runs", function()
    local u = ui()
    -- Enter on a bare name completes it, a second one runs the line.
    u:command("/rename")
    u:press("<Enter>")
    assert.equal(0, #requests(u, "RenameSession"))
    local text = joined(u:text())
    assert.matches(text, "/rename needs <title>")
    assert.matches(text, "usage: /rename <title>")
  end)

  it("is not satisfied by blanks", function()
    local u = ui()
    u:command("/rename    ")
    u:press("<Enter>")
    assert.equal(0, #requests(u, "RenameSession"))
  end)

  it("opens the picker of its values when it has a completion source", function()
    local u = ui([[
      rb.ui.command.register("pick", { description = "x", slash = true, palette = true,
        args = { { name = "which", required = true, complete = { "alpha", "beta" } } },
        run = function(ctx) return { kind = "notice", text = "picked " .. ctx.args[1] } end })
    ]])
    -- From the palette: a typed bare name completes to its first value.
    u:press("<C-p>")
    for ch in ("pick"):gmatch(".") do u:press(ch) end
    u:press("<Enter>")
    local text = joined(u:text())
    assert.matches(text, "/pick <which>")
    assert.matches(text, "alpha")
    assert.matches(text, "beta")
    u:press("<Down>")
    u:press("<Enter>")
    assert.matches(joined(u:text()), "picked beta")
  end)

  it("is checked for the palette too", function()
    local u = ui()
    u:press("<C-p>")
    for ch in ("rename"):gmatch(".") do u:press(ch) end
    u:press("<Enter>")
    assert.equal(0, #requests(u, "RenameSession"))
    assert.matches(joined(u:text()), "usage: /rename <title>")
  end)

  it("lets a typed value through", function()
    local u = ui()
    u:command("/rename my title")
    local sent = requests(u, "RenameSession")
    assert.equal(1, #sent)
    assert.equal("my title", sent[1].title)
  end)
end)

describe("the last argument", function()
  it("keeps its inner spacing", function()
    local u = ui()
    u:command("/rename my   spaced  title")
    local sent = requests(u, "RenameSession")
    assert.equal(1, #sent)
    assert.equal("my   spaced  title", sent[1].title)
  end)

  it("keeps a path with spaces", function()
    local u = ui()
    u:command("/add-dir /tmp/with  two spaces")
    local sent = requests(u, "AddDir")
    assert.equal(1, #sent)
    assert.equal("/tmp/with  two spaces", sent[1].path)
  end)

  it("keeps the spaces of an export path after the format word", function()
    local u = ui()
    u:command("/export jsonl /tmp/a  b.jsonl")
    local sent = requests(u, "ExportSession")
    assert.equal(1, #sent)
    assert.equal("jsonl", sent[1].format)
    assert.equal("/tmp/a  b.jsonl", sent[1].path)
  end)
end)

describe("a confirm", function()
  it("/restart asks about dangerous mode and Escape cancels", function()
    local u = ui()
    u:receive({ PermissionModeChanged = { mode = "dangerous" } })
    u:command("/restart")
    u:press("<Enter>")
    local text = joined(u:text())
    assert.matches(text, "Restart in dangerous mode")
    assert.matches(text, "%[Y%] Yes, keep dangerous")
    assert.matches(text, "%[N%] No, use regular")
    assert.matches(text, "%[Esc%] Cancel")
    assert.falsy(text:find("Esc cancels", 1, true))
    u:press("<Esc>")
    assert.falsy(joined(u:text()):find("Restart in dangerous mode", 1, true))
    assert.equal(0, #u:sent())
  end)

  it("/restart never asks to enable dangerous mode in a regular session", function()
    local u = ui()
    u:command("/restart")
    assert.falsy(joined(u:text()):find("Restart in dangerous mode", 1, true))
    assert.equal(0, #requests(u, "Shutdown"))
  end)

  it("/restart-daemon asks and restarts only after y", function()
    local u = ui()
    u:command("/restart-daemon")
    local text = joined(u:text())
    assert.matches(text, "Restart the daemon")
    assert.matches(text, "every client")
    assert.matches(text, "Yes, restart")
    u:press("<Enter>")
    assert.equal(0, #u:sent())
    u:press("n")
    assert.equal(0, #u:sent())
    assert.falsy(joined(u:text()):find("Restart the daemon", 1, true), "closed")
    u:command("/restart-daemon")
    u:press("y")
    -- `Shutdown` has no fields, so it is sent as a bare name.
    assert.equal("Shutdown", u:sent()[#u:sent()])
  end)

  it("/restart-daemon says how many agent runs it stops", function()
    local u = ui()
    two(u)
    u:command("/restart-daemon")
    assert.matches(joined(u:text()), "1 agent run in this session will stop")
  end)

  it("/trust says what it trusts and asks", function()
    local u = ui()
    u:command("/trust")
    local text = joined(u:text())
    assert.matches(text, "Trust this workspace")
    assert.matches(text, "%.rustbucket/init%.lua")
    assert.matches(text, "MCP servers")
    assert.equal(0, #requests(u, "TrustProject"))
    u:press("n")
    assert.equal(0, #requests(u, "TrustProject"))
    u:command("/trust")
    u:press("y")
    assert.equal(1, #requests(u, "TrustProject"))
  end)
end)

describe("/new, /reload and /reconnect", function()
  local function row(u, name)
    return u:eval(string.format([[
      for _, c in ipairs(rb.ui.command.list()) do if c.name == %q then return c end end
    ]], name))
  end

  it("/new answers to /clear", function()
    local u = ui()
    local new = row(u, "new")
    assert.same({ "clear" }, new.aliases)
    u:command("/clear")
    -- No model is known to this fixture: the command says so and sends nothing.
    assert.equal(0, #requests(u, "SubmitInput"))
  end)

  it("/reload says what it reloads", function()
    local u = ui()
    assert.matches(row(u, "reload").description, "config, plugins and permissions")
  end)

  it("/reconnect is offline only", function()
    local u = ui()
    assert.equal(true, row(u, "reconnect").offline_only)
    local shown = u:eval([[
      local palette = require("rb.ui.palette")
      local function has(state)
        for _, c in ipairs(palette.commands(state)) do if c.name == "reconnect" then return true end end
        return false
      end
      return { up = has({ daemon = { connection = { phase = "connected" } } }),
               down = has({ daemon = { connection = { phase = "gave_up" } } }) }
    ]])
    assert.equal(false, shown.up)
    assert.equal(true, shown.down)
  end)

  it("/reconnect is not in help while connected", function()
    local u = ui()
    u:command("/help")
    assert.falsy(joined(u:text()):find("/reconnect", 1, true))
  end)
end)

describe("/help and the palette", function()
  it("group commands under headings", function()
    local u = ui()
    u:command("/help")
    local text = joined(u:text())
    for _, heading in ipairs({ "Session", "Model & mode" }) do
      assert.matches(text, heading)
    end
  end)

  it("lists every group in order", function()
    local u = ui()
    local order = u:eval([[
      local palette = require("rb.ui.palette")
      local seen, out = {}, {}
      for _, c in ipairs(palette.commands({})) do
        if not seen[c.group] then seen[c.group] = true; out[#out + 1] = c.group end
      end
      return out
    ]])
    local rank = {}
    for i, name in ipairs(order) do rank[name] = i end
    assert.truthy(rank["Session"] < rank["Model & mode"])
    assert.truthy(rank["Model & mode"] < rank["Agents"])
    assert.truthy(rank["Agents"] < rank["View"])
    assert.truthy(rank["View"] < rank["Config & health"])
    assert.truthy(rank["Config & health"] < rank["Tools"])
  end)

  it("puts every command in a group of the list", function()
    local u = ui()
    local groups = u:eval([[
      local palette = require("rb.ui.palette")
      local out = {}
      for _, c in ipairs(palette.commands({})) do out[c.name] = c.group end
      return out
    ]])
    assert.equal("Session", groups["new"])
    assert.equal("Session", groups["rename"])
    assert.equal("Model & mode", groups["effort"])
    assert.equal("Agents", groups["agents"])
    assert.equal("View", groups["theme"])
    assert.equal("Config & health", groups["trust"])
    assert.equal("Tools", groups["jobs"])
    assert.equal("Session", u:eval([[return require("rb.ui.palette").group_of({ name = "compact", source = "daemon" })]]))
    assert.equal("Skills", u:eval([[return require("rb.ui.palette").group_of({ name = "x", source = "skill" })]]))
    assert.equal("Other", u:eval([[return require("rb.ui.palette").group_of({ name = "x", source = "lua" })]]))
  end)

  it("show the arguments of a command", function()
    local u = ui()
    u:command("/help")
    assert.matches(joined(u:text()), "/rename <title>")
    assert.matches(joined(u:text()), "/effort %[level%]")
  end)

  it("show the arguments in the palette too", function()
    local u = ui()
    u:press("<C-p>")
    assert.matches(joined(u:text()), "/rename <title>")
  end)

  it("wrap a long description in the preview", function()
    local u = rb.test.ui({ size = { width = 150, height = 40 } })
    u:command("/help")
    for ch in ("export"):gmatch(".") do u:press(ch) end
    local text = joined(u:text())
    assert.matches(text, "/export %[path%]")
    assert.matches(text, "lines with")
  end)

  it("accept the suggestion on tab, and enter runs it", function()
    local u = ui()
    u:press("<C-p>")
    for ch in ("theme"):gmatch(".") do u:press(ch) end
    u:press("<Tab>")
    -- Tab points: the command waits in the input for its arguments.
    assert.equal("/theme ", u:eval("return rb.ui.input.get().text"))
    assert.equal(0, #u:sent())
    assert.falsy(joined(u:text()):find("Commands", 1, true), "the palette closed")
  end)

  it("rank a prefix before a name that only holds the letters", function()
    local u = ui()
    u:press("<C-p>")
    u:press("t")
    u:press("h")
    local rows = u:text()
    local theme, effort
    for index, row in ipairs(rows) do
      if row:find("/theme", 1, true) and not theme then theme = index end
      if row:find("/effort", 1, true) and not effort then effort = index end
    end
    assert.truthy(theme, joined(rows))
    assert.truthy(not effort or theme < effort, joined(rows))
  end)
end)
