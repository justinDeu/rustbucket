-- The flat entry points (rb.ui.confirm, rb.ui.select), the clue box and
-- kit.panel, in a UI with windows.

local function ui(init)
  return rb.test.ui({ size = { width = 100, height = 30 }, files = { ["init.lua"] = init or "" } })
end

local function screen(u)
  return table.concat(u:text(), "\n")
end

local function has(u, s)
  return screen(u):find(s, 1, true) ~= nil
end

describe("rb.ui.confirm", function()
  it("asks in a dialog, picks by hotkey and hands the result to the host", function()
    local u = ui()
    u:eval([[
      _G.GOT = nil
      rb.ui.confirm({ title = "Restart", message = "Running turns end.", choices = { "&Restart", "&Keep" }, default = 2 },
        function(index, ctx)
          _G.GOT = { index, type(ctx) }
          return { kind = "notice", text = "chose " .. tostring(index) }
        end)
    ]])
    assert.truthy(has(u, "Restart"))
    assert.truthy(has(u, "Running turns end."))
    assert.truthy(has(u, " Keep "))
    u:press("r")
    assert.same(u:eval("return _G.GOT"), { 1, "table" })
    assert.truthy(has(u, "chose 1"), screen(u))
    assert.falsy(has(u, "Running turns end."))
  end)

  it("picks the default on Enter and moves with the arrows", function()
    local u = ui()
    u:eval([[
      _G.GOT = {}
      local function ask() rb.ui.confirm({ message = "go?", choices = { "&Yes", "&No" }, default = 2 }, function(i) table.insert(_G.GOT, i or 0) end) end
      _G.ASK = ask
      ask()
    ]])
    u:press("<CR>")
    u:eval("_G.ASK()")
    u:press("<Left>")
    u:press("<CR>")
    assert.same(u:eval("return _G.GOT"), { 2, 1 })
  end)

  it("lets the arrows choose a column button or cancel once", function()
    local u = ui()
    u:eval([[
      _G.GOT = {}
      function _G.ASK()
        rb.ui.confirm({ layout = "column", cancel = "Cancel", default = false },
          function(i) table.insert(_G.GOT, i or 0) end)
      end
      _G.ASK()
    ]])
    u:press("<Down>")
    u:press("<CR>")
    u:eval("_G.ASK()")
    u:press("<Up>")
    u:press("<CR>")
    assert.same(u:eval("return _G.GOT"), { 1, 0 })
  end)

  it("calls back with nil when Esc closes it, and once only", function()
    local u = ui()
    u:eval([[
      _G.GOT = {}
      rb.ui.confirm({ message = "go?" }, function(i) table.insert(_G.GOT, tostring(i)) end)
    ]])
    u:press("<Esc>")
    assert.same(u:eval("return _G.GOT"), { "nil" })
    assert.falsy(has(u, "go?"))
  end)

  it("is the function users replace, as vim.ui.select", function()
    local u = ui([[
      rb.ui.confirm = function(opts, on_choice) _G.ASKED = opts.message return on_choice(1, {}) end
    ]])
    u:eval([[_G.R = nil rb.ui.confirm({ message = "mine" }, function(i) _G.R = i end)]])
    assert.same(u:eval("return { _G.ASKED, _G.R }"), { "mine", 1 })
  end)

  it("names itself in an error for a bad call", function()
    local u = ui()
    assert.errors(function() u:eval("rb.ui.confirm('nope')") end, "rb.ui.confirm: opts must be a table")
  end)
end)

