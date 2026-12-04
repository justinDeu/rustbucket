-- `/inspect`: the crosshair over the painted screen. A demo surface's hook
-- draws into a window; the float the crosshair opens names the hook under
-- the cell, its style's layer, and the surface that owns it. `/inspect
-- surfaces` lists every surface the machinery holds, and a hook that errors
-- leaves the built-in drawing underneath.

local demo_plugin = {
  ["plugins/demo/plugin.json"] = '{ "name": "demo", "version": "1.0.0" }',
  ["plugins/demo/ui/surface.lua"] = [[
    rb.ui.surface.define("demo", {
      version = 2,
      groups = { "part" },
      option = { prefix = "Z", tags = { "a", "b" } },
      hooks = {
        card = { class = "card", keys = { "shell", "grep" } },
        row = "row",
      },
      replace = true,
    })
    rb.ui.hook.set("demo.card", function(vm, ctx)
      local node = ctx.default()
      node.text = node.text .. ":plugin"
      return node
    end, { key = "shell" })
  ]],
}

local function joined(rows)
  return table.concat(rows, "\n")
end

-- The `/inspect surfaces` listing as one string, every row (the window shows
-- a screenful of them).
local function listing(u)
  return u:eval([[
    local lines = {}
    for _, row in ipairs(require("rb.ui.inspect").rows()) do
      local words = {}
      for _, span in ipairs(row) do
        words[#words + 1] = span.text
      end
      lines[#lines + 1] = table.concat(words)
    end
    return table.concat(lines, "\n")
  ]])
end

local function ui(init)
  local files = {}
  for path, text in pairs(demo_plugin) do
    files[path] = text
  end
  files["init.lua"] = init or ""
  return rb.test.ui({
    plugin_dirs = { "plugins/demo" },
    files = files,
    size = { width = 80, height = 24 },
  })
end

-- A window whose every row the demo surface's hook drew, so whatever cell
-- the crosshair starts on is one of its paints.
local function hook_window(u, name, key, builtin)
  u:eval(string.format([[
    rb.ui.win.open({
      title = "DEMO", width = 70, height = 20,
      render = function()
        return rb.ui.hook.call(%s, %s, {}, %s, 68)
      end,
    })
  ]], name, key, builtin))
end

describe("/inspect", function()
  it("names the hook under the cell, its style's layer and its surface", function()
    -- A group of the surface set by the user — the float must show the
    -- user layer — and the option the surface declares, which the draw
    -- shows and the float names the path of.
    local u = ui([[rb.ui.hl.set("ui.demo.part", { fg = "#ff8800" })]])
    u:command("/inspect")
    hook_window(u, '"demo.card"', '"shell"', [[function(vm, ctx)
      return { text = string.rep("opt " .. ctx.opts.prefix .. "\n", 12), style = "ui.demo.part" }
    end]])
    local text = joined(u:text())
    assert.matches(text, "opt Z")
    assert.matches(text, ":plugin")
    -- Enter opens the float: the hook, its surface, its option path, and
    -- the group with the layer the user's set gave it.
    u:press("<Enter>")
    text = joined(u:text())
    assert.matches(text, "window %d+")
    assert.matches(text, "demo%.card%[shell%] %(plugin:demo%)")
    assert.matches(text, "surface demo v2")
    assert.matches(text, "option rb%.opt%.ui%.demo")
    assert.matches(text, "owner plugin:demo")
    assert.matches(text, "ui%.demo%.part")
    assert.matches(text, "user")
    assert.matches(text, "fg #ff8800")
    -- Esc closes the float, Esc again leaves the inspection; the window
    -- the inspection covered is still on screen.
    u:press("<Esc>")
    u:press("<Esc>")
    text = joined(u:text())
    assert.falsy(text:find("demo.card[shell]", 1, true), "the float closed")
    assert.matches(text, "DEMO")
  end)

  it("moves the crosshair with hjkl before the float opens", function()
    local u = ui()
    u:command("/inspect")
    hook_window(u, '"demo.row"', '"*"', [[function(vm, ctx)
      return { text = string.rep("x\n", 12), style = "ui.demo.part" }
    end]])
    u:press("<Enter>")
    assert.matches(joined(u:text()), "inspect 40,12")
    -- Esc closes the float; j and l move; the next float names the cell.
    u:press("<Esc>")
    u:press("j")
    u:press("l")
    u:press("<Enter>")
    assert.matches(joined(u:text()), "inspect 41,13")
  end)

  it("lists every surface with its groups, options, hooks and replacement", function()
    local u = ui()
    u:eval([[
      rb.ui.replace("demo", {
        show = function(vm, ctx)
          return { text = "gone", rows = {} }
        end,
      })
    ]])
    u:command("/inspect surfaces")
    assert.matches(joined(u:text()), "surfaces")
    local text = listing(u)
    assert.matches(text, "demo  v2  plugin:demo")
    assert.matches(text, "replaced by user")
    assert.matches(text, "groups  ui%.demo%.part")
    assert.matches(text, "option  rb%.opt%.ui%.demo  prefix=\"Z\"")
    assert.matches(text, "hook card  card  keys shell,grep")
    assert.matches(text, "set demo%.card%[shell%]")
    assert.matches(text, "source")
  end)

  it("leaves the built-in drawing when the hook errors", function()
    local u = ui([[
      rb.ui.hook.set("demo.row", function(vm, ctx)
        error("the hook broke")
      end)
    ]])
    u:command("/inspect")
    hook_window(u, '"demo.row"', '"*"', [[function(vm, ctx)
      return { text = string.rep("builtin\n", 12), style = "ui.demo.part" }
    end]])
    local text = joined(u:text())
    assert.matches(text, "builtin")
    -- The error path drew the built-in: no paint under the cell is the
    -- failed hook's. (The error notice on screen names it with `E: ...`.)
    u:press("<Enter>")
    text = joined(u:text())
    assert.matches(text, "the runtime")
    assert.falsy(text:find("  demo.row", 1, true), "a failed hook claims no paint")
    assert.matches(text, "the hook broke")
  end)

  it("shows the effective value next to a changed default, tables on one line", function()
    local u = ui([[rb.opt.ui.input = { prompt = ">>" }]])
    local text = listing(u)
    -- A shipped surface's option the user changed: default, then effective.
    assert.matches(text, 'option  rb%.opt%.ui%.input  [^\n]-prompt="❯" %-> ">>"')
    -- A table default prints like `rb.inspect`.
    assert.matches(text, 'tags=%["a", "b"%]')
    assert.falsy(text:find("table: 0x", 1, true), "no raw table address")
  end)

  it("accepts a tagged line as a window title", function()
    local u = ui()
    u:eval([[
      rb.ui.win.open({
        title = { kind = "line", src = "demo.row (user)", spans = { { text = "TAGGED-TITLE" } } },
        width = 40, height = 5,
        render = function() return { text = "body" } end,
      })
    ]])
    assert.matches(joined(u:text()), "TAGGED%-TITLE")
    assert.same(u:diagnostics(), {})
  end)

  it("names the user hooks that drew a tool card's header and result rows", function()
    local u = rb.test.ui({
      size = { width = 100, height = 30 },
      files = {
        ["init.lua"] = [[
          rb.ui.hook.set("tool.header", function()
            return { { text = "HDRX", style = "ui.demo.part" } }
          end, { key = "demo" })
          rb.ui.hook.set("tool.result", function()
            return {
              { kind = "line", spans = { { text = "RESX", style = "ui.demo.part" } } },
              -- A side-by-side row, as a split diff builds them.
              { kind = "hstack", children = {
                { kind = "text", text = "SPLX", style = "ui.demo.part" },
              } },
            }
          end, { key = "demo" })
        ]],
      },
    })
    u:receive({ MessageAdded = { message = {
      id = "a-1", role = "Assistant", created_at = 1,
      content = { { type = "tool_use", id = "t-1", name = "demo", input = { word = "hi" } } },
    } } })
    u:receive({ MessageAdded = { message = {
      id = "r-1", role = "Tool", created_at = 2,
      content = { { type = "tool_result", tool_use_id = "t-1", tool_name = "demo",
        output = "OUT", is_error = false } },
    } } })
    u:command("/inspect")
    for _, word in ipairs({ "HDRX", "RESX", "SPLX" }) do
      -- The crosshair starts at the screen's middle (50,15): walk it onto
      -- the word's first cell, then open the float.
      local rows = u:text()
      local row, col
      for index, text in ipairs(rows) do
        local at = text:find(word, 1, true)
        if at then
          row, col = index - 1, at - 1
        end
      end
      assert.truthy(row, word .. " is on screen")
      u:press("<Enter>")
      u:press("<Esc>")
      for _ = 1, 40 do
        u:press("k")
      end
      for _ = 1, 100 do
        u:press("h")
      end
      for _ = 1, row do
        u:press("j")
      end
      for _ = 1, col do
        u:press("l")
      end
      u:press("<Enter>")
      local text = joined(u:text())
      local kind = word == "HDRX" and "tool%.header" or "tool%.result"
      assert.matches(text, kind .. "%[demo%] %(user%)", word .. " is attributed to its hook")
      u:press("<Esc>")
    end
  end)
end)
