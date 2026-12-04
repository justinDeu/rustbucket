-- The highlight layers of `rb.ui.hl`: the groups a plugin or the runtime
-- declares with `default = true`, the active theme's own, and the user's
-- overrides that survive a theme switch — and the `/highlight` command that
-- browses them.

local function joined(rows)
  return table.concat(rows, "\n")
end

local function ui(init)
  return rb.test.ui({ size = { width = 100, height = 30 }, files = { ["init.lua"] = init or "" } })
end

describe("rb.ui.hl", function()
  it("declares a plugin-style group as a default link, and the first default stands", function()
    local u = ui([[
      rb.ui.hl.set("mime.glyph", { default = true, link = "ui.border" })
      rb.ui.hl.set("mime.glyph", { default = true, fg = "#ff00ff", bold = true })
    ]])
    assert.same(
      { link = "ui.border" },
      u:eval([[return rb.ui.hl.get("mime.glyph", { link = true })]]))
    assert.equal("default", u:eval([[return rb.ui.hl.inspect("mime.glyph").layer]]))
    -- The link resolves through the target's layers: the theme's ui.border.
    assert.same(
      u:eval([[return rb.ui.hl.get("ui.border")]]),
      u:eval([[return rb.ui.hl.get("mime.glyph")]]))
    -- A user set shadows the default, and an empty spec clears back to it.
    u:eval([[rb.ui.hl.set("mime.glyph", { fg = "#00ffff" })]])
    assert.equal("#00ffff", u:eval([[return rb.ui.hl.get("mime.glyph").fg]]))
    u:eval([[rb.ui.hl.set("mime.glyph", {})]])
    assert.same(
      { link = "ui.border" },
      u:eval([[return rb.ui.hl.get("mime.glyph", { link = true })]]))
  end)

  it("keeps a user's group over every theme switch", function()
    local u = ui([[rb.ui.hl.set("ui.border", { fg = "#123456" })]])
    assert.equal("#123456", u:eval([[return rb.ui.hl.get("ui.border").fg]]))
    assert.equal("user", u:eval([[return rb.ui.hl.inspect("ui.border").layer]]))
    u:eval([[rb.ui.theme.set_theme("nord")]])
    assert.equal("#123456", u:eval([[return rb.ui.hl.get("ui.border").fg]]))
    assert.equal("user", u:eval([[return rb.ui.hl.inspect("ui.border").layer]]))
  end)

  it("keeps false and NONE as the clearings they are", function()
    local u = ui([[rb.ui.hl.set("diag.underline", { undercurl = true, sp = "#ff0000", fg = "#101010" })]])
    assert.same(
      { undercurl = true, sp = "#ff0000", fg = "#101010" },
      u:eval([[return rb.ui.hl.get("diag.underline")]]))
    -- A set replaces the entry: the clearings name what the new one holds.
    u:eval([[rb.ui.hl.set("diag.underline", { fg = "NONE", undercurl = false })]])
    assert.same(
      { undercurl = false, fg = "NONE" },
      u:eval([[return rb.ui.hl.get("diag.underline")]]))
  end)

  it("lists the groups of every layer, sorted", function()
    local u = ui([[rb.ui.hl.set("zzz.mine", { fg = "#010203" })]])
    local names = u:eval("return rb.ui.hl.list()")
    assert.truthy(#names > 50, "the theme's styles are among them")
    assert.equal("zzz.mine", names[#names])
    for i = 2, #names do
      assert.truthy(names[i - 1] < names[i], string.format("%s follows %s", names[i], names[i - 1]))
    end
  end)
end)

describe("the colorscheme event", function()
  it("fires after a theme switch with both theme names", function()
    local u = ui([[
      seen = {}
      rb.ui.on("colorscheme", function(ctx)
        seen[#seen + 1] = ctx.event .. ":" .. ctx.from .. ">" .. ctx.theme
      end)
    ]])
    local first = u:eval("return rb.ui.theme.active()")
    u:eval([[rb.ui.theme.set_theme("nord")]])
    assert.same({ "colorscheme:" .. first .. ">nord" }, u:eval("return seen"))
  end)

  it("does not fire for the theme the client starts with", function()
    local u = ui([[
      seen = {}
      rb.ui.on("colorscheme", function(ctx) seen[#seen + 1] = ctx.theme end)
    ]])
    u:eval("return rb.ui.theme.active()")
    assert.same({}, u:eval("return seen"))
  end)
end)

describe("/highlight", function()
  it("lists every group in its own style and filters as you type", function()
    local u = ui()
    u:command("/highlight")
    local screen = joined(u:text())
    assert.matches(screen, "Highlight groups")
    assert.matches(screen, "agents%.action%s+default", "a row shows the group and its layer")
    for ch in ("ui.border"):gmatch(".") do u:press(ch) end
    screen = joined(u:text())
    assert.matches(screen, "ui%.border%s+default")
    assert.falsy(screen:find("agents%.action", 1, true), "the filter dropped the others")
    u:press("<Enter>")
    assert.matches(joined(u:text()), "ui%.border")
  end)

  it("inspects one group as a notice", function()
    local u = ui()
    u:command("/highlight ui.border")
    local screen = joined(u:text())
    assert.matches(screen, "ui%.border")
    assert.matches(screen, "default layer")
  end)

  it("says when no layer defines the name", function()
    local u = ui()
    u:command("/highlight no.such.group")
    assert.matches(joined(u:text()), "No highlight group named no%.such%.group")
  end)
end)
