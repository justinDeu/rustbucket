-- The picker surface (runtime/doc/surfaces.md): the `picker.row` hook over
-- a picker's items, the options of `rb.opt.ui.picker`, the group defaults,
-- the scrollbar of an overflowing list, and `rb.ui.pickers.open` with the
-- replaceable built-in pickers.

local function ui(init)
  return rb.test.ui({ size = { width = 100, height = 40 }, files = { ["init.lua"] = init or "" } })
end

local function joined(u)
  return table.concat(u:text(), "\n")
end

-- A picker of fruit, opened with `rb.ui.picker.open`: `columns` come from
-- its items or from the `picker.row` hook.
local FRUIT = [[
  rb.ui.picker.open({
    id = "fruit",
    title = "Fruit",
    items = {
      { label = "Fuji", columns = { { text = "Pip" }, { text = "sour" } } },
      { label = "Cox", columns = { { text = "Core" }, { text = "sweet" } } },
    },
    on_select = function() end,
  })
]]

describe("the picker surface", function()
  it("links its groups to the generic ones, and a user group wins", function()
    local u = ui()
    -- The groups the theme does not define answer through the default links.
    assert.same(
      { link = "ui.muted" },
      u:eval([[return rb.ui.hl.get("ui.picker.hint", { link = true })]]))
    assert.same(
      { link = "ui.ok" },
      u:eval([[return rb.ui.hl.get("ui.picker.current", { link = true })]]))
    assert.same(
      { link = "ui.scrollbar.thumb" },
      u:eval([[return rb.ui.hl.get("ui.picker.scrollbar.thumb", { link = true })]]))
    u:eval([[rb.ui.hl.set("ui.picker.col.cost", { fg = "#123456" })]])
    assert.equal("user", u:eval([[return rb.ui.hl.inspect("ui.picker.col.cost").layer]]))
  end)

  it("takes the query prefix from rb.opt.ui.picker.prompt", function()
    local u = ui([[rb.opt.ui.picker = { prompt = "» " }]])
    u:eval(FRUIT)
    assert.matches(joined(u), "» ")
  end)

  it("draws the columns a picker.row hook answers, keyed by the picker id", function()
    local u = ui([[
      rb.ui.hook.set("picker.row", function(vm, ctx)
        return { { text = "R" .. ctx.key }, { text = "via hook" } }
      end, { key = "fruit" })
    ]])
    u:eval(FRUIT)
    local text = joined(u)
    assert.matches(text, "Rfruit")
    assert.matches(text, "via hook")
    -- The hook's answer stands in for the items' own columns and labels.
    assert.falsy(text:find("Pip", 1, true), "the item's own columns are replaced")
    assert.falsy(text:find("Fuji", 1, true), "the label gives way to the columns")
  end)

  it("keeps the item's own columns when the hook raises, and on false", function()
    local raised = ui([[
      rb.ui.hook.set("picker.row", function() error("no rows today") end)
    ]])
    raised:eval(FRUIT)
    local text = joined(raised)
    assert.matches(text, "Pip")
    assert.matches(text, "sour")

    local cleared = ui([[
      rb.ui.hook.set("picker.row", function() return false end, { key = "fruit" })
    ]])
    cleared:eval(FRUIT)
    text = joined(cleared)
    -- No columns at all: the plain labels with their hints.
    assert.matches(text, "Fuji")
    assert.falsy(text:find("sour", 1, true), "false takes the columns off")
  end)

  it("draws a scrollbar over an overflowing list, and the option turns it off", function()
    -- The item list travels as Lua source: build it textually.
    local names = {}
    for i = 1, 40 do
      names[i] = string.format('{ label = "row%02d" }', i)
    end
    local open = 'rb.ui.picker.open({ id = "many", title = "Many", items = { '
      .. table.concat(names, ", ")
      .. ' }, on_select = function() end })'

    local on = ui([[rb.opt.ui.scrollbar = { track = ".", thumb = "#" }]])
    on:eval(open)
    local text = joined(on)
    assert.truthy(text:find("#", 1, true), "the thumb shows:\n" .. text)
    assert.truthy(text:find("%.", 1, false), "the track shows")

    local off = ui([[
      rb.opt.ui.scrollbar = { track = ".", thumb = "#" }
      rb.opt.ui.picker = { scrollbar = false }
    ]])
    off:eval(open)
    text = joined(off)
    assert.falsy(text:find("#", 1, true), "no bar without the option")
  end)
end)

