-- The input surface on the surface machinery (runtime/doc/surfaces.md):
-- its options merged per state, its stacked groups, the terminal cursor's
-- shape, and the `input.decorate` hook that runs when the state of the box
-- changes, not when the buffer does.

local function ui(init)
  local files = { ["init.lua"] = init or "" }
  -- A module the hook records what it saw in, read back with require: the
  -- same table the closure holds.
  if init and init:find("spec_probe", 1, true) then
    files["spec_probe.lua"] = "return { seen = {} }"
  end
  return rb.test.ui({ size = { width = 80, height = 24 }, files = files })
end

local busy_state = { transcript = { streaming = { tools_executing = true } } }

describe("the input surface", function()
  it("stacks a group per state, and plan on top of any of them", function()
    local u = ui()
    assert.same("ui.input.border+ui.input.border.idle", u:render("input").style)
    assert.same("ui.input.border+ui.input.border.busy", u:render("input", busy_state).style)
    assert.same("ui.input.border+ui.input.border.queued", u:render("input", {
      transcript = {
        streaming = { tools_executing = true },
        queued_messages = { { text = "later" } },
      },
    }).style)
    local plan = u:render("input", { permission = { current_mode = "plan" } })
    assert.same("ui.input.border+ui.input.border.idle+ui.input.border.plan", plan.style)
    local busy_plan = u:render("input", {
      permission = { current_mode = "plan" },
      transcript = { streaming = { tools_executing = true } },
    })
    assert.same("ui.input.border+ui.input.border.busy+ui.input.border.plan", busy_plan.style)
  end)

  it("merges the state's options over the base, plan last", function()
    local u = ui([[
      rb.opt.ui.input = {
        prompt = "»",
        states = { idle = { footer = " type /help " },
                   busy = { border = "horizontal" },
                   plan = { prompt = "¶" } },
      }
    ]])
    local idle = u:render("input")
    assert.same(" type /help ", idle.footer)
    assert.same("» ", idle.children[1].spans[2].text, "the base prompt")
    local busy = u:render("input", busy_state)
    assert.same("horizontal", busy.border)
    assert.same(" enter steers · esc stops", busy.footer, "the busy footer the file defaults")
    local plan = u:render("input", { permission = { current_mode = "plan" } })
    assert.same("¶ ", plan.children[1].spans[2].text, "plan merges over the state")
  end)

  it("takes the terminal cursor's shape from the cursor option", function()
    local u = ui([[ rb.opt.ui.input = { cursor = { insert = "underline" } } ]])
    assert.same("underline", u:frame().cursor.shape)
    u:press("<Esc>")
    assert.same("block", u:frame().cursor.shape, "normal mode takes its own shape")
    u:press("i")
    assert.same("underline", u:frame().cursor.shape)
  end)

  it("decorates through input.decorate when the state changes, not per keystroke", function()
    local u = ui([[
      local probe = require("spec_probe")
      rb.ui.hook.set("input.decorate", function(vm, ctx)
        probe.seen[#probe.seen + 1] = { v = vm.v, state = vm.state, mode = vm.mode,
          empty = vm.empty, plan = vm.plan }
        return { title = " hook " }
      end, { key = "idle" })
    ]])
    local idle = u:render("input")
    assert.same(" hook ", idle.title)
    assert.same({
      { v = 1, state = "idle", mode = "insert", empty = true, plan = false },
    }, u:eval("return require('spec_probe').seen"))
    -- The same vm again is served from the cache, and a busy box is another
    -- key the hook does not hold.
    u:render("input")
    u:render("input", busy_state)
    assert.equal(1, u:eval("return #require('spec_probe').seen"))
    -- Typing changes the buffer, not the vm: one run when `empty` flips,
    -- none for the keystroke after it.
    u:press("a")
    u:press("b")
    local seen = u:eval("return require('spec_probe').seen")
    assert.equal(2, #seen)
    assert.equal(false, seen[2].empty)
    assert.same(" hook ", u:render("input").title)
  end)

  it("draws the built-in card when the hook fails", function()
    local u = ui([[ rb.ui.hook.set("input.decorate", function() error("no decoration") end) ]])
    local busy = u:render("input", busy_state)
    assert.same(" enter steers · esc stops", busy.footer)
    assert.same("ui.input.border+ui.input.border.busy", busy.style)
  end)

  it("draws nothing when the hook answers false", function()
    local u = ui([[ rb.ui.hook.set("input.decorate", function() return false end) ]])
    local card = u:render("input")
    assert.same("none", card.border)
    assert.same({}, card.children)
  end)
end)
