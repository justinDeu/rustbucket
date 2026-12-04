-- The tool surface (runtime/doc/surfaces.md, "tool"): the vm its hooks see,
-- the options that shape the built-in cards, and the groups the cards carry.
-- One spec sets an option, a group and a hook and checks the draw; one where
-- the hook fails and the built-in still draws.

local function joined(rows) return table.concat(rows, "\n") end

local function call(id)
  return {
    id = "a-" .. id,
    role = "Assistant",
    created_at = 1,
    content = { { type = "tool_use", id = id, name = "demo", input = { word = "hi" } } },
  }
end

local function answer(id, output)
  return {
    id = "r-" .. id,
    role = "Tool",
    created_at = 2,
    content = { {
      type = "tool_result",
      tool_use_id = id,
      tool_name = "demo",
      output = output,
      is_error = false,
    } },
  }
end

local function ui(init)
  return rb.test.ui({ size = { width = 100, height = 30 }, files = { ["init.lua"] = init or "" } })
end

local function feed(u)
  u:receive({ MessageAdded = { message = call("t-1") } })
  u:receive({ MessageAdded = { message = answer("t-1", "OUT") } })
end

describe("the tool surface", function()
  it("draws an option, a group and a hook together", function()
    local u = ui([[
      rb.opt.ui.tool = {
        connector = "↳ ",
        text = { no_output = "(silent)" },
        tools = { demo = { label = "Greeter" } },
      }
      rb.ui.hl.set("ui.tool.label", { fg = "#ff00ff" })
      rb.ui.hook.set("tool.summary", function(vm)
        return "sum:" .. tostring(vm.input and vm.input.word)
      end, { key = "demo" })
    ]])
    feed(u)
    local screen = joined(u:text())
    assert.matches(screen, "Greeter", "the tool's own label option beats the registry")
    assert.matches(screen, "sum:hi", "the hook's summary")
    assert.matches(screen, "↳", "the option's connector under the header")
    assert.matches(screen, "OUT", "the result's rows")
    assert.same(u:diagnostics(), {})
    -- The surface declares its groups, each a default link to a generic.
    local groups = u:eval([[return rb.ui.surface.get("tool").groups]])
    local found = false
    for _, name in ipairs(groups) do
      if name == "label" then
        found = true
      end
    end
    assert.truthy(found, "the surface declares the label group")
    assert.equal("#ff00ff", u:eval([[return rb.ui.hl.get("ui.tool.label").fg]]),
      "a user's override of a surface group stands")
    assert.same(
      { link = "ui.muted" },
      u:eval([[return rb.ui.hl.get("ui.tool.summary", { link = true })]]))
    -- The empty result says what the option told it to.
    u:receive({ MessageAdded = { message = call("t-2") } })
    u:receive({ MessageAdded = { message = answer("t-2", "") } })
    assert.matches(joined(u:text()), "%(silent%)")
  end)

  it("draws the built-in card when a hook fails, and reports the failure", function()
    local u = ui([[
      rb.ui.hook.set("tool.call", function(vm)
        error("no card for you")
      end, { key = "demo" })
    ]])
    feed(u)
    local screen = joined(u:text())
    assert.matches(screen, "Demo", "the built-in header")
    assert.matches(screen, "hi", "the generic summary")
    assert.matches(screen, "OUT", "the built-in result rows")
    assert.same(u:diagnostics(), {})
    local reported = u:eval([[
      for _, hook in ipairs(rb.ui.hook.list()) do
        if hook.name == "tool.call" and hook.key == "demo" then
          return tostring(hook.last_error)
        end
      end
      return ""
    ]])
    assert.matches(reported, "no card for you")
  end)
end)
