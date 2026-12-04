-- Key hints: after a chord's first key, the keys that can follow, once the
-- delay passes with no key.

local function joined(rows)
  return table.concat(rows, "\n")
end

local CHORDS = [[
  rb.ui.keymap.set('insert', '<C-x>a', 'noop', { desc = 'Alpha thing' })
  rb.ui.keymap.set('insert', '<C-x>b', 'noop', { desc = 'Beta thing' })
  rb.ui.keymap.set('insert', '<C-x>g1', 'noop', { desc = 'Gamma one' })
  rb.ui.keymap.set('insert', '<C-x>g2', 'noop', { desc = 'Gamma two' })
]]

local function ui(extra)
  return rb.test.ui({
    size = { width = 100, height = 30 },
    files = { ["init.lua"] = CHORDS .. (extra or "") },
  })
end

local READ = [[
  rb.ui.action.register('t.done', function() rb.ui.input.set('done') end)
  rb.ui.keymap.set('insert', 'za', 't.done', { desc = 'Done thing' })
]]

describe("key hints", function()
  it("keep the chord alive while they are up", function()
    local u = ui(READ)
    u:press("z")
    u:advance(400)
    assert.matches(joined(u:text()), "Done thing")
    u:advance(5000)
    assert.matches(joined(u:text()), "Done thing", "the hints stay while a chord waits")
    u:press("a")
    assert.equal("done", u:eval("return rb.ui.input.get().text"))
    assert.falsy(joined(u:text()):find("Done thing", 1, true))
  end)

  it("let a chord with no hints expire after a second and drop what is left", function()
    local u = ui(READ .. "rb.opt.ui.key_hints = { enabled = true, delay_ms = 5000 }")
    u:press("z")
    u:advance(1100)
    u:advance(4000)
    assert.falsy(joined(u:text()):find("Done thing", 1, true), "no hints for a dead chord")
    u:press("a")
    assert.matches(joined(u:text()), "❯ a", "the prefix was gone, so a is a letter")
  end)

  it("are not armed by a paste in the middle of a chord", function()
    local u = ui()
    u:press("<C-x>")
    u:paste("x")
    u:advance(1000)
    assert.falsy(joined(u:text()):find("Alpha thing", 1, true))
  end)

  it("are not armed for the wrong mode when the mode changes mid-chord", function()
    local u = ui()
    u:press("<C-x>")
    u:eval("rb.ui.action.run('mode.normal')")
    u:advance(1)
    u:advance(1000)
    assert.falsy(joined(u:text()):find("Alpha thing", 1, true))
  end)

  it("show after the delay and not before", function()
    local u = ui()
    u:press("<C-x>")
    assert.falsy(joined(u:text()):find("Alpha thing", 1, true))
    u:advance(399)
    assert.falsy(joined(u:text()):find("Alpha thing", 1, true), "not before the delay")
    u:advance(1)
    local text = joined(u:text())
    assert.matches(text, "Alpha thing")
    assert.matches(text, "Beta thing")
    assert.matches(text, "<C%-x>")
    -- A chord that goes on lists as a group.
    assert.matches(text, "%+2 keys")
  end)

  it("go away when the chord ends", function()
    local u = ui()
    u:press("<C-x>")
    u:advance(400)
    assert.matches(joined(u:text()), "Alpha thing")
    u:press("a")
    assert.falsy(joined(u:text()):find("Alpha thing", 1, true))
    assert.equal("", u:eval("return rb.ui.input.get().text"), "the chord's keys went nowhere else")
  end)

  it("go away on a key that continues nothing", function()
    local u = ui()
    u:press("<C-x>")
    u:advance(400)
    u:press("<Esc>")
    assert.falsy(joined(u:text()):find("Alpha thing", 1, true))
  end)

  it("update at once for the next key of a longer chord", function()
    local u = ui()
    u:press("<C-x>")
    u:advance(400)
    u:press("g")
    local text = joined(u:text())
    assert.matches(text, "Gamma one")
    assert.matches(text, "Gamma two")
    assert.falsy(text:find("Alpha thing", 1, true))
  end)

  it("never come up before the delay when the chord ends first", function()
    local u = ui()
    u:press("<C-x>")
    u:advance(200)
    u:press("a")
    u:advance(1000)
    assert.falsy(joined(u:text()):find("Alpha thing", 1, true))
  end)

  it("take their delay from rb.opt.ui.key_hints", function()
    local u = ui("rb.opt.ui.key_hints = { enabled = true, delay_ms = 1000 }")
    u:press("<C-x>")
    u:advance(999)
    assert.falsy(joined(u:text()):find("Alpha thing", 1, true))
    u:advance(1)
    assert.matches(joined(u:text()), "Alpha thing")
  end)

  it("stay off when disabled", function()
    local u = ui("rb.opt.ui.key_hints = { enabled = false }")
    u:press("<C-x>")
    u:advance(5000)
    assert.falsy(joined(u:text()):find("Alpha thing", 1, true))
  end)

  it("reject a delay out of range", function()
    local u = ui("rb.opt.ui.key_hints = { delay_ms = 5 }")
    local found = false
    for _, d in ipairs(u:diagnostics()) do
      if tostring(d.message):find("key_hints", 1, true) then found = true end
    end
    assert.truthy(found)
  end)

  it("list nothing for a key that starts no chord", function()
    local u = ui()
    u:press("z")
    u:advance(5000)
    assert.falsy(joined(u:text()):find("Alpha thing", 1, true))
  end)
end)
