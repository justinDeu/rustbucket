-- The surface machinery of the surface contract (runtime/doc/surfaces.md):
-- a demo surface a plugin of the session defines, the hooks of `rb.ui.hook`
-- over it — ranks, `ctx.default` chaining, the error path — and a
-- replacement with `rb.ui.replace` and `rb.ui.restore`. The shipped `input`,
-- `statusline` and `tool` surfaces have their own specs; the demo surface
-- here stands for a plugin's own.

-- The plugin that defines the surface and holds the plugin-rank hook. The
-- user's init.lua runs before it, so its hook.set and replace are deferred
-- to the replay after every plugin has loaded.
local demo_plugin = {
  ["plugins/demo/plugin.json"] = '{ "name": "demo", "version": "1.0.0" }',
  ["plugins/demo/ui/surface.lua"] = [[
    rb.ui.surface.define("demo", {
      version = 2,
      groups = { "part" },
      option = { prefix = "P" },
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

local function ui(init)
  local files = {}
  for path, text in pairs(demo_plugin) do
    files[path] = text
  end
  files["init.lua"] = init or ""
  return rb.test.ui({ plugin_dirs = { "plugins/demo" }, files = files })
end

describe("rb.ui.surface and rb.ui.hook", function()
  it("defines a surface a plugin's hook decorates through ctx.default", function()
    local u = ui("")
    local out = u:eval([[
      local runs = 0
      local builtin = function(vm, ctx)
        runs = runs + 1
        return { text = "builtin" .. runs, rows = {} }
      end
      local out = rb.ui.hook.call("demo.card", "shell", { n = 1 }, builtin, 80)
      return { text = out.text, src = out.src, runs = runs }
    ]])
    assert.same(
      { text = "builtin1:plugin", src = "demo.card[shell] (plugin:demo)", runs = 1 },
      out)
    -- The definition is visible, with the hooks it declared. The list holds
    -- the shipped surfaces too (approval, input, question, statusline, tool), beside
    -- the one this spec's demo plugin claims, and the picker surface with
    -- its built-in picker ids.
    assert.equal(2, u:eval([[return rb.ui.surface.get("demo").version]]))
    assert.same(
      { "agents", "approval", "autocomplete", "demo", "input", "picker", "picker.file",
        "picker.model", "picker.provider", "picker.session", "question", "statusline",
        "tool", "transcript" },
      u:eval([[return rb.ui.surface.list()]]),
      "the shipped panels define surfaces too")
    assert.same(
      { class = "card", keys = { "shell", "grep" } },
      u:eval([[return rb.ui.surface.get("demo").hooks.card]]))
  end)

  it("ranks the user's hook over the plugin's, and caches on the vm", function()
    local u = ui([[
      rb.ui.hook.set("demo.card", function(vm, ctx)
        local node = ctx.default()
        node.text = "user(" .. node.text .. ")"
        node.p = ctx.opts.prefix
        node.w = ctx.width
        node.k = ctx.key
        return node
      end, { key = "shell" })
    ]])
    local out = u:eval([[
      local runs = 0
      local builtin = function(vm, ctx)
        runs = runs + 1
        return { text = "builtin" .. runs, rows = {} }
      end
      local one = rb.ui.hook.call("demo.card", "shell", { n = 1 }, builtin, 80)
      -- The same vm again is served from the cache: the built-in runs once.
      local two = rb.ui.hook.call("demo.card", "shell", { n = 1 }, builtin, 80)
      -- A changed vm runs the chain again.
      local three = rb.ui.hook.call("demo.card", "shell", { n = 2 }, builtin, 80)
      return {
        one = one.text, two = two.text, three = three.text,
        src = one.src, runs = runs, p = one.p, w = one.w, k = one.k,
      }
    ]])
    assert.equal("user(builtin1:plugin)", out.one)
    assert.equal("user(builtin1:plugin)", out.two)
    assert.equal("user(builtin2:plugin)", out.three)
    assert.equal("demo.card[shell] (user)", out.src)
    assert.equal(2, out.runs)
    assert.equal("P", out.p, "the declared option default reaches ctx.opts")
    assert.equal(80, out.w)
    assert.equal("shell", out.k)
  end)

  it("draws the built-in when a hook fails, and disables it after three", function()
    local u = ui([[
      rb.ui.hook.set("demo.row", function(vm, ctx)
        error("the hook broke")
      end)
    ]])
    local out = u:eval([[
      local runs = 0
      local builtin = function(vm, ctx)
        runs = runs + 1
        return "builtin" .. runs
      end
      local draws = {}
      for i = 1, 3 do
        draws[i] = rb.ui.hook.call("demo.row", "*", { n = i }, builtin, 80)
      end
      -- The plugin's `demo.card` hook sorts first; take the row hook's row.
      local row
      for _, listed in ipairs(rb.ui.hook.list()) do
        if listed.name == "demo.row" then row = listed end
      end
      return {
        draws = draws, runs = runs,
        disabled = row.disabled, calls = row.calls,
        error = row.last_error,
      }
    ]])
    assert.same({ "builtin1", "builtin2", "builtin3" }, out.draws)
    assert.equal(3, out.runs, "an error is never cached: every call draws")
    assert.truthy(out.disabled, "three errors in a row disable the hook")
    assert.equal(3, out.calls)
    assert.matches(out.error, "the hook broke")
    -- The disabled hook stays out of the chain: the built-in alone answers.
    assert.equal(
      "builtin4",
      u:eval([[
        local runs = 3
        local builtin = function(vm, ctx)
          runs = runs + 1
          return "builtin" .. runs
        end
        return rb.ui.hook.call("demo.row", "*", { n = 9 }, builtin, 80)
      ]]))
  end)

  it("takes the surface over with replace and brings it back with restore", function()
    local u = ui([[
      rb.ui.replace("demo", {
        show = function(vm, ctx)
          return { text = "replaced:" .. vm.n .. ":" .. ctx.width, rows = {} }
        end,
      })
    ]])
    local out = u:eval([[
      local ran = false
      rb.ui.hook.set("demo.row", function(vm, ctx)
        ran = true
        return "hook"
      end)
      local builtin = function(vm, ctx) return "builtin" end
      local one = rb.ui.hook.call("demo.row", "*", { n = 1 }, builtin, 80)
      local ran_while_replaced = ran
      local restored = rb.ui.restore("demo")
      local two = rb.ui.hook.call("demo.row", "*", { n = 1 }, builtin, 80)
      return { one = one.text, one_src = one.src, restored = restored,
               two = two, ran = ran_while_replaced }
    ]])
    assert.equal("replaced:1:80", out.one)
    assert.equal("demo (user)", out.one_src, "the user's replacement, tagged")
    assert.truthy(out.restored)
    assert.equal("hook", out.two, "restore brings the hooks back")
    assert.falsy(out.ran, "the hooks of a replaced surface do not run")
    assert.equal(
      false, u:eval([[return rb.ui.restore("demo")]]),
      "a second restore finds nothing")
  end)

  it("reads a spec file's options, running a function through the wrapper", function()
    local u = ui([[
      rb.opt.ui.spinner = { interval_ms = function(vm) return 55 + (vm.n or 0) end }
    ]])
    local out = u:eval([[
      local base = rb.ui.surface.opt("spinner", "interval_ms", {})
      local one = rb.ui.surface.opt("spinner", "interval_ms", { n = 1 })
      return { base = base, one = one,
               frames = #rb.ui.surface.opt("spinner", "frames", {}) }
    ]])
    assert.equal("function", u:eval([[return type(rb.opt.ui.spinner.interval_ms)]]),
      "the parked option reads back as the function")
    assert.equal(55, out.base, "the spec option's default the function replaced")
    assert.equal(56, out.one, "the vm reaches the function")
    assert.equal(10, out.frames, "the file's other default reads too")
    local broken = ui([[
      rb.opt.ui.spinner = { interval_ms = function(vm) error("broke") end }
    ]])
    assert.equal(
      100,
      broken:eval([[return rb.ui.surface.opt("spinner", "interval_ms", { n = 2 })]]),
      "a failing option function falls back to the file's default")
  end)

  it("refuses an unknown hook with the nearest name, and a stale version", function()
    local u = ui("")
    local out = u:eval([[
      local err = select(2, pcall(rb.ui.hook.set, "demo.roww", function() end))
      local stale = select(2, pcall(rb.ui.hook.set,
        "demo.card", function() end, { key = "shell", version = 1 }))
      local bad_key = select(2, pcall(rb.ui.hook.set,
        "demo.card", function() end, { key = "cat" }))
      local listed = 0
      for _, hook in ipairs(rb.ui.hook.list()) do
        if hook.name:sub(1, 5) == "demo." then listed = listed + 1 end
      end
      return { err = tostring(err), stale = tostring(stale),
               bad_key = tostring(bad_key), listed = listed }
    ]])
    assert.matches(out.err, 'unknown hook "demo%.roww" %(did you mean "demo%.row"%?%)')
    assert.matches(out.stale, "declares version 1")
    assert.matches(out.stale, "the surface .demo. is at version 2")
    assert.matches(out.bad_key, 'bad key "cat"')
    -- The plugin's own hook is the one registered: a refused set adds none.
    -- (Only the demo surface's hooks are counted: the shipped components
    -- register hooks of their own now.)
    assert.equal(1, out.listed)
  end)
end)