describe("rb.ui.select", function()
  it("opens a menu for a short list, numbered, and chooses by number", function()
    local u = ui()
    u:eval([[
      _G.GOT = nil
      rb.ui.select({ "tabs", { name = "spaces" } }, { prompt = "Indent with" }, function(item, index, ctx)
        _G.GOT = { type(item) == "table" and item.name or item, index }
        return { kind = "notice", text = "indent set" }
      end)
    ]])
    local text = screen(u)
    assert.truthy(text:find("Indent with", 1, true), text)
    assert.truthy(text:find("tabs", 1, true))
    assert.truthy(text:find("spaces", 1, true))
    u:press("2")
    assert.same(u:eval("return _G.GOT"), { "spaces", 2 })
    assert.truthy(has(u, "indent set"))
  end)

  it("moves and chooses with Enter, and cancels with nil", function()
    local u = ui()
    u:eval([[
      _G.GOT = {}
      _G.ASK = function()
        rb.ui.select({ "a", "b", "c" }, { format_item = function(s) return "item " .. s end }, function(item, index)
          table.insert(_G.GOT, tostring(item) .. ":" .. tostring(index))
        end)
      end
      _G.ASK()
    ]])
    assert.truthy(has(u, "item b"))
    u:press("j")
    u:press("<CR>")
    u:eval("_G.ASK()")
    u:press("q")
    assert.same(u:eval("return _G.GOT"), { "b:2", "nil:nil" })
  end)

  it("opens the native picker for a long list and filters there", function()
    local u = ui()
    u:eval([[
      _G.GOT = nil
      local items = {}
      for i = 1, 40 do items[i] = "choice " .. i end
      rb.ui.select(items, { prompt = "Pick" }, function(item, index) _G.GOT = { item, index } end)
    ]])
    for _, c in ipairs({ "3", "7" }) do
      u:press(c)
    end
    u:press("<CR>")
    assert.same(u:eval("return _G.GOT"), { "choice 37", 37 })
  end)
end)

describe("rb.ui.kit.clue", function()
  local CHORDS = [[
    rb.ui.keymap.set('insert', '<C-x>a', 'noop', { desc = 'Alpha thing' })
    rb.ui.keymap.set('insert', '<C-x>g1', 'noop', { desc = 'Gamma one' })
    rb.ui.keymap.set('insert', '<C-x>g2', 'noop', { desc = 'Gamma two' })
    rb.ui.on("keys.pending", function(ctx) rb.ui.kit.clue.show(ctx) end)
    rb.ui.on("keys.done", function() rb.ui.kit.clue.hide() end)
  ]]

  it("lists the keys that follow in a window at the bottom right that takes no keys", function()
    local u = ui(CHORDS)
    u:press("<C-x>")
    u:advance(400)
    local text = screen(u)
    assert.truthy(text:find("Alpha thing", 1, true), text)
    assert.truthy(text:find("+2 keys", 1, true), text)
    local info = u:eval([[
      local w = rb.ui.kit.clue.win:info()
      local s = rb.ui.screen()
      return { w.focusable, w.rect.x + w.rect.width, w.rect.y + w.rect.height, s.width, s.height, rb.ui.focus.get().kind }
    ]])
    assert.same({ info[1], info[2], info[3], info[6] }, { false, info[4] - 1, info[5] - 1, "input" })
    u:press("g")
    text = screen(u)
    assert.truthy(text:find("Gamma two", 1, true), text)
    assert.falsy(text:find("Alpha thing", 1, true))
    u:press("1")
    assert.falsy(has(u, "Gamma two"))
    assert.equal(u:eval("return rb.ui.kit.clue.visible()"), false)
  end)
end)

