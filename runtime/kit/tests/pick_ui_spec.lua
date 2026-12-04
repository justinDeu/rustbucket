-- kit.pick: the picker as a kit window. The presets, the query, the list,
-- the preview pane and its toggle key, and the keys that end a pick.

local function ui(opts)
  opts = opts or {}
  opts.size = opts.size or { width = 100, height = 30 }
  return rb.test.ui(opts)
end

local function screen(u)
  return table.concat(u:text(), "\n")
end

local ITEMS = [[
local items = {
  { label = "alpha one", value = "alpha one" },
  { label = "beta two", value = "beta two" },
  { label = "gamma three", value = "gamma three" },
}
_G.PICKED, _G.TABBED, _G.CANCELLED = nil, nil, nil
local function pick(opts)
  opts.items = items
  opts.on_select = function(item) _G.PICKED = item.value end
  opts.on_tab = function(item) _G.TABBED = item.value end
  opts.on_cancel = function() _G.CANCELLED = true end
  return rb.ui.kit.pick.open(opts)
end
]]

describe("the presets", function()
  it("are the shapes a pick window takes", function()
    local u = ui()
    assert.same(u:eval([[
      local presets = require("rb.ui.kit.pick.presets").presets
      return {
        presets.default.width, presets.default.height, presets.default.preview,
        presets.vertical.preview, presets.ivy.dock, presets.dropdown.relative,
        presets.select.anchor, presets.select.width, presets.sidebar.dock,
      }
    ]]), { "85%", "65%", "right", "bottom", "bottom", "cursor", "N", 44, "right" })
  end)

  it("name an unknown one as an error that lists them", function()
    local u = ui()
    local err = u:eval([[local ok, err = pcall(function()
      return require("rb.ui.kit.pick.presets").resolve("nope")
    end)
      return err]])
    assert.truthy(tostring(err):find("no preset", 1, true), tostring(err))
    assert.truthy(tostring(err):find("ivy", 1, true), tostring(err))
  end)
end)

describe("a pick window", function()
  it("shows the title, the query and the list, and typing filters", function()
    local u = ui()
    u:eval(ITEMS .. [[pick({ title = "Things" })]])
    local text = screen(u)
    assert.matches(text, "Things")
    assert.matches(text, "alpha one")
    assert.matches(text, "gamma three")
    for ch in ("two"):gmatch(".") do u:press(ch) end
    text = screen(u)
    assert.matches(text, "beta two")
    assert.falsy(text:find("alpha one", 1, true))
    assert.falsy(text:find("gamma three", 1, true))
  end)

  it("keeps the shapes apart: the select preset sits at the top edge", function()
    local u = ui()
    u:eval(ITEMS .. [[pick({ preset = "select", title = "Pick one" })]])
    local rows = u:text()
    assert.matches(rows[1], "Pick one")
    assert.truthy(u:eval("return #rb.ui.win.list()") > 0, "the pick window is open")
  end)

  it("chooses on enter and closes the window with the picker", function()
    local u = ui()
    u:eval(ITEMS .. [[pick({ title = "Things" })]])
    u:press("<Down>")
    u:press("<Enter>")
    assert.equal("beta two", u:eval("return _G.PICKED"))
    assert.equal(0, u:eval("return #rb.ui.win.list()"), "the window closed")
  end)

  it("accepts the suggestion on tab", function()
    local u = ui()
    u:eval(ITEMS .. [[pick({ title = "Things" })]])
    u:press("<Tab>")
    assert.equal("alpha one", u:eval("return _G.TABBED"))
    assert.equal(nil, u:eval("return _G.PICKED"), "tab is not enter")
    assert.equal(0, u:eval("return #rb.ui.win.list()"))
  end)

  it("cancels on esc and on ctrl-c, closing the window", function()
    local u = ui()
    u:eval(ITEMS .. [[pick({ title = "Things" })]])
    u:press("<Esc>")
    assert.equal(true, u:eval("return _G.CANCELLED"))
    assert.equal(nil, u:eval("return _G.PICKED"))
    assert.equal(0, u:eval("return #rb.ui.win.list()"))

    u:eval(ITEMS .. [[pick({ title = "Things" })]])
    u:press("<C-c>")
    assert.equal(true, u:eval("return _G.CANCELLED"))
    assert.equal(0, u:eval("return #rb.ui.win.list()"))
  end)
end)

