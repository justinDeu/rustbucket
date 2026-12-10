-- /messages: the history ring of rb.ui.msg as a window. The specs emit
-- messages in the UI's VM, with every route pointing at `none`, so the only
-- place a message can show is the window itself.

local function joined(rows)
  return table.concat(rows, "\n")
end

-- A UI whose messages show nowhere but the history, or where `routes` (the
-- Lua text of a route list) says.
local function ui(routes)
  routes = routes or [[{ { filter = {}, view = "none" } }]]
  return rb.test.ui({
    size = { width = 110, height = 30 },
    files = {
      ["init.lua"] = "rb.opt.ui.messages = { routes = " .. routes .. " }",
    },
  })
end

-- Empty the ring, then emit each table literal.
local function messages(u, defs)
  u:eval("rb.ui.msg.clear()")
  for _, def in ipairs(defs) do
    u:eval("rb.ui.msg.emit(" .. def .. ")")
  end
end

describe("/messages", function()
  it("lists the ring newest first, with time, level and source", function()
    local u = ui()
    messages(u, {
      [[{ text = "the first saying", level = "info", source = "user" }]],
      [[{ text = "the second saying", level = "error", source = "plugin:spec" }]],
    })
    u:command("/messages")
    local text = joined(u:text())
    local first = text:find("the first saying", 1, true)
    local second = text:find("the second saying", 1, true)
    assert.truthy(first and second and second < first, "the newest message is on top")
    assert.truthy(text:find("%d%d:%d%d:%d%d"), "the time shows")
    assert.truthy(text:find("error", 1, true), "the level shows")
    assert.truthy(text:find("plugin:spec", 1, true), "the source shows")
    assert.truthy(text:find("All +2", 1), "the All tab carries the count")
    assert.truthy(text:find("Errors +1", 1), "the Errors tab carries its count")
  end)

  it("filters by level on the tabs", function()
    local u = ui()
    messages(u, {
      [[{ text = "all quiet here", level = "info" }]],
      [[{ text = "the disk is full", level = "error" }]],
      [[{ text = "approaching the limit", level = "warn" }]],
    })
    u:command("/messages")
    u:press("2")
    local errors = joined(u:text())
    assert.truthy(errors:find("the disk is full", 1, true), "the error shows")
    assert.falsy(errors:find("approaching the limit", 1, true), "the warning is filtered out")
    assert.falsy(errors:find("all quiet here", 1, true), "the info is filtered out")
    u:press("3")
    local warnings = joined(u:text())
    assert.truthy(warnings:find("approaching the limit", 1, true), "the warning shows")
    assert.falsy(warnings:find("the disk is full", 1, true), "the error is filtered out")
  end)

  it("shows the whole message in a popup on enter", function()
    local u = ui()
    messages(u, {
      [[{ text = "line one of the failure\nline two only the popup shows", level = "error", source = "daemon" }]],
    })
    u:command("/messages")
    assert.falsy(joined(u:text()):find("line two only the popup shows", 1, true),
      "the row carries the first line only")
    u:press("<Enter>")
    local text = joined(u:text())
    assert.truthy(text:find("line two only the popup shows", 1, true), "the popup carries all of it")
    assert.truthy(text:find("notify", 1, true), "the popup says what kind it is")
    assert.truthy(text:find("daemon", 1, true), "the popup says who emitted it")
    u:press("q")
    assert.falsy(joined(u:text()):find("line two only the popup shows", 1, true),
      "the popup is gone")
  end)

  it("reads a message's detail in the popup and copies it with y", function()
    local u = ui()
    u:eval("copied = nil\nrb.ui.clipboard.copy = function(t) copied = t; return true end")
    messages(u, {
      [[{ text = "Theme set to nord", detail = "-- keep it:\nrb.opt.themes.default = 'nord'" }]],
    })
    u:command("/messages")
    assert.falsy(joined(u:text()):find("rb.opt.themes", 1, true), "the row carries the text only")
    u:press("y")
    assert.equal("-- keep it:\nrb.opt.themes.default = 'nord'", u:eval("return copied"))
    u:press("<Enter>")
    local text = joined(u:text())
    assert.truthy(text:find("Theme set to nord", 1, true), "the popup keeps the sentence")
    assert.truthy(text:find("rb.opt.themes.default = 'nord'", 1, true), "and the code below it")
  end)

  it("copies the text of a message with no detail", function()
    local u = ui()
    u:eval("copied = nil\nrb.ui.clipboard.copy = function(t) copied = t; return true end")
    messages(u, { [[{ text = "plain words" }]] })
    u:command("/messages")
    u:press("y")
    assert.equal("plain words", u:eval("return copied"))
  end)

  it("empties the ring with /messages clear", function()
    -- The confirmation is a toast, so that message routes to one.
    local u = ui([[{ { filter = { find = "history cleared" }, view = "toast" }, { filter = {}, view = "none" } }]])
    messages(u, {
      [[{ text = "the first saying", level = "info" }]],
      [[{ text = "the second saying", level = "warn" }]],
    })
    u:command("/messages")
    assert.truthy(joined(u:text()):find("the second saying", 1, true))
    u:press("q")
    u:command("/messages clear")
    assert.equal(0, u:eval("return #rb.ui.msg.history()"))
    assert.matches(joined(u:text()), "message history cleared")
    u:command("/messages")
    local text = joined(u:text())
    assert.matches(text, "Nothing yet")
    assert.falsy(text:find("the first saying", 1, true), "the rows are gone")
    assert.falsy(text:find("All +2", 1), "the count is gone")
  end)

  it("shows a message emitted while it is open", function()
    local u = ui()
    messages(u, {
      [[{ text = "the first saying", level = "info" }]],
    })
    u:command("/messages")
    u:eval([[rb.ui.msg.emit({ text = "the second saying", level = "warn", source = "daemon" })]])
    local text = joined(u:text())
    local first = text:find("the first saying", 1, true)
    local second = text:find("the second saying", 1, true)
    assert.truthy(first and second and second < first, "the new message is on top")
    assert.truthy(text:find("Warnings +1", 1), "the warning count shows")
  end)
end)
