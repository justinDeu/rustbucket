-- rb.ui.win and rb.ui.defer through the headless UI: what a user sees and
-- which keys reach a window.

local function joined(rows)
  return table.concat(rows, "\n")
end

local function ui(init)
  return rb.test.ui({
    size = { width = 80, height = 24 },
    files = { ["init.lua"] = init or "" },
  })
end

describe("rb.ui.win", function()
  it("draws a window, routes its keys and gives focus back on close", function()
    local u = ui()
    u:eval([[
      count = 0
      id = rb.ui.win.open({ title = "COUNTER", width = 30, height = 5, footer = "keys",
        keys = { ["+"] = { function() count = count + 1 end, desc = "more" } },
        render = function() return "count " .. count end })
    ]])
    -- What the chunk asked for has landed when eval returns.
    local text = joined(u:text())
    assert.matches(text, "COUNTER")
    assert.matches(text, "count 0")
    assert.matches(text, "%+ more")
    u:press("+")
    u:press("+")
    assert.matches(joined(u:text()), "count 2")
    assert.equal("win", u:eval("return rb.ui.focus.get().kind"))
    u:press("<Esc>")
    assert.falsy(joined(u:text()):find("COUNTER", 1, true))
    assert.equal("input", u:eval("return rb.ui.focus.get().kind"))
  end)

  it("closes on a deferred timer when the clock gets there", function()
    local u = ui()
    u:eval([[
      rb.ui.win.open({ focusable = false, anchor = "NE", width = 20, height = 3,
        render = function() return "TOAST" end })
      local id = rb.ui.win.list()[1].id
      rb.ui.defer(3000, function() rb.ui.win.close(id) end)
    ]])
    assert.matches(joined(u:text()), "TOAST")
    u:advance(2999)
    assert.matches(joined(u:text()), "TOAST")
    u:advance(1)
    assert.falsy(joined(u:text()):find("TOAST", 1, true))
  end)

  it("lets a non-modal window's unbound keys through to the input", function()
    local u = ui()
    u:eval([[
      rb.ui.win.open({ modal = false, width = 20, height = 3,
        keys = { ["<C-n>"] = function() n = (n or 0) + 1 end },
        render = function() return "SIDE" end })
    ]])
    u:press("<C-n>")
    u:press("h")
    u:press("i")
    assert.equal(1, u:eval("return n"))
    assert.equal("hi", u:eval("return rb.ui.input.get().text"))
  end)
end)
