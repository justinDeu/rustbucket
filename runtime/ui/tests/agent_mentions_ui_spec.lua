local function run(id, alias, status, model)
  return {
    run_id = id, parent_session_id = "s-1", agent = "explore", focus = alias,
    status = status, background = true, model = model, alias = alias,
    last_action = "Read engine.rs",
  }
end
local function ui(init)
  return rb.test.ui({ size = { width = 100, height = 30 }, files = { ["init.lua"] = init or "" } })
end
local function roster(u)
  u:receive({ RunList = { runs = {
    run("c1", "parser-fix", "running", "anthropic/claude-sonnet-5-5"),
    run("c2", "done-one", "succeeded", "anthropic/claude-haiku-5-5"),
  } } })
end
local function steers(u)
  local out = {}
  for _, request in ipairs(u:sent()) do
    if request.ChildSteer then out[#out + 1] = request.ChildSteer end
  end
  return out
end
local function submits(u)
  local out = {}
  for _, request in ipairs(u:sent()) do
    if request.SubmitInput then out[#out + 1] = request.SubmitInput end
  end
  return out
end
local function type_text(u, text)
  for ch in text:gmatch(".") do u:press(ch == " " and "<Space>" or ch) end
end

describe("rb.ui.agent", function()
  it("lists the runs with their id, alias, model and last action", function()
    local u = ui()
    roster(u)
    local rows = u:eval("return rb.ui.agent.list()")
    assert.equal(2, #rows)
    local row = rows[1]
    assert.equal("c1", row.id)
    assert.equal("parser-fix", row.alias)
    assert.equal("running", row.status)
    assert.equal("anthropic/claude-sonnet-5-5", row.model)
    assert.equal("Read engine.rs", row.last_action)
  end)

  it("steers a child from Lua and refuses an empty message", function()
    local u = ui([[
      rb.ui.action.register("t.steer", function() rb.ui.agent.steer("c1", "use tabs") end)
      rb.ui.keymap.set("insert", "<F5>", "t.steer")
    ]])
    roster(u)
    u:press("<F5>")
    local sent = steers(u)
    assert.equal(1, #sent)
    assert.equal("c1", sent[1].child_id)
    assert.equal("use tabs", sent[1].message)
    assert.equal("s-1", sent[1].parent_id)
    assert.falsy(u:eval('return (pcall(rb.ui.agent.steer, "c1", " "))'))
  end)
end)

describe("addressing a child with @alias", function()
  it("offers running children in the picker, with the model", function()
    local u = ui()
    roster(u)
    u:press("@")
    assert.same({}, u:diagnostics())
    local screen = table.concat(u:text(), "\n")
    assert.matches(screen, "@parser%-fix")
    assert.matches(screen, "agent · anthropic/claude%-sonnet%-5%-5")
    assert.falsy(screen:find("@done-one", 1, true))
  end)

  it("puts the alias in the input when chosen", function()
    local u = ui()
    roster(u)
    u:press("@")
    type_text(u, "pars")
    u:press("<Enter>")
    assert.equal("@parser-fix ", u:eval("return rb.ui.input.get().text"))
  end)

  it("offers nothing after the first word of a message", function()
    local u = ui()
    roster(u)
    type_text(u, "ask ")
    u:press("@")
    assert.falsy(table.concat(u:text(), "\n"):find("@parser-fix", 1, true))
  end)

  it("sends a message that starts with the alias of a running child as a steer", function()
    local u = ui()
    roster(u)
    u:paste("@parser-fix run the tests")
    u:press("<Enter>")
    local sent = steers(u)
    assert.equal(1, #sent)
    assert.equal("c1", sent[1].child_id)
    assert.equal("run the tests", sent[1].message)
    assert.equal(0, #submits(u))
  end)

  it("leaves every other message alone", function()
    local u = ui()
    roster(u)
    for _, text in ipairs({ "@done-one hello", "@nobody hello", "ask @parser-fix hello", "@parser-fix" }) do
      u:paste(text)
      u:press("<Enter>")
    end
    assert.equal(0, #steers(u))
    assert.equal(4, #submits(u))
    assert.equal("@done-one hello", submits(u)[1].content)
  end)
end)

describe("rb.ui.on_submit", function()
  it("rewrites the text and chains", function()
    local u = ui([[
      rb.ui.on_submit(function(text) return { text = text .. "!" } end, { priority = 10 })
      rb.ui.on_submit(function(text) return { text = text .. "?" } end, { priority = 20 })
      rb.ui.on_submit(function() error("boom") end, { priority = 30 })
    ]])
    type_text(u, "hi")
    u:press("<Enter>")
    local sent = submits(u)
    assert.equal(1, #sent)
    assert.equal("hi!?", sent[1].content)
  end)

  it("refuses a result that names both", function()
    local u = ui([[rb.ui.on_submit(function() return { text = "a", steer = { child_id = "c", message = "m" } } end)]])
    type_text(u, "hi")
    u:press("<Enter>")
    assert.equal("hi", submits(u)[1].content)
  end)
end)

describe("steer receipts", function()
  local function receipt(status)
    return { ChildSteerReceipt = { parent_id = "s-1", child_id = "c1", action_id = "a", status = status } }
  end

  it("say nothing on success and one line when the child ended first", function()
    local u = ui()
    roster(u)
    for _, status in ipairs({ "accepted", "pending", "delivered" }) do
      u:receive(receipt(status))
      assert.falsy(table.concat(u:text(), "\n"):find("Not delivered", 1, true))
    end
    u:receive(receipt("cancelled"))
    assert.matches(table.concat(u:text(), "\n"), "Not delivered to parser%-fix")
  end)

  it("reach a handler that names the type", function()
    local u = ui([[
      seen = {}
      rb.ui.on("server.event", function(ctx)
        seen[#seen + 1] = ctx.type .. ":" .. ctx.payload.status .. ":" .. ctx.payload.child_id
      end, { types = { "ChildSteerReceipt" } })
    ]])
    u:receive(receipt("delivered"))
    assert.same({ "ChildSteerReceipt:delivered:c1" }, u:eval("return seen"))
  end)
end)

describe("cursor_row and focus", function()
  local init = [[
    rb.ui.panel.register("test_list", {
      captures_keys = true,
      render = function() return { kind = "text", text = "AGENTS" } end,
    })
    rb.ui.action.register("t.down", function()
      local row, rows = rb.ui.input.cursor_row()
      if row >= rows - 1 then
        rb.ui.focus.panel("test_list")
      else
        rb.ui.action.run("input.move_down")
      end
    end)
    rb.ui.action.register("t.back", function() rb.ui.focus.input() end)
    rb.ui.action.register("t.tab", function() rb.ui.input.insert("T") end)
    rb.ui.keymap.set("insert", "<Down>", "t.down")
    rb.ui.keymap.set("insert", "<Up>", "t.back", { context = "test_list" })
    rb.ui.keymap.set("insert", "<Tab>", "t.tab", { context = "test_list" })
  ]]
  local shown = init .. [[
    rb.ui.layout.register("with_list", { root = { direction = "vertical", children = {
      { panel = "transcript", grow = 1 },
      { container = { panel = "test_list" }, height = 3,
        when = function(s) return s.runs.active_count > 0 end },
      { panel = "statusline", height = 1 },
      { panel = "input", height = 5 },
    } } })
    rb.ui.layout.activate("with_list")
    rb.ui.action.register("t.focus", function() rb.ui.focus.panel("test_list") end)
    rb.ui.keymap.set("insert", "<F6>", "t.focus")
  ]]

  local function pos(u) return u:eval("local r, n = rb.ui.input.cursor_row(); return { r, n }") end

  it("reports the row among the wrapped rows", function()
    local u = ui(init)
    u:eval("rb.ui.input.set('one\\ntwo\\nthree', 0)")
    assert.same({ 0, 3 }, pos(u))
    u:eval("rb.ui.input.set('one\\ntwo\\nthree', 5)")
    assert.same({ 1, 3 }, pos(u))
    u:eval("rb.ui.input.set('')")
    assert.same({ 0, 1 }, pos(u))
  end)

  it("moves down inside the input, then takes the keyboard out of it, and gives it back", function()
    local u = ui(shown)
    roster(u)
    u:eval("rb.ui.input.set('a\\nb', 0)")
    u:press("<Down>")
    assert.same({ 1, 2 }, pos(u))
    u:press("<Down>")
    -- The panel has the keyboard: the input's editing keys do nothing, the
    -- panel's own bindings run.
    u:press("<Left>")
    u:press("<BS>")
    u:press("<Enter>")
    assert.equal("a\nb", u:eval("return rb.ui.input.get().text"))
    assert.equal(0, #submits(u))
    u:press("<Tab>")
    assert.equal("a\nTb", u:eval("return rb.ui.input.get().text"))
    -- A printable key nothing binds is typed: the input takes the keyboard
    -- back and the key lands in the draft.
    type_text(u, "q")
    assert.equal("a\nTqb", u:eval("return rb.ui.input.get().text"))
    u:press("<Up>")
    assert.same({ 0, 2 }, pos(u))
  end)

  it("gives the keyboard back when the panel's `when` turns false", function()
    local u = ui(shown)
    roster(u)
    u:press("<F6>")
    u:press("<Tab>")
    assert.equal("T", u:eval("return rb.ui.input.get().text"), "the panel holds the keys")
    -- The last child ends while the panel has the keyboard.
    u:receive({ RunList = { runs = { run("c1", "parser-fix", "succeeded", "m") } } })
    u:press("<Tab>")
    assert.equal("T", u:eval("return rb.ui.input.get().text"), "the frame took the keys back")
    type_text(u, "ok")
    assert.equal("Tok", u:eval("return rb.ui.input.get().text"))
  end)

  it("gives the keyboard back when the layout switches to one without the panel", function()
    local u = ui(shown .. [[
      rb.ui.layout.register("bare", { root = { direction = "vertical", children = {
        { panel = "transcript", grow = 1 }, { panel = "input", height = 5 } } } })
    ]])
    roster(u)
    u:press("<F6>")
    u:press("<Tab>")
    assert.equal("T", u:eval("return rb.ui.input.get().text"), "the panel holds the keys")
    u:eval('rb.ui.layout.activate("bare")')
    u:advance(1)
    u:press("<Tab>")
    assert.equal("T", u:eval("return rb.ui.input.get().text"), "the frame took the keys back")
    type_text(u, "ok")
    assert.equal("Tok", u:eval("return rb.ui.input.get().text"))
  end)

  it("refuses to focus a panel that does not exist", function()
    local u = ui(init)
    assert.falsy(u:eval('return (pcall(rb.ui.focus.panel, "nope"))'))
  end)
end)
