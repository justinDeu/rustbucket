-- The phase 2 components on their own: Menu, Confirm, Tree, Markdown and
-- KeyHints. A component's render is a function of its area, so none of
-- these needs a window.

-- The text of a line node, or of the rows of a stack of them.
local ROWS = [[
local function line_text(node)
  if node.kind == "line" then
    local parts = {}
    for i, s in ipairs(node.spans) do parts[i] = s.text end
    return table.concat(parts)
  elseif node.kind == "text" then
    return node.text
  elseif node.kind == "vstack" or node.kind == "hstack" then
    local out = {}
    for _, child in ipairs(node.children) do
      local t = line_text(child)
      if type(t) == "table" then for _, r in ipairs(t) do out[#out + 1] = r end else out[#out + 1] = t end
    end
    return out
  elseif node.kind == "spacer" then
    return ""
  end
  return "<" .. tostring(node.kind) .. ">"
end
local function rows(node)
  local t = line_text(node)
  return type(t) == "table" and t or { t }
end
local function area(w, h) return { area = { width = w, height = h } } end
]]

local function vm()
  local u = rb.test.ui()
  return function(source)
    return u:eval("local kit = rb.ui.kit\nlocal text = kit.text\n" .. ROWS .. source)
  end, u
end

describe("kit.Menu", function()
  it("makes items from strings and Menu.item, with the hotkey at the right edge", function()
    local k = vm()
    assert.same(k([[
      local m = kit.Menu.new({ items = {
        "plain",
        kit.Menu.item("Open", { key = "o", desc = "here" }),
        kit.Menu.separator(),
        kit.Menu.item("Delete", { key = "<C-d>" }),
      } })
      local r = rows(m:render(area(24, 4)))
      local out = {}
      for i, row in ipairs(r) do out[i] = (row:gsub("%s+$", "")) end
      return out
    ]]), { "▌ plain", "  Open  here          o", "────────────────────────", "  Delete            C-d" })
  end)

  it("picks an item by its hotkey and hands the submit result on", function()
    local k = vm()
    assert.same(k([[
      local m = kit.Menu.new({ items = { kit.Menu.item("a", { key = "x", value = 1 }), kit.Menu.item("b", { key = "y", value = 2 }) } })
      local got
      m:on("submit", function(_, item, ctx) got = item.value return { kind = "notice", text = "picked " .. item.value } end)
      local keys = m:keys()
      local result = keys.y({})
      return { got, result.text, m:selected().value, type(keys.x) }
    ]]), { 2, "picked 2", 2, "function" })
  end)
end)

describe("kit.Confirm", function()
  it("parses & hotkeys, && and a missing one; only ASCII changes case", function()
    local k = vm()
    assert.same(k([[
      local a = kit.Confirm.parse("&Yes")
      local b = kit.Confirm.parse("Save && &quit")
      local c = kit.Confirm.parse("Later")
      local d = kit.Confirm.parse("&Écrire")
      return { a.label, a.key, a.at, b.label, b.key, b.at, c.label, tostring(c.key), d.label, d.key }
    ]]), { "Yes", "y", 1, "Save & quit", "q", 8, "Later", "nil", "Écrire", "É" })
  end)

  it("draws the message over the buttons, the default lit", function()
    local k = vm()
    assert.same(k([[
      local c = kit.Confirm.new({ message = "Delete it?", choices = { "&Delete", "&Keep" }, default = 2 })
      local node = c:render(area(30, 5))
      local r = rows(node)
      local b = node.children[#node.children]
      local lit
      for _, s in ipairs(b.spans) do if s.text == "eep" then lit = s.style end end
      return { r[1], r[2], r[3], lit }
    ]]), { "Delete it?", "", " Delete    Keep ", "ui.list.selected" })
  end)

  it("chooses by hotkey in either case, by Enter on the cursor, and moves round", function()
    local k = vm()
    assert.same(k([[
      local c = kit.Confirm.new({ choices = { "&Yes", "&No", "&Cancel" } })
      local got = {}
      c:on("choose", function(_, i, label) got[#got + 1] = i .. label end)
      local keys = c:keys()
      keys.n({})
      keys.Y({})
      c:action("next")
      c:action("next")
      c:action("next")
      c:action("submit")
      c:action("prev")
      c:action("submit")
      return got
    ]]), { "2No", "1Yes", "1Yes", "3Cancel" })
  end)

  it("starts on no choice with default false, so Enter does nothing", function()
    local k = vm()
    assert.same(k([[
      local c = kit.Confirm.new({ choices = { "&Yes", "&No" }, default = false })
      local got = 0
      c:on("choose", function() got = got + 1 end)
      c:action("submit")
      local before = got
      c:action("next")
      c:action("submit")
      return { before, got, c.index }
    ]]), { 0, 1, 1 })
  end)
end)

describe("kit.Tree", function()
  local NODES = [[
    local nodes = {
      { id = "a", text = "a", open = true, children = {
        { id = "a1", text = "a1" },
        { id = "a2", text = "a2", children = { { id = "a2x", text = "a2x" } } },
      } },
      { id = "b", text = "b", children = true },
    }
    local loads = 0
    local t = kit.Tree.new({ nodes = nodes, children = function(node)
      loads = loads + 1
      return { { id = node.id .. "1", text = node.id .. " child" } }
    end })
    local function shown()
      local out = {}
      for i, row in ipairs(rows(t:render(area(20, 10)))) do out[i] = (row:gsub("%s+$", "")) end
      return out
    end
  ]]

  it("flattens what is open, with guides and open marks", function()
    local k = vm()
    assert.same(k(NODES .. "return shown()"), { "▌ ▾ a", "  ├   a1", "  └ ▸ a2", "  ▸ b" })
  end)

  it("opens and closes by id, loads lazy children once and keeps the cursor", function()
    local k = vm()
    assert.same(k(NODES .. [[
      local heard = {}
      t:on("toggle", function(_, node, open) heard[#heard + 1] = node.id .. tostring(open) end)
      t:select("b")
      t:action("expand")
      local opened = shown()
      t:action("collapse")
      t:action("expand")
      t:action("collapse")
      local cursor = t:node().id
      t:select("a2")
      t:action("submit")
      return { opened[5], loads, cursor, heard, t:is_open("a2"), shown()[4] }
    ]]), { "  └   b child", 1, "b", { "btrue", "bfalse", "btrue", "bfalse", "a2true" }, true, "    └   a2x" })
  end)

  it("submits a leaf on Enter and goes to the parent on collapse", function()
    local k = vm()
    assert.same(k(NODES .. [[
      local got
      t:on("submit", function(_, node) got = node.id end)
      t:select("a1")
      t:action("submit")
      t:action("collapse")
      return { got, t:node().id }
    ]]), { "a1", "a" })
  end)

  it("keeps the open state when the nodes are replaced", function()
    local k = vm()
    assert.same(k(NODES .. [[
      t:toggle("a2", true)
      t:set_nodes({ { id = "a", text = "A", children = { { id = "a2", text = "A2", children = { { id = "z", text = "z" } } } } } })
      return shown()
    ]]), { "  ▾ A", "▌ └ ▾ A2", "    └   z" })
  end)
end)

describe("kit.Markdown", function()
  it("lays the text out through rb.ui.markdown.rows once per width", function()
    local k = vm()
    assert.same(k([[
      local calls = 0
      local real = rb.ui.markdown.rows
      rb.ui.markdown.rows = function(s, w) calls = calls + 1 return real(s, w) end
      local md = kit.Markdown.new({ text = "# Title\n\nbody text" })
      local first = rows(md:render(area(30, 10)))
      md:render(area(30, 10))
      md:set_text("# Title\n\nbody text")
      md:render(area(30, 10))
      local after_same = calls
      md:render(area(31, 10))
      md:set_text("other")
      local other = rows(md:render(area(31, 10)))
      rb.ui.markdown.rows = real
      return { first[1]:find("Title", 1, true) ~= nil, after_same, calls, other[1] }
    ]]), { true, 1, 3, "other" })
  end)

  it("lays its rows out again after a theme change", function()
    local k = vm()
    assert.same(k([[
      local calls = 0
      local real = rb.ui.markdown.rows
      rb.ui.markdown.rows = function(s, w) calls = calls + 1 return real(s, w) end
      local md = kit.Markdown.new({ text = "# Title\n\nbody text" })
      md:render(area(30, 10))
      md:render(area(30, 10))
      local steady = calls
      local before = rb.ui.theme.generation()
      rb.ui.theme.set_theme("one-light")
      local after = rows(md:render(area(30, 10)))
      rb.ui.markdown.rows = real
      return { steady, calls, rb.ui.theme.generation() > before, after[1]:find("Title", 1, true) ~= nil }
    ]]), { 1, 2, true, true })
  end)

  it("scrolls with the kit actions", function()
    local k = vm()
    assert.same(k([[
      local lines = {}
      for i = 1, 40 do lines[i] = "line " .. i end
      local md = kit.Markdown.new({ text = table.concat(lines, "\n\n") })
      local top = rows(md:render(area(30, 5)).children[1])
      md:action("last")
      local bottom = rows(md:render(area(30, 5)).children[1])
      return { top[1], bottom[#bottom] }
    ]]), { "line 1", "line 40" })
  end)
end)

describe("kit.KeyHints", function()
  it("draws a keys table as a row with the footer's groups", function()
    local k = vm()
    assert.equal(k([[
      local h = kit.KeyHints.new({ keys = { j = { "next", desc = "move" }, k = { "prev", desc = "move" }, q = { "close", desc = "close" } } })
      return rows(h:render(area(60, 1)))[1]
    ]]), "j/k move  q close")
  end)

  it("draws keys.pending rows as a column, groups lit, the rest counted", function()
    local k = vm()
    assert.same(k([[
      local h = kit.KeyHints.new({ layout = "column", max_rows = 2, rows = {
        { key = "a", desc = "Alpha" }, { key = "g", more = 2 }, { key = "z", action = "zap" },
      } })
      local node = h:render(area(30, 5))
      return { rows(node), node.children[2].spans[2].style, h:preferred_width() }
    ]]), { { "a  Alpha", "g  +2 keys", "… 1 more" }, "ui.accent", 10 })
  end)
end)

describe("kit.Input", function()
  it("renders an input node with its fields and the kit styles, once", function()
    local k = vm()
    assert.same(k([[
      local i = kit.Input.new({ id = "name", prompt = "› ", placeholder = "a name", history = "names", secret = true })
      local a = i:render(area(30, 1))
      local b = i:render(area(40, 1))
      return { a.kind, a.id, a.prompt, a.placeholder, a.history, a.secret, a.style, a.prompt_style, a.placeholder_style, rawequal(a, b) }
    ]]), { "input", "name", "› ", "a name", "names", true, "ui.input", "ui.input.prompt", "ui.input.placeholder", true })
  end)

  it("refuses a bad id", function()
    local k = vm()
    assert.errors(function() k([[kit.Input.new({ id = "" })]]) end, "kit.Input: id must be")
  end)

  it("hands host events to the input with the event's id and returns the result", function()
    local k = vm()
    assert.same(k([[
      local heard = {}
      local a = kit.Input.new({ id = "a", on_change = function(v) heard[#heard + 1] = "hook " .. v end })
      local b = kit.Input.new({ id = "b" })
      a:on("change", function(_, v) heard[#heard + 1] = "a " .. v end)
      b:on("submit", function(_, v) return { kind = "notice", text = "b " .. v } end)
      local layout = kit.layout.col({ a, b })
      local on_input = kit.Input.dispatcher(function() return layout end, function(_, ev) heard[#heard + 1] = "user " .. ev.id end)
      on_input({}, { id = "a", kind = "change", value = "x", cursor = 1 })
      local result = on_input({}, { id = "b", kind = "submit", value = "y", cursor = 1 })
      return { heard, result.text }
    ]]), { { "hook x", "a x", "user a", "user b" }, "b y" })
  end)

  it("reads and sets the value through rb.ui.field once mounted, and the default before", function()
    local k = vm()
    assert.same(k([[
      local store = {}
      rb.ui.field = {
        get = function(owner, id) return store[owner .. id] end,
        set = function(owner, id, value, cursor) store[owner .. id] = { value = value, cursor = cursor or #value } end,
      }
      local i = kit.Input.new({ id = "q", default = "start" })
      local before = i:value()
      i:set_value("seed")
      local seeded = i:render(area(10, 1)).default
      local holder = kit.Component:extend("Holder")
      local h = holder.new()
      h._is_window = true
      h.id = 7
      h.render = function() return {} end
      h:adopt(i)
      i:set_value("typed")
      return { before, seeded, i:value(), i:cursor(), store["7q"].value }
    ]]), { "start", "seed", "typed", 5, "typed" })
  end)
end)

describe("kit.Prompt", function()
  -- The host has no input node yet in a plain UI: catch the spec instead.
  local STUB = [[
    _G.OPENED = {}
    rb.ui.win.open = function(spec) table.insert(_G.OPENED, spec) return 1 end
    rb.ui.win.close = function() end
  ]]

  it("opens a dialog with one input and hands the value over on submit", function()
    local k = vm()
    assert.same(k(STUB .. [[
      local got = {}
      local p = rb.ui.prompt({ prompt = "Rename to", default = "old" }, function(value, ctx)
        got[#got + 1] = tostring(value)
        return { kind = "notice", text = "renamed" }
      end)
      local spec = _G.OPENED[1]
      local node = spec.render({ area = { width = 50, height = 1 } })
      local result = spec.on_input({}, { id = "prompt", kind = "submit", value = "new", cursor = 3 })
      spec.on_close({})
      return { spec.title, node.kind, node.default, type(spec.on_input), result.text, got, p:is_mounted() }
    ]]), { "Rename to", "input", "old", "function", "renamed", { "new" }, false })
  end)

  it("hands over nil when the window closes without a value", function()
    local k = vm()
    assert.same(k(STUB .. [[
      local got = {}
      rb.ui.prompt({}, function(value) got[#got + 1] = tostring(value) end)
      local spec = _G.OPENED[1]
      spec.on_input({}, { id = "prompt", kind = "cancel", value = "x", cursor = 1 })
      spec.on_close({})
      return got
    ]]), { "nil" })
  end)

  it("names itself in an error for a bad call", function()
    local k = vm()
    assert.errors(function() k("rb.ui.prompt({})") end, "rb.ui.prompt: on_done must be a function")
  end)
end)
