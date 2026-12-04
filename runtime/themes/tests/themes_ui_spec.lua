-- The bundled color themes.

local IDS = {
  "ayu-dark", "ayu-light", "ayu-mirage", "catppuccin-latte", "catppuccin-mocha", "cobalt2",
  "dark-plus", "dracula", "everforest-dark", "github-dark", "github-light", "gruvbox-dark",
  "gruvbox-light", "kanagawa-dragon", "material-palenight", "monokai", "monokai-spectrum",
  "night-owl", "nord", "oceanic-next", "one-dark", "one-light", "operator-mono-dark",
  "rose-pine", "rustbucket", "solarized-dark", "solarized-light", "tokyo-night",
  "tomorrow-night",
}

describe("the bundled themes", function()
  it("start with rustbucket in use", function()
    local u = rb.test.ui()
    assert.equal(u:eval("return rb.ui.theme.active()"), "rustbucket")
  end)

  it("each can be chosen by its id, with - or _", function()
    local u = rb.test.ui()
    for _, id in ipairs(IDS) do
      assert.equal(u:eval("rb.ui.theme.set_theme('" .. id .. "') return rb.ui.theme.active()"), id)
      local underscored = id:gsub("-", "_")
      assert.equal(
        u:eval("rb.ui.theme.set_theme('" .. underscored .. "') return rb.ui.theme.active()"),
        id
      )
    end
  end)

  it("name themselves in an error when one is not there", function()
    local u = rb.test.ui()
    assert.errors(function() u:eval("rb.ui.theme.set_theme('no-such-theme')") end, "no%-such%-theme")
  end)
end)

describe("the default option", function()
  it("selects the theme in use at start", function()
    local u = rb.test.ui({ opts = { themes = { default = "nord" } } })
    assert.equal(u:eval("return rb.ui.theme.active()"), "nord")
  end)

  it("loses to an init.lua UI callback that chooses another theme", function()
    local u = rb.test.ui({
      opts = { themes = { default = "nord" } },
      files = { ["init.lua"] = 'rb.ui.theme.set_theme("gruvbox-dark")' },
    })
    assert.equal(u:eval("return rb.ui.theme.active()"), "gruvbox-dark")
  end)

  it("is set from init.lua plugin declarations", function()
    local u = rb.test.ui({
      files = { ["init.lua"] = 'rb.opt.themes.default = "rose-pine"' },
    })
    assert.equal(u:eval("return rb.ui.theme.active()"), "rose-pine")
  end)
end)

describe("a theme of the user's", function()
  it("loads from lua/rb/ui/themes on the config path, with no require", function()
    local u = rb.test.ui({
      files = {
        ["lua/rb/ui/themes/dusk.lua"] = [[
          rb.ui.theme.register("dusk", { extends = "rustbucket", styles = { body = { fg = "#aabbcc" } } })
        ]],
      },
    })
    assert.equal(u:eval("rb.ui.theme.set_theme('dusk') return rb.ui.theme.active()"), "dusk")
  end)

  it("extends a bundled theme and fails when the parent is missing", function()
    local u = rb.test.ui()
    u:eval([[rb.ui.theme.register("kid", { extends = "rustbucket", styles = {} })]])
    assert.equal(u:eval("return #rb.ui.theme.list()"), #IDS + 1)
    assert.errors(function()
      u:eval([[rb.ui.theme.register("orphan", { extends = "nowhere", styles = {} })]])
    end, "nowhere")
  end)
end)
