-- The kit's components on their own: what each renders and how it moves.
-- None of these needs a window: a component's render is a function of its
-- area.

local function vm()
  local u = rb.test.ui()
  return function(source)
    return u:eval("local kit = rb.ui.kit\nlocal text = kit.text\n" .. source)
  end, u
end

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
  end
  return "<" .. tostring(node.kind) .. ">"
end
local function rows(node)
  local t = line_text(node)
  return type(t) == "table" and t or { t }
end
]]

describe("the kit namespace", function()
  it("loads its modules on first use and is the same table require gives", function()
    local k = vm()
    assert.equal(true, k("return rawget(rb.ui.kit, 'Scroll') == nil"))
    assert.equal(k("return kit.Scroll.name"), "Scroll")
    assert.equal(true, k("return rawget(rb.ui.kit, 'Scroll') == require('rb.ui.kit.scroll')"))
    assert.equal(true, k("return rb.ui.kit == require('rb.ui.kit')"))
    assert.equal(nil, k("return kit.Nope"))
  end)

  it("exposes the default keys for init.lua to patch", function()
    local k = vm()
    assert.equal(k("return kit.defaults.keys.q[1]"), "close")
    assert.equal(true, k("return kit.defaults.keys == require('rb.ui.kit.keys').defaults"))
  end)
end)