describe("rb.ui.kit.panel", function()
  local PANEL = [[
    local kit = rb.ui.kit
    _G.RENDERS = 0
    _G.PICKED = nil
    local list = kit.List.new({ items = { { id = "a", text = "alpha" }, { id = "b", text = "beta" } } })
    local render = list.render
    list.render = function(self, ctx) _G.RENDERS = _G.RENDERS + 1 return render(self, ctx) end
    list:on("submit", function(_, item) _G.PICKED = item.id end)
    _G.PANEL = kit.panel("kit_demo", list)
    rb.ui.layout.register("demo", { root = { direction = "vertical", children = {
      { panel = "kit_demo", height = 4 },
      { panel = "transcript", grow = 1 },
      { panel = "input", height = 3 },
    } } })
    rb.ui.layout.activate("demo")
  ]]

  it("draws the component, binds its keys in the panel's context and renders only on change", function()
    local u = ui(PANEL)
    local text = screen(u)
    assert.truthy(text:find("alpha", 1, true), text)
    local first = u:eval("return _G.RENDERS")
    screen(u)
    screen(u)
    assert.equal(u:eval("return _G.RENDERS"), first, "no change, no render")
    u:eval("rb.ui.focus.panel('kit_demo')")
    u:press("j")
    u:press("<CR>")
    assert.equal(u:eval("return _G.PICKED"), "b")
    assert.truthy(u:eval("return _G.RENDERS") > first)
    u:press("q")
    assert.equal(u:eval("return rb.ui.focus.get().kind"), "input")
  end)

  it("rebinds when the items' hotkeys change: a new key fires, a removed one no longer does", function()
    local u = ui([[
      local kit = rb.ui.kit
      _G.PICKED = nil
      _G.MENU = kit.Menu.new({ items = {
        kit.Menu.item("Alpha", { key = "a", value = "alpha" }),
        kit.Menu.item("Beta", { key = "b", value = "beta" }),
      } })
      _G.MENU:on("submit", function(_, item) _G.PICKED = item.value end)
      kit.panel("kit_menu", _G.MENU)
      rb.ui.layout.register("demo", { root = { direction = "vertical", children = {
        { panel = "kit_menu", height = 4 },
        { panel = "transcript", grow = 1 },
        { panel = "input", height = 3 },
      } } })
      rb.ui.layout.activate("demo")
    ]])
    u:eval("rb.ui.focus.panel('kit_menu')")
    assert.truthy(has(u, "Alpha"))
    u:press("a")
    assert.equal(u:eval("return _G.PICKED"), "alpha")
    -- After the mount, the items trade a hotkey: `a` goes, `c` comes.
    u:eval([[
      _G.MENU:set_items({
        rb.ui.kit.Menu.item("Beta", { key = "b", value = "beta" }),
        rb.ui.kit.Menu.item("Gamma", { key = "c", value = "gamma" }),
      })
    ]])
    u:eval("_G.PICKED = nil")
    u:press("c")
    assert.equal(u:eval("return _G.PICKED"), "gamma", "the new hotkey fires")
    -- The hotkey that went is unbound again, so it is a printable key
    -- nothing binds in the panel: it hands the keyboard back to the input
    -- and is typed there instead of firing.
    u:eval("_G.PICKED = nil")
    u:press("a")
    assert.equal(u:eval("return _G.PICKED"), nil, "the removed hotkey no longer fires")
    assert.equal(u:eval("return rb.ui.focus.get().kind"), "input")
    assert.equal(u:eval("return rb.ui.input.get().text"), "a")
  end)
end)