describe("rb.ui.pickers.open", function()
  it("refuses an unknown id, naming the built-ins", function()
    local u = ui()
    local err = u:eval([[return select(2, pcall(rb.ui.pickers.open, "themes"))]])
    assert.matches(err, "file, model, provider, session")
  end)

  it("runs a replacement in place of the built-in, and restore brings it back", function()
    local u = ui([[
      rb.ui.replace("picker.model", function(opts)
        rb.ui.picker.open({
          id = "instead",
          title = "REPLACED",
          items = { { label = "one" } },
          on_select = function() end,
        })
        return true
      end)
    ]])
    u:eval([[rb.ui.pickers.open("model", { width = 60 })]])
    assert.matches(joined(u), "REPLACED")
    u:press("<Esc>")

    u:eval([[rb.ui.restore("picker.model")]])
    u:eval([[rb.ui.pickers.open("model")]])
    local text = joined(u)
    assert.falsy(text:find("REPLACED", 1, true), "the replacement is gone")
    assert.truthy(text:find("Models", 1, true), "the shipped model picker is back")
    -- The built-in asked the daemon for its models.
    local asked = false
    for _, request in ipairs(u:sent()) do
      asked = asked or type(request) == "table" and request.ListModels ~= nil
    end
    assert.truthy(asked, "ListModels was sent")
  end)

  it("falls back to the built-in when a replacement raises", function()
    local u = ui([[
      rb.ui.replace("picker.model", function() error("no models today") end)
    ]])
    u:eval([[rb.ui.pickers.open("model")]])
    local text = joined(u)
    assert.truthy(text:find("Models", 1, true), "the built-in opened in the replacement's place")
    assert.truthy(text:find("no models today", 1, true), "the failure is one notice")
    local asked = false
    for _, request in ipairs(u:sent()) do
      asked = asked or type(request) == "table" and request.ListModels ~= nil
    end
    assert.truthy(asked, "ListModels was sent")
  end)

  it("says which file's replacement answered false and opened nothing", function()
    -- Answering `false` is the documented way for a replacement to stop the
    -- chain, but silently is not: one notice names the picker and the file
    -- the replacement came from.
    local u = ui([[
      rb.ui.replace("picker.model", function() return false end)
    ]])
    u:eval([[rb.ui.pickers.open("model")]])
    assert.falsy(joined(u):find("Models", 1, true), "nothing opened")
    local text = joined(u)
    -- The notice wraps wherever the scratch directory's path makes it, a
    -- path inside a name and a sentence between any two words: read the
    -- notice's own rows, joined both ways.
    local notice = {}
    for _, row in ipairs(u:text()) do
      local cell = row:match(".*│(.-)│%s*$")
      if cell then notice[#notice + 1] = (cell:gsub("^%s+", ""):gsub("%s+$", "")) end
    end
    local words, unbroken = table.concat(notice, " "), table.concat(notice)
    assert.truthy(words:find("the model picker opened nothing", 1, true),
      "the notice names the picker:\n" .. text)
    assert.truthy(unbroken:find("init.lua", 1, true),
      "the notice names the replacement's file:\n" .. text)
    assert.truthy(words:find("returned false", 1, true),
      "the notice says what it answered:\n" .. text)
  end)

  local function asked_models(u)
    local count = 0
    for _, request in ipairs(u:sent()) do
      if type(request) == "table" and request.ListModels ~= nil then
        count = count + 1
      end
    end
    return count
  end

  it("opens every time: the opener is an action, not a cached render", function()
    -- A passive hook that answers nothing: the native picker still opens, twice.
    local passive = ui([[
      hook_runs = 0
      rb.ui.hook.set("picker.model.open", function() hook_runs = hook_runs + 1 end)
    ]])
    passive:eval([[rb.ui.pickers.open("model")]])
    passive:press("<Esc>")
    passive:eval([[rb.ui.pickers.open("model")]])
    assert.equal(2, passive:eval("return hook_runs"), "the hook ran on every open")
    assert.equal(2, asked_models(passive), "the second open ran the built-in again")

    -- A replacement that opens its own picker and returns true: twice.
    local replaced = ui([[
      rb.ui.replace("picker.model", function()
        rb.ui.picker.open({ id = "mine", title = "MINE", items = { { label = "a" } },
          on_select = function() end })
        return true
      end)
    ]])
    replaced:eval([[rb.ui.pickers.open("model")]])
    assert.matches(joined(replaced), "MINE")
    replaced:press("<Esc>")
    assert.falsy(joined(replaced):find("MINE", 1, true))
    replaced:eval([[rb.ui.pickers.open("model")]])
    assert.matches(joined(replaced), "MINE")
  end)

  it("cuts a replacement that opens its own picker again, and falls back once", function()
    local u = ui([[
      rb.ui.replace("picker.model", function() return rb.ui.pickers.open("model") end)
    ]])
    u:eval([[rb.ui.pickers.open("model")]])
    assert.equal(1, asked_models(u), "the native picker opened once, not once per level")
  end)

  it("cuts a loop across two surfaces", function()
    local u = ui([[
      rb.ui.replace("picker.model", function() return rb.ui.pickers.open("provider") end)
      rb.ui.replace("picker.provider", function() return rb.ui.pickers.open("model") end)
    ]])
    u:eval([[rb.ui.pickers.open("model")]])
    assert.equal(1, asked_models(u), "one native open")
    -- No loop error is reported.
    assert.same({}, u:diagnostics())
  end)

  it("runs the open hook of every built-in picker above the shipped opener", function()
    for _, id in ipairs({ "file", "model", "provider", "session" }) do
      local u = ui(string.format([[
        hook_runs = 0
        rb.ui.hook.set("picker.%s.open", function() hook_runs = hook_runs + 1 end)
      ]], id))
      u:eval(string.format([[rb.ui.pickers.open(%q)]], id))
      assert.equal(1, u:eval("return hook_runs"), id .. ": the hook ran")
    end
  end)

  it("still chains hooks through ctx.default at normal depth", function()
    local u = ui([[
      hook_runs = 0
      for _ = 1, 3 do
        rb.ui.hook.set("picker.model.open", function(opts, ctx)
          hook_runs = hook_runs + 1
          return ctx.default()
        end)
      end
    ]])
    u:eval([[rb.ui.pickers.open("model")]])
    -- Hooks of one name and key stack as one: the last stands, and its
    -- ctx.default reaches the shipped opener.
    assert.equal(1, u:eval("return hook_runs"), "the hook ran")
    assert.equal(1, asked_models(u))
  end)
end)

describe("the picker.row hook's cost", function()
  local function open_query(u, count)
    u:eval(string.format([[
      rb.ui.picker.open({
        id = "q", title = "Q",
        items = function(query)
          local items = {}
          for i = 1, %d do
            items[i] = { label = "item" .. i }
          end
          return items
        end,
        on_select = function() end,
      })
    ]], count))
  end

  it("asks once per item, not once per keystroke", function()
    local u = ui([[
      calls = 0
      rb.ui.hook.set("picker.row", function(vm) calls = calls + 1 end)
    ]])
    open_query(u, 3)
    assert.equal(3, u:eval("return calls"))
    for _, key in ipairs({ "x", "y", "z" }) do
      u:press(key)
    end
    assert.equal(3, u:eval("return calls"), "typing did not run the hook again")
  end)

  it("stops decorating past one budget for the whole load, and says so once", function()
    local u = ui([[
      calls = 0
      rb.ui.hook.set("picker.row", function(vm)
        calls = calls + 1
        -- Hold the thread for longer than the load budget of wall time: the
        -- budget is checked between rows, so the load stops at the next row
        -- under any load. A spin on `os.clock` would measure the process's
        -- CPU time, which the other threads of a parallel test run spend
        -- too: the spin would end at once and the budget would never trip.
        local until_ = rb.ui.monotonic_ms() + 300
        while rb.ui.monotonic_ms() < until_ do end
      end)
    ]])
    open_query(u, 30)
    local calls = u:eval("return calls")
    assert.truthy(calls < 30, "the load stopped early: " .. calls)
    local screen = joined(u)
    assert.matches(screen, "picker%.row for picker q took over")
  end)
end)

describe("function-valued picker options", function()
  it("evaluates a title and a prompt once per open, and shows them", function()
    local u = ui([[
      calls = { title = 0, prompt = 0 }
      rb.opt.ui.picker = {
        titles = function(vm) calls.title = calls.title + 1; return "Mine:" .. vm.id end,
        prompt = function(vm) calls.prompt = calls.prompt + 1; return "?? " end,
      }
    ]])
    u:eval([[rb.ui.pickers.open("model")]])
    assert.matches(joined(u), "Mine:model")
    assert.same({ 1, 1 }, u:eval("return { calls.title, calls.prompt }"))
    u:press("x")
    u:press("y")
    assert.same({ 1, 1 }, u:eval("return { calls.title, calls.prompt }"), "not per keystroke or frame")
    u:press("<Esc>")
    -- The next open evaluates the prompt again: every picker's query line
    -- reads it. The title is a built-in picker's own, so nothing re-reads
    -- it while only a plain Lua picker opens.
    u:eval(FRUIT)
    assert.matches(joined(u), "%?%? ")
    assert.same({ 1, 2 }, u:eval("return { calls.title, calls.prompt }"))
  end)

  it("falls back to the default and says so once when a function fails", function()
    local u = ui([[
      rb.opt.ui.picker = {
        titles = function() error("no title today") end,
      }
    ]])
    u:eval([[rb.ui.pickers.open("model")]])
    local text = joined(u)
    assert.matches(text, "Models", "the default title stands")
    assert.matches(text, "no title today", "the failure is reported once")
    assert.same({}, u:diagnostics())
  end)

  -- Feed the model picker a `ModelList` answer, as the daemon sends it, so
  -- its rows draw and a `columns` function has something to order.
  local function models(u)
    u:receive({ ModelList = {
      provider = "all",
      models = { "zai/glm-5", "openai/gpt-6" },
      current = "glm-5",
    } })
  end

  -- The marked row of the current model, for column-order assertions.
  local function current_row(u)
    for _, row in ipairs(u:text()) do
      if row:find("\u{25cf} glm%-5", 1, false) then
        return row
      end
    end
    return nil
  end

  it("evaluates a function nested in a table option, and the vm reaches it", function()
    local u = ui([[
      rb.opt.ui.picker = {
        titles = { model = function(vm) return "Mine:" .. vm.id end },
        columns = { model = function(vm) return { "provider", "model" } end },
      }
    ]])
    u:eval([[rb.ui.pickers.open("model")]])
    models(u)
    assert.matches(joined(u), "Mine:model", "the nested title function took effect")
    local row = current_row(u)
    assert.truthy(row, "the current model's row drew")
    assert.truthy(row:find("zai", 1, true) < row:find("\u{25cf}", 1, true),
      "the nested columns function took effect:\n" .. row)
  end)

  it("falls back per entry when a nested function fails, and the rest applies", function()
    local u = ui([[
      rb.opt.ui.picker = {
        titles = { model = function() error("no title today") end },
        columns = { model = function(vm) return { "provider", "model" } end },
      }
    ]])
    u:eval([[rb.ui.pickers.open("model")]])
    models(u)
    assert.matches(joined(u), "Models", "the file's default stands for the failing entry")
    local row = current_row(u)
    assert.truthy(row, "the draw went on: the failure never raised")
    assert.truthy(row:find("zai", 1, true) < row:find("\u{25cf}", 1, true),
      "the healthy entry of the other table applies:\n" .. row)
    assert.same({}, u:diagnostics())
  end)
end)