describe("the preview pane", function()
  local PREVIEW = [[
local function preview(item)
  return { kind = "text", text = "PREVIEW_OF " .. item.label }
end
]]

  it("sits on the right of the list", function()
    local u = ui()
    u:eval(ITEMS .. PREVIEW .. [[pick({ title = "Things", preview = preview })]])
    local at = screen(u):find("PREVIEW_OF", 1, true)
    assert.truthy(at, "the preview is drawn")
    assert.truthy(at > 45, "on the right half, at " .. tostring(at))
  end)

  it("sits under the list at preview_pos = bottom", function()
    local u = ui()
    u:eval(ITEMS .. PREVIEW .. [[pick({ title = "Things", preview = preview, preview_pos = "bottom" })]])
    local rows = u:text()
    local list_row, preview_row
    for i, row in ipairs(rows) do
      if not list_row and row:find("beta two", 1, true) then list_row = i end
      if row:find("PREVIEW_OF", 1, true) then preview_row = i end
    end
    assert.truthy(list_row and preview_row and preview_row > list_row)
  end)

  it("starts hidden at preview_pos = hidden, and the toggle key shows it", function()
    local u = ui()
    u:eval(ITEMS .. PREVIEW .. [[pick({ title = "Things", preview = preview, preview_pos = "hidden" })]])
    assert.falsy(screen(u):find("PREVIEW_OF", 1, true), "no pane to start")
    u:press("<C-t>")
    assert.truthy(screen(u):find("PREVIEW_OF", 1, true), "the toggle shows it")
    u:press("<C-t>")
    assert.falsy(screen(u):find("PREVIEW_OF", 1, true), "and hides it again")
  end)

  it("takes the key it is given and types no letter for it", function()
    local u = ui()
    u:eval(ITEMS .. PREVIEW .. [[pick({ title = "Things", preview = preview, preview_pos = "hidden", toggle = "<F2>" })]])
    u:press("<F2>")
    assert.truthy(screen(u):find("PREVIEW_OF", 1, true))
  end)

  it("is not offered without a preview function", function()
    -- The footer names the toggle only when there is a pane.
    local with = ui()
    with:eval(ITEMS .. PREVIEW .. [[pick({ title = "Things", preview = preview })]])
    assert.matches(screen(with), "preview")
    local without = ui()
    without:eval(ITEMS .. [[pick({ title = "Things" })]])
    assert.falsy(screen(without):find("preview", 1, true))
  end)
end)

describe("a pick window that cannot open", function()
  it("closes its picker, so the id is free for the next open", function()
    local u = ui()
    local err = u:eval(ITEMS .. [[
      local open = rb.ui.win.open
      rb.ui.win.open = function() error("no window today", 0) end
      local ok, err = pcall(pick, { id = "parked", title = "Things" })
      rb.ui.win.open = open
      assert(not ok, "the open failed")
      return err
    ]])
    assert.matches(tostring(err), "no window today")
    -- The id is not parked: the same id opens again.
    u:eval([[rb.ui.kit.pick.open({ id = "parked", title = "Again",
      items = { { label = "x" } }, on_select = function() end }); return true]])
    assert.matches(screen(u), "Again")
  end)

  it("closes its picker when the spec fails to build", function()
    local u = ui()
    u:eval(ITEMS .. [[
      local ok = pcall(pick, { id = "parked2", title = "Things", win = 5 })
      assert(not ok, "the build failed")
    ]])
    u:eval([[rb.ui.kit.pick.open({ id = "parked2", title = "Again",
      items = { { label = "x" } }, on_select = function() end }); return true]])
    assert.matches(screen(u), "Again")
  end)
end)