describe("components in a window", function()
  it("a Menu picks by hotkey and its submit result reaches the host", function()
    local u = ui()
    u:eval([[
      local kit = rb.ui.kit
      local menu = kit.Menu.new({ items = { kit.Menu.item("Alpha", { key = "a" }), kit.Menu.item("Beta", { key = "b" }) } })
      menu:on("submit", function(_, item) return { kind = "notice", text = "menu " .. item.text } end)
      kit.Win.new({ style = "dialog", title = "menu", child = menu, redraw = "manual" }):mount()
    ]])
    assert.truthy(has(u, "Alpha"))
    u:press("b")
    assert.truthy(has(u, "menu Beta"), screen(u))
  end)

  it("a Tree opens with l, closes with h and submits a leaf on Enter", function()
    local u = ui()
    u:eval([[
      local kit = rb.ui.kit
      _G.GOT = nil
      local tree = kit.Tree.new({ nodes = {
        { id = "a", text = "branch", children = { { id = "a1", text = "leafy" } } },
      } })
      tree:on("submit", function(_, node) _G.GOT = node.id end)
      kit.Win.new({ style = "dialog", title = "tree", child = tree }):mount()
    ]])
    assert.falsy(has(u, "leafy"))
    u:press("l")
    assert.truthy(has(u, "leafy"), screen(u))
    u:press("j")
    u:press("<CR>")
    assert.equal(u:eval("return _G.GOT"), "a1")
    u:press("h")
    u:press("h")
    assert.falsy(has(u, "leafy"))
  end)

  it("Markdown draws its text and scrolls", function()
    local u = ui()
    u:eval([[
      local lines = { "# Heading" }
      for i = 1, 60 do lines[#lines + 1] = "para " .. i end
      rb.ui.kit.Win.new({ style = "float", title = "md", child = rb.ui.kit.Markdown.new({ text = table.concat(lines, "\n\n") }) }):mount()
    ]])
    assert.truthy(has(u, "Heading"))
    assert.falsy(has(u, "para 60"))
    u:press("G")
    assert.truthy(has(u, "para 60"), screen(u))
  end)
end)

describe("rb.ui.prompt", function()
  it("types into the host field, submits on Enter and hands the result to the host", function()
    local u = ui()
    u:eval([[
      _G.GOT = nil
      rb.ui.prompt({ prompt = "Rename to", default = "old", history = "spec.kit.rename" }, function(value, ctx)
        _G.GOT = value
        return { kind = "notice", text = "renamed to " .. tostring(value) }
      end)
    ]])
    assert.truthy(has(u, "Rename to"))
    assert.truthy(has(u, "❯ old"), screen(u))
    u:press("<C-u>")
    u:press("n")
    u:press("e")
    u:press("w")
    u:paste(" one")
    u:press("<CR>")
    assert.equal(u:eval("return _G.GOT"), "new one")
    assert.truthy(has(u, "renamed to new one"), screen(u))
    assert.equal(u:eval("return #rb.ui.win.list()"), 0)
  end)

  it("hands over nil on Esc, once", function()
    local u = ui()
    u:eval([[
      _G.GOT = {}
      rb.ui.prompt({ placeholder = "say" }, function(value) table.insert(_G.GOT, tostring(value)) end)
    ]])
    assert.truthy(has(u, "say"))
    u:press("x")
    u:press("<Esc>")
    assert.same(u:eval("return _G.GOT"), { "nil" })
  end)
end)

describe("kit.Input in a window", function()
  it("hears change and submit, and reads and sets the host value", function()
    local u = ui()
    u:eval([[
      local kit = rb.ui.kit
      _G.HEARD = {}
      _G.IN = kit.Input.new({ id = "q", prompt = "> ", on_change = function(v) table.insert(_G.HEARD, v) end })
      _G.IN:on("submit", function(_, v) table.insert(_G.HEARD, "submit " .. v) _G.IN:clear() end)
      kit.Win.new({ title = "field", width = 40, child = _G.IN, default_keys = false }):mount()
    ]])
    u:press("a")
    u:press("b")
    assert.equal(u:eval("return _G.IN:value()"), "ab")
    u:press("<CR>")
    assert.same(u:eval("return { _G.HEARD, _G.IN:value() }"), { { "a", "ab", "submit ab" }, "" })
    u:eval("_G.IN:set_value('seeded')")
    assert.truthy(has(u, "> seeded"), screen(u))
  end)
end)

describe("the kit's default groups", function()
  it("lose to a theme's own style, and a user group wins over both", function()
    local u = ui([[
      rb.ui.theme.register("bare", { palette = { bg = "#000000", fg = "#ffffff" }, styles = { ["ui.border"] = { fg = "#123456" } } })
      rb.ui.hl.set("ui.list.selected", { link = "ui.picker.border" })
    ]])
    assert.same(u:eval([[
      rb.ui.theme.set_theme("bare")
      return {
        rb.ui.hl.inspect("ui.border").layer,
        rb.ui.hl.inspect("ui.list.item").layer,
        rb.ui.hl.inspect("ui.list.selected").layer,
        rb.ui.hl.inspect("ui.list.selected").link_chain,
      }
    ]]), {
      "theme",
      "default",
      "user",
      { "ui.list.selected", "ui.picker.border" },
    })
  end)
end)
