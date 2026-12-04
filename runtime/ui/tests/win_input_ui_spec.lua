-- The input render node through the headless UI: a window with a field,
-- typing, a paste, history and submit (design 5.3.1).

local function joined(rows)
  return table.concat(rows, "\n")
end

local function ui()
  return rb.test.ui({ size = { width = 80, height = 24 }, files = { ["init.lua"] = "" } })
end

local OPEN = [[
  events, renders = {}, 0
  id = rb.ui.win.open({
    title = "rename", width = 40, height = 3, redraw = "manual",
    keys = { q = "close" },
    render = function()
      renders = renders + 1
      return { kind = "input", id = "name", prompt = "> ", placeholder = "new name", history = "spec.rename" }
    end,
    on_input = function(ctx, ev)
      events[#events + 1] = ev.kind .. "=" .. ev.value
      if ev.kind == "submit" then
        submitted = ev.value
        rb.ui.field.set(ctx.id, ev.id, "")
      end
    end,
  })
]]

describe("input node", function()
  it("types into a window field, pastes, submits and recalls history", function()
    local u = ui()
    u:eval(OPEN)
    assert.matches(joined(u:text()), "> new name")
    u:press("q")
    u:press("u")
    u:press("x")
    u:press("<BS>")
    u:paste("ack\n")
    assert.matches(joined(u:text()), "> quack ")
    assert.equal(u:eval("return renders"), 1)
    u:press("<CR>")
    assert.equal(u:eval("return submitted"), "quack ")
    assert.same(u:eval("return events"), { "change=q", "change=qu", "change=qux", "change=qu", "change=quack ", "submit=quack " })
    assert.matches(joined(u:text()), "> new name")
    u:press("<Up>")
    assert.equal(u:eval("return rb.ui.field.get(id, 'name').value"), "quack ")
    u:press("<C-w>")
    assert.equal(u:eval("return rb.ui.field.get(id, 'name').value"), "")
    u:press("<Esc>")
    assert.equal(u:eval("return events[#events]"), "cancel=")
    assert.equal(u:eval("return #rb.ui.win.list()"), 0)
  end)
end)