describe("kit classes", function()
  it("extend, know their ancestry and take a patched method", function()
    local k = vm()
    assert.same(k([[
      local Badge = kit.Component:extend("Badge")
      function Badge:init(opts) Badge.super.init(self, opts) self.label = opts.label end
      function Badge:render() return text.line({ text.badge(self.label, "warn") }) end
      local b = Badge.new({ label = "3" })
      local before = b:render().spans[1].text
      Badge.render = function() return text.line("patched") end
      return { b:is(kit.Component), b:is(kit.List), before, b:render().spans[1].text, tostring(b) }
    ]]), { true, false, " 3 ", "patched", "kit.Badge" })
  end)

  it("bubble events to the component that holds them, and a handle removes one", function()
    local k = vm()
    assert.same(k([[
      local heard = {}
      local scroll = kit.Scroll.new({ rows = { "a" } })
      local tabs = kit.Tabs.new({ tabs = { { id = "x", label = "X", component = scroll } } })
      local h = tabs:on("ping", function(_, n) heard[#heard + 1] = "tabs " .. n end)
      scroll:on("ping", function(_, n) heard[#heard + 1] = "scroll " .. n end)
      scroll:emit("ping", 1)
      h.remove()
      scroll:emit("ping", 2)
      return heard
    ]]), { "scroll 1", "tabs 1", "scroll 2" })
  end)
end)

describe("kit.text", function()
  it("measures, pads and cuts by cells, not codepoints", function()
    local k = vm()
    assert.same(k([[
      return { text.width("界界"), text.pad("界", 4) .. "|", text.pad("ab", 4, "right"), text.pad("ab", 5, "center") .. "|",
               text.pad("abcdef", 4), text.ellipsize("界界界", 5) }
    ]]), { 4, "界  |", "  ab", " ab  |", "abc…", "界界…" })
  end)

  it("builds a Line that is a node, and truncates and pads it", function()
    local k = vm()
    assert.same(k([[
      local l = text.line({ "ab", { text = "界界", style = "ui.accent" } })
      local cut = l:truncate(4)
      local padded = text.line("x"):pad(3, "ui.normal")
      return { l.kind, l:width(), cut:text(), cut.spans[2].style, padded:text(), padded:width(), text.is_line(l) }
    ]]), { "line", 6, "ab…", "ui.accent", "x  ", 3, true })
  end)

  it("wraps through the host with a hanging indent", function()
    local k = vm()
    assert.same(k(ROWS .. [[
      local out = {}
      for i, line in ipairs(text.wrap("one two three four", 9, { hang = 2 })) do out[i] = line:text() end
      return out
    ]]), { "one two", "  three", "  four" })
  end)

  it("draws a rule that fills the width it is painted at", function()
    local k = vm()
    assert.same(k([[
      local r = text.rule(nil, { text = "Usage" })
      return { r.fill, r.style, r.spans[1].text, r.spans[2].text, rb.ui.renderer.height(r, 30) }
    ]]), { "─", "ui.rule", "──", " Usage ", 1 })
  end)

  it("draws a rule with a label, and key/value rows in a column", function()
    local k = vm()
    assert.same(k(ROWS .. [[
      local rule = text.rule(20, { text = "context" }):text()
      local kv = rows(text.kv({ { "model", "glm-5.3" }, { "mode", nil }, { "folder", "/a/very/long/path/name" } }, { width = 20 }))
      return { rule, kv }
    ]]), {
      "── context ─────────",
      { "model   glm-5.3", "mode    —", "folder  /a/very/long", "        /path/name" },
    })
  end)
end)

describe("kit.Scroll", function()
  local SETUP = ROWS .. [[
    local lines = {}
    for i = 1, 30 do lines[i] = "row " .. i end
    local view = kit.Scroll.new({ rows = lines })
    local ctx = { area = { width = 20, height = 5 } }
    local function shown() return rows(view:render(ctx).children[1]) end
  ]]

  it("builds nodes for the rows in view only, with a scrollbar", function()
    local k = vm()
    assert.same(k(SETUP .. [[
      local node = view:render(ctx)
      return { node.kind, #node.children[1].children, shown(), node.constraints[2] }
    ]]), { "hstack", 5, { "row 1", "row 2", "row 3", "row 4", "row 5" }, "fixed:1" })
  end)

  it("moves with the kit actions and stays inside the rows", function()
    local k = vm()
    assert.same(k(SETUP .. [[
      view:render(ctx)
      local seen = {}
      view:action("next") seen[#seen + 1] = view.top
      view:action("page_down") seen[#seen + 1] = view.top
      view:action("scroll_half_down") seen[#seen + 1] = view.top
      view:action("last") seen[#seen + 1] = view.top
      view:action("next") seen[#seen + 1] = view.top
      view:action("first") seen[#seen + 1] = view.top
      view:action("prev") seen[#seen + 1] = view.top
      return seen
    ]]), { 1, 5, 7, 25, 25, 0, 0 })
  end)

  it("wraps long rows once per width and follows appended rows at the end", function()
    local k = vm()
    assert.same(k(ROWS .. [[
      local calls = 0
      local real = rb.ui.text.wrap
      rb.ui.text.wrap = function(...) calls = calls + 1 return real(...) end
      local view = kit.Scroll.new({ rows = { "alpha beta gamma delta", "x" }, follow = true, scrollbar = false })
      local ctx = { area = { width = 11, height = 3 } }
      local first = rows(view:render(ctx))
      view:render(ctx)
      local after_two = calls
      view:append({ "y", "z" })
      local followed = rows(view:render(ctx))
      rb.ui.text.wrap = real
      return { first, after_two, followed, view:info().at_end }
    ]]), { { "alpha beta", "gamma delta", "x" }, 2, { "x", "y", "z" }, true })
  end)

  it("keeps its rows while the width and the theme hold, and lays them out again after a theme change", function()
    local k = vm()
    assert.same(k([[
      local calls = 0
      local view = kit.Scroll.new({ rows = function(width)
        calls = calls + 1
        return { { text = "styled", style = "ui.warn" } }
      end, scrollbar = false })
      local ctx = { area = { width = 20, height = 5 } }
      view:render(ctx)
      view:render(ctx)
      local steady = calls
      local before = rb.ui.theme.generation()
      rb.ui.theme.set_theme("one-light")
      view:render(ctx)
      return { steady, calls, rb.ui.theme.generation() > before }
    ]]), { 1, 2, true })
  end)

  it("shows its empty text with no rows", function()
    local k = vm()
    assert.equal(k("return kit.Scroll.new({ empty = 'nothing' }):render({ area = { width = 10, height = 2 } }).text"), "nothing")
  end)
end)

describe("kit.List", function()
  local SETUP = ROWS .. [[
    local list = kit.List.new({ items = {
      { id = "a", text = "alpha", section = "Letters" },
      { id = "b", text = "beta", disabled = true, section = "Letters" },
      { id = "c", text = "gamma", detail = "third", section = "Letters" },
      { separator = true },
      { id = "d", text = "delta", hint = "d" },
    } })
    local ctx = { area = { width = 24, height = 6 } }
  ]]

  it("heads sections, marks the selection and skips what cannot be chosen", function()
    local k = vm()
    assert.same(k(SETUP .. [[
      local before = rows(list:render(ctx))
      list:action("next")
      local id = list:selected().id
      list:action("next")
      return { before, id, list:selected().id }
    ]]), {
      { "  Letters", "▌ alpha                 ", "  beta                  ", "  gamma  third          ",
        "────────────────────────", "  delta               d " },
      "c",
      "d",
    })
  end)

  it("keeps the selection on the same key when the items change", function()
    local k = vm()
    assert.same(k(SETUP .. [[
      list:select("c")
      list:set_items({ { id = "z", text = "zeta" }, { id = "c", text = "gamma" }, { id = "a", text = "alpha" } })
      local kept = list:selected().id
      list:set_items({ { id = "q", text = "q" }, { id = "r", text = "r" } })
      return { kept, list.cursor, list:selected().id }
    ]]), { "c", 2, "r" })
  end)

  it("emits change and submit, and hands over marked items in a multi list", function()
    local k = vm()
    assert.same(k([[
      local heard = {}
      local list = kit.List.new({ multi = true, items = { { id = 1, text = "one" }, { id = 2, text = "two" }, { id = 3, text = "three" } } })
      list:on("change", function(_, item) heard[#heard + 1] = "change " .. item.id end)
      list:on("submit", function(_, items) local ids = {} for i, it in ipairs(items) do ids[i] = it.id end heard[#heard + 1] = "submit " .. table.concat(ids, ",") end)
      list:action("toggle_mark")
      list:action("next")
      list:action("toggle_mark")
      list:action("submit")
      return heard
    ]]), { "change 2", "change 3", "submit 1,3" })
  end)

  it("wraps the cursor round the ends when asked", function()
    local k = vm()
    assert.equal(k([[
      local list = kit.List.new({ wrap_cursor = true, items = { { text = "a" }, { text = "b" } } })
      list:action("prev")
      return list:selected().text
    ]]), "b")
  end)

  it("builds rows for the visible part of a long list only", function()
    local k = vm()
    assert.same(k([[
      local items = {}
      for i = 1, 10000 do items[i] = { id = i, text = "item " .. i } end
      local list = kit.List.new({ items = items })
      local ctx = { area = { width = 30, height = 10 } }
      list:action("last")
      local node = list:render(ctx)
      return { #node.children[1].children, list.top, list:selected().id }
    ]]), { 10, 9990, 10000 })
  end)
end)

describe("kit.Tabs", function()
  it("switches tabs, routes actions to the active tab and draws badges", function()
    local k = vm()
    assert.same(k(ROWS .. [[
      local heard = {}
      local a = kit.Scroll.new({ rows = { "a1", "a2", "a3", "a4" } })
      local b = kit.List.new({ items = { { text = "b1" }, { text = "b2" } } })
      local tabs = kit.Tabs.new({ tabs = {
        { id = "a", label = "First", component = a },
        { id = "b", label = "Second", badge = 2, badge_level = "err", component = b },
      } })
      tabs:on("change", function(_, tab) heard[#heard + 1] = tab.id end)
      local ctx = { area = { width = 40, height = 6 } }
      local node = tabs:render(ctx)
      local header = rows(node.children[1])[1]
      local badge_style = node.children[1].spans[4].style
      tabs:action("tab_next")
      tabs:action("next")
      local picked = b:selected().text
      tabs:action("tab_1")
      tabs:action("next")
      return { header, badge_style, heard, picked, a.top, tabs:handles("submit"), tabs:handles("toggle_mark") }
    ]]), { "  First    Second  2   ", "ui.badge.err", { "b", "a" }, "b2", 1, true, true })
  end)

  it("draws an indicator under the active tab", function()
    local k = vm()
    assert.equal(k(ROWS .. [[
      local tabs = kit.Tabs.new({ active = "b", tabs = {
        { id = "a", label = "A", component = kit.Scroll.new({}) },
        { id = "b", label = "B", component = kit.Scroll.new({}) },
      } })
      return rows(tabs:render({ area = { width = 14, height = 2 } }))[2]
    ]]), "─────━━━━━────")
  end)
end)

describe("kit.Table", function()
  it("fits columns, aligns cells, sorts and shows the sort", function()
    local k = vm()
    assert.same(k(ROWS .. [[
      local t = kit.Table.new({
        columns = {
          { key = "name", title = "Name" },
          { key = "n", title = "N", align = "right", width = 4 },
          { key = "note", title = "Note", width = { grow = 1 } },
        },
        rows = { { name = "beta", n = 2, note = "second" }, { name = "alpha", n = 10, note = "first" } },
        sort = { key = "name" },
      })
      local out = rows(t:render({ area = { width = 24, height = 5 } }))
      t:sort_by("name")
      local flipped = rows(t:render({ area = { width = 24, height = 5 } }))[3]
      return { out, flipped }
    ]]), {
      { "Name ↑     N  Note      ", "────────────────────────", "alpha     10  first     ", "beta       2  second    " },
      "beta       2  second    ",
    })
  end)

  it("moves a cursor when selectable and scrolls when not", function()
    local k = vm()
    assert.same(k([[
      local rows = {}
      for i = 1, 20 do rows[i] = { id = i, v = i } end
      local plain = kit.Table.new({ columns = { { key = "v" } }, rows = rows })
      local pick = kit.Table.new({ selectable = true, columns = { { key = "v" } }, rows = rows })
      local ctx = { area = { width = 10, height = 6 } }
      plain:render(ctx) pick:render(ctx)
      plain:action("next") pick:action("next")
      return { plain.top, plain.cursor, pick.top, pick:selected().id }
    ]]), { 1, 1, 0, 2 })
  end)
end)

describe("kit.Gauge", function()
  it("fills by the share and takes the level color", function()
    local k = vm()
    assert.same(k([[
      local function bar(r) local spans = kit.gauge.bar(r, 10) local out = {} for i, s in ipairs(spans) do out[i] = { s.text, s.style } end return out end
      local line = kit.Gauge.new({ label = "ctx", ratio = 0.42, text = "84k/200k" }):render({ area = { width = 30 } })
      return { bar(0.5), bar(0.85)[1][2], bar(0.97)[1][2], bar(nil)[1][2], bar(0.01)[1][1], line:text(), kit.Gauge.new({ value = 5, max = 0 }):ratio() }
    ]]), {
      { { "━━━━━", "ui.gauge" }, { "━━━━━", "ui.gauge.track" } },
      "ui.gauge.warn",
      "ui.gauge.err",
      "ui.gauge.track",
      "━",
      "ctx  ━━━━━━━━━━━━━━━  84k/200k",
    })
  end)

  it("says unknown when it has no share", function()
    local k = vm()
    assert.matches(k("return kit.Gauge.new({ label = 'limit' }):render({ area = { width = 20 } }):text()"), "unknown$")
  end)
end)

describe("kit.Spinner", function()
  it("takes its frame from the one spinner clock and shows a check when stopped", function()
    local k = vm()
    assert.same(k([[
      local s = kit.Spinner.new({ label = "work" })
      local clock = s:clock()
      local frame = s:frame()
      local default = {
        "⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏",
      }
      local known = false
      for _, f in ipairs(default) do
        if f == frame then known = true end
      end
      s:stop()
      return { known, type(clock.interval_ms), s:render({}):text() }
    ]]), { true, "number", "✓ work" })
  end)

  it("follows the frames and the pace the option sets", function()
    local u = rb.test.ui({
      files = { ["init.lua"] = "rb.opt.ui.spinner = { frames = { 'a', 'b' }, interval_ms = 250 }" },
    })
    assert.same(u:eval([[
      local kit = rb.ui.kit
      local s = kit.Spinner.new({})
      local clock = s:clock()
      local known = clock.frame == "a" or clock.frame == "b"
      return { known, clock.interval_ms }
    ]]), { true, 250 })
  end)
end)

describe("kit.layout", function()
  it("sizes boxes by cells, percent, fit and grow", function()
    local k = vm()
    assert.same(k([[
      local l = kit.layout.col({
        text.line("title"),
        { size = 2, child = text.line("two") },
        { size = "50%", child = kit.Scroll.new({ rows = { "half" } }) },
        { size = { grow = 1 }, child = kit.Scroll.new({ rows = { "rest" } }) },
      })
      return l:render({ area = { width = 20, height = 10 } }).constraints
    ]]), { "fixed:1", "fixed:2", "fixed:5", "fixed:2" })
  end)

  it("hides, maximizes and moves the focus between boxes that take actions", function()
    local k = vm()
    assert.same(k([[
      local a = kit.List.new({ items = { { text = "a" }, { text = "b" } } })
      local b = kit.Scroll.new({ rows = { "x", "y", "z" } })
      local l = kit.layout.row({ { name = "a", child = a, size = 10 }, { name = "b", child = b } })
      local ctx = { area = { width = 30, height = 2 } }
      l:action("next")
      local first = a:selected().text
      l:action("focus_next")
      l:render(ctx)
      l:action("next")
      local scrolled = b.top
      l:toggle("a")
      local shown = #l:render(ctx).children
      l:toggle("a")
      l:maximize("b")
      local max = #l:render(ctx).children
      return { first, scrolled, b.focused, shown, max }
    ]]), { "b", 1, true, 1, 1 })
  end)

  it("puts a box with a border in a card with its title", function()
    local k = vm()
    assert.same(k([[
      local l = kit.layout.col({ { border = "rounded", title = "Jobs", size = 4, child = text.line("x") } })
      local card = l:render({ area = { width = 20, height = 4 } }).children[1]
      return { card.kind, card.title, card.border, card.style }
    ]]), { "card", "Jobs", "rounded", "ui.border" })
  end)
end)

describe("kit.keys", function()
  it("turns kit actions into functions and leaves out defaults nothing handles", function()
    local k = vm()
    assert.same(k([[
      local keys = require("rb.ui.kit.keys")
      local ran = {}
      local host = keys.host_keys(
        { j = { "next", desc = "move" }, ["<CR>"] = "submit", q = "close", x = "input.clear", y = false, z = "submit" },
        function(name) ran[#ran + 1] = name end,
        function(name) return name == "next" end,
        { y = true, z = true }
      )
      host.j[1]({})
      host.z({})
      return { type(host.j[1]), host.j.desc, host["<CR>"] == nil, host.q, host.x, host.y, ran }
    ]]), { "function", "move", true, "close", "input.clear", false, { "next", "submit" } })
  end)

  it("builds a footer with keys that share a description joined", function()
    local k = vm()
    assert.equal(k([[
      local keys = require("rb.ui.kit.keys")
      return keys.footer({ j = { "next", desc = "move" }, k = { "prev", desc = "move" }, q = { "close", desc = "close" },
        ["<Tab>"] = { "tab_next", desc = "tabs" }, ["<S-Tab>"] = { "tab_prev", desc = "tabs" }, x = "nothing" }):text()
    ]]), "j/k move  tab/S-tab tabs  q close")
  end)
end)

describe("rb.opt.ui.kit", function()
  it("defaults to rounded borders, the title left and the footer right", function()
    local k = vm()
    assert.same(k([[
      local c = kit.styles.config()
      return { c.border, c.title_pos, c.footer_pos, c.padding, c.backdrop }
    ]]), { "rounded", "left", "right", { 0, 1 } })
  end)

  it("is read from init.lua and wins over a preset's backdrop", function()
    local u = rb.test.ui({ files = { ["init.lua"] = 'rb.opt.ui.kit = { border = "double", backdrop = false, padding = { 1, 2 } }' } })
    assert.same(u:eval([[
      local d = rb.ui.kit.styles.resolve("dialog")
      return { d.border, d.backdrop, d.width, d.footer, d.padding }
    ]]), { "double", false, 76, "keys", { 1, 2 } })
  end)

  it("reads the options with no failing pcall, so a window open costs the frame nothing", function()
    local u = rb.test.ui({ files = { ["init.lua"] = 'rb.opt.ui.kit = { border = { "a", "b", "c", "d", "e", "f", "g", "h" } }' } })
    assert.same(u:eval([[
      local failed = 0
      local real = pcall
      pcall = function(...) local r = table.pack(real(...)) if not r[1] then failed = failed + 1 end return table.unpack(r, 1, r.n) end
      local c = rb.ui.kit.styles.config()
      rb.ui.kit.styles.resolve("dialog")
      pcall = real
      return { failed, #c.border, c.border[8], c.backdrop == nil }
    ]]), { 0, 8, "h", true })
  end)

  it("refuses a border it does not know", function()
    local u = rb.test.ui({ files = { ["init.lua"] = 'rb.opt.ui.kit = { border = "wavy" }' } })
    local found = false
    for _, d in ipairs(u:diagnostics()) do
      if tostring(d.message):find("ui.kit.border", 1, true) then
        found = true
      end
    end
    assert.equal(true, found)
  end)

  it("names the presets when a style is unknown", function()
    local k = vm()
    assert.errors(function() k("kit.styles.resolve('nope')") end, "dialog, dropdown, float")
  end)
end)
