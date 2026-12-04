-- Kit windows on the host: the spec a Win hands to rb.ui.win, its keys,
-- footer, events and help screen.

-- Every spec rb.ui.win.open gets lands in _G.OPENED.
local CAPTURE = [[
_G.OPENED = {}
local open = rb.ui.win.open
rb.ui.win.open = function(spec) table.insert(_G.OPENED, spec) return open(spec) end
]]

local function ui(opts)
  opts = opts or {}
  opts.files = opts.files or {}
  opts.files["init.lua"] = CAPTURE .. (opts.files["init.lua"] or "")
  opts.size = opts.size or { width = 100, height = 30 }
  return rb.test.ui(opts)
end

local function screen(u)
  return table.concat(u:text(), "\n")
end

describe("kit.Win", function()
  it("opens a host window from its preset, rb.opt.ui.kit and its own fields", function()
    local u = ui({ files = { ["init.lua"] = 'rb.opt.ui.kit = { border = "double", title_pos = "center" }' } })
    assert.same(u:eval([[
      local w = rb.ui.kit.Win.new({ style = "dialog", title = "hello", width = 50, child = rb.ui.kit.Scroll.new({ rows = { "hi" } }) })
      w:mount()
      local spec = _G.OPENED[1]
      return { spec.width, spec.height, spec.border, spec.title_pos, spec.footer_pos, spec.backdrop, spec.title,
               type(spec.render), tostring(spec.style), tostring(spec.child), w:is_mounted(), type(w.id) }
    ]]), { 50, "fit", "double", "center", "right", 35, "hello", "function", "nil", "nil", true, "number" })
    assert.truthy(screen(u):find("hi", 1, true))
  end)

  it("turns kit actions into host keys, keeps host actions and drops what nothing handles", function()
    local u = ui()
    assert.same(u:eval([[
      local w = rb.ui.kit.Win.new({
        child = rb.ui.kit.Scroll.new({ rows = { "a" } }),
        keys = { x = "input.clear", ["<CR>"] = false, z = { "submit", desc = "pick" } },
      })
      w:mount()
      local keys = _G.OPENED[1].keys
      return { type(keys.j[1]), keys.j.desc, keys.q[1], keys.q.desc, keys.x, keys["<CR>"], type(keys.z[1]), keys["<Space>"] == nil }
    ]]), { "function", "move", "close", "close", "input.clear", false, "function", true })
  end)

  it("builds the footer from the keys that have a description", function()
    local u = ui()
    assert.equal(u:eval([[
      rb.ui.kit.Win.new({
        footer = "keys",
        child = rb.ui.kit.List.new({ items = { { text = "a" } } }),
        keys = { r = { function() end, desc = "reload" } },
      }):mount()
      local footer = _G.OPENED[1].footer
      local parts = {}
      for i, s in ipairs(footer.spans) do parts[i] = s.text end
      return table.concat(parts)
    ]]), "j/k move  gg/G top/bottom  enter open  r reload  ? keys  q close")
  end)

  it("routes keys to the component and hears its events", function()
    local u = ui()
    u:eval([[
      local list = rb.ui.kit.List.new({ items = { { id = "a", text = "alpha" }, { id = "b", text = "beta" } } })
      _G.PICKED = nil
      local w = rb.ui.kit.Win.new({ title = "pick", child = list })
      w:on("submit", function(_, item) _G.PICKED = item.id end)
      w:mount()
    ]])
    u:press("j")
    u:press("<CR>")
    assert.equal(u:eval("return _G.PICKED"), "b")
  end)

  it("fires close once however it closes, and mounts again", function()
    local u = ui()
    u:eval([[
      _G.CLOSED = 0
      _G.W = rb.ui.kit.Win.new({ child = rb.ui.kit.Scroll.new({ rows = { "x" } }), on_close = function() _G.CLOSED = _G.CLOSED + 10 end })
      _G.W:on("close", function() _G.CLOSED = _G.CLOSED + 1 end)
      _G.W:mount()
    ]])
    u:press("q")
    assert.same(u:eval("return { _G.CLOSED, _G.W:is_mounted() }"), { 11, false })
    u:eval("_G.W:mount() return nil")
    u:eval("_G.W:unmount() return nil")
    assert.same(u:eval("return { _G.CLOSED, _G.W:is_mounted(), #_G.OPENED }"), { 22, false, 2 })
  end)

  it("passes updates on and rebuilds the footer when the keys change", function()
    local u = ui()
    assert.same(u:eval([[
      local updates = {}
      local real = rb.ui.win.update
      rb.ui.win.update = function(id, patch) table.insert(updates, patch) return real(id, patch) end
      local w = rb.ui.kit.Win.new({ footer = "keys", child = rb.ui.kit.Scroll.new({ rows = { "x" } }), default_keys = false })
      w:mount()
      w:update({ title = "later" })
      w:update({ keys = { q = { "close", desc = "quit" } } })
      local f = updates[2].footer
      return { updates[1].title, tostring(updates[1].keys), f.spans[1].text .. f.spans[2].text, w.opts.title }
    ]]), { "later", "nil", "q quit", "later" })
  end)

  it("shows every key it takes on ?", function()
    local u = ui()
    u:eval([[
      rb.ui.kit.Win.new({ title = "k", child = rb.ui.kit.Scroll.new({ rows = { "content" } }) }):mount()
      return nil
    ]])
    u:press("?")
    local text = screen(u)
    assert.truthy(text:find("keys", 1, true), text)
    assert.truthy(text:find("half a page down", 1, true), text)
    assert.falsy(text:find("choose the item", 1, true), "a scroll view has no submit")
    u:press("?")
    assert.truthy(screen(u):find("content", 1, true))
  end)

  it("renders a component a render function returns", function()
    local u = ui()
    u:eval([[
      rb.ui.kit.Win.new({ render = function(self, ctx) return rb.ui.kit.text.line("width " .. ctx.area.width) end }):mount()
      return nil
    ]])
    assert.truthy(screen(u):find("width %d+"))
  end)

  it("names the z above every open window", function()
    local u = ui()
    assert.equal(u:eval("return rb.ui.kit.zindex()"), 50)
  end)
end)
