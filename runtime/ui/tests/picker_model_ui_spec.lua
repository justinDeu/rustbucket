-- The model picker built-in (`runtime/ui/lua/rb/ui/pickers/model.lua`): the
-- rows it draws from a `ModelList`, the current model marked and chosen
-- first, the refresh that keeps the query and the highlight, the close on an
-- empty answer, and the contracts around it — the columns option, the column
-- group, the `picker.row` hook and `rb.ui.replace` at every rank.

local function ui(init)
  return rb.test.ui({ size = { width = 100, height = 40 }, files = { ["init.lua"] = init or "" } })
end

local function joined(u)
  return table.concat(u:text(), "\n")
end

local MODELS = { "zai/glm-5", "zai/glm-5-air", "openai/gpt-6" }

-- Feed the picker a `ModelList` answer, as the daemon sends it: the
-- aggregate list (provider "all"), `current` the bare model name.
local function answer(u, models, current, context_window, details)
  u:receive({
    ModelList = {
      provider = "all",
      models = models or MODELS,
      current = current or "glm-5",
      context_window = context_window,
      details = details,
    },
  })
end

-- Open the picker and let one answer land, so the list has drawn.
local function open(u, models, current, context_window, details)
  u:eval([[rb.ui.pickers.open("model")]])
  answer(u, models or MODELS, current, context_window, details)
end

-- What the daemon's catalog states of a few models, as a `ModelList` carries
-- it: the window, the price per million tokens and the capabilities.
local DETAILS = {
  ["zai/glm-5"] = {
    context_window = 200000, input_per_mtok = 0.6, output_per_mtok = 2.2, reasoning = true,
  },
  ["openai/gpt-6"] = {
    context_window = 1000000, input_per_mtok = 3, output_per_mtok = 15,
    reasoning = true, vision = true,
  },
}

-- A row as a list of characters: the frame's cells are characters, and a
-- byte offset into a row with `●` or `›` in it is not a column.
local function chars_of(row)
  local out = {}
  for _, code in utf8.codes(row) do
    out[#out + 1] = utf8.char(code)
  end
  return out
end

-- The column a piece of text starts at in the row that holds `anchor`.
local function column_of(u, anchor, text)
  for _, row in ipairs(u:text()) do
    if row:find(anchor, 1, true) then
      local at = row:find(text, 1, true)
      if at then
        return utf8.len(row:sub(1, at - 1)) + 1, row
      end
    end
  end
  return nil, joined(u)
end

local function set_model(u)
  for _, request in ipairs(u:sent()) do
    if type(request) == "table" and request.SetModel ~= nil then
      return request.SetModel
    end
  end
  return nil
end

local function asked_for_models(u)
  for _, request in ipairs(u:sent()) do
    if type(request) == "table" and request.ListModels ~= nil then
      return true
    end
  end
  return false
end

-- A frame row and its cells, for style assertions.
local function frame_rows(u)
  local f = u:frame()
  local rows, styled = {}, {}
  for y = 0, f.height - 1 do
    local text, fgs = {}, {}
    for x = 0, f.width - 1 do
      local cell = f.cells[y * f.width + x + 1]
      text[#text + 1] = cell.symbol
      fgs[#fgs + 1] = cell.fg
    end
    rows[#rows + 1] = table.concat(text)
    styled[#styled + 1] = fgs
  end
  return rows, styled
end

describe("the model picker", function()
  it("shows a context window that is not a multiple of 1000", function()
    -- `%d` raises on the float `131072 / 1000`, so the picker opened nothing.
    for window, shown in pairs({ [131072] = "131k", [204800] = "204k" }) do
      local u = ui()
      open(u, MODELS, "glm-5", window)
      local text = joined(u)
      assert.truthy(text:find(shown, 1, true), shown .. " shows:\n" .. text)
    end
  end)

  it("lists every model as a table, the current one marked and chosen", function()
    local u = ui()
    open(u, MODELS, "glm-5", 200000)
    local text = joined(u)
    assert.truthy(text:find("\u{25cf} zai", 1, true), "the current model is marked:\n" .. text)
    assert.truthy(text:find("glm-5-air", 1, true))
    assert.truthy(text:find("openai", 1, true), "the provider shows on every row")
    assert.truthy(text:find("gpt-6", 1, true))
    assert.truthy(text:find("200k", 1, true), "the context window shows")
    -- No catalog figures were sent, so the price column costs no width.
    assert.falsy(text:find("$", 1, true), "no unknown figures are drawn")
    -- The highlight starts on the session's model: Enter picks it.
    u:press("<CR>")
    local set = set_model(u)
    assert.truthy(set, "SetModel went out")
    assert.equal("s-1", set.session_id)
    assert.equal("zai/glm-5", set.model, "the id is provider-qualified")
  end)

  it("aligns the provider, model, window and price columns", function()
    local u = ui()
    open(u, { "zai/glm-5", "openai/gpt-6", "anthropic/claude-sonnet-5-5" }, "glm-5", 200000, {
      ["zai/glm-5"] = DETAILS["zai/glm-5"],
      ["openai/gpt-6"] = DETAILS["openai/gpt-6"],
      ["anthropic/claude-sonnet-5-5"] = {
        context_window = 1000000, input_per_mtok = 3, output_per_mtok = 15,
      },
    })
    local zai_model = column_of(u, "zai", "glm-5")
    local openai_model = column_of(u, "openai", "gpt-6")
    local anthropic_model = column_of(u, "anthropic", "claude-sonnet-5-5")
    assert.truthy(zai_model and openai_model and anthropic_model, joined(u))
    assert.equal(zai_model, openai_model, "the model column starts at one place:\n" .. joined(u))
    assert.equal(zai_model, anthropic_model, "the model column starts at one place")
    -- The right-aligned figures end where the other rows' do.
    local zai_cost = column_of(u, "zai", "$0.6/$2.2")
    local openai_cost = column_of(u, "openai", "$3/$15")
    assert.truthy(zai_cost and openai_cost, "the prices show:\n" .. joined(u))
    assert.equal(
      zai_cost + #"$0.6/$2.2",
      openai_cost + #"$3/$15",
      "the price column is right-aligned:\n" .. joined(u)
    )
  end)

  it("shows the window, the price and the capabilities the catalog states", function()
    local u = ui()
    open(u, MODELS, "glm-5", 200000, DETAILS)
    local text = joined(u)
    assert.truthy(text:find("1m", 1, true), "the window of a model that is not current:\n" .. text)
    assert.truthy(text:find("$0.6/$2.2", 1, true), "the price of the current model")
    assert.truthy(text:find("$3/$15", 1, true), "the price of another")
    assert.truthy(text:find("reasoning, vision", 1, true), "the capabilities")
    -- A model the catalog says nothing of keeps empty cells, not a gap in
    -- the row's other columns.
    local air = column_of(u, "glm-5-air", "glm-5-air")
    assert.truthy(air, "the unknown model still draws")
  end)

  it("marks only the session's provider when two share a model name", function()
    local u = ui()
    u:eval([[rb.ui.pickers.open("model", {
      models = { "zai/glm-5", "other/glm-5" },
      current = "glm-5",
      current_provider = "other",
    })]])
    local marked = 0
    for _, row in ipairs(u:text()) do
      if row:find("\u{25cf} other", 1, true) then
        marked = marked + 1
      end
      assert.falsy(row:find("\u{25cf} zai", 1, true), "the other provider's row is not marked")
    end
    assert.equal(1, marked, joined(u))
    u:press("<CR>")
    assert.equal("other/glm-5", set_model(u).model, "the highlight started on the marked row")
  end)

  it("draws the matched characters in both the provider and the model cell", function()
    local u = ui([[rb.ui.hl.set("ui.picker.match", { fg = "#ff00ff" })]])
    open(u, { "zai/glm-5", "openai/gpt-6" }, "none")
    u:press("z")
    u:press("g")
    u:press("l")
    local rows, fgs = frame_rows(u)
    local matched = {}
    for y, row in ipairs(rows) do
      if row:find("zai", 1, true) and row:find("glm-5", 1, true) then
        for x, char in ipairs(chars_of(row)) do
          if fgs[y][x] == "Rgb(255, 0, 255)" then
            matched[#matched + 1] = char
          end
        end
      end
    end
    assert.equal("zgl", table.concat(matched), "z of the provider, g and l of the model")
  end)

  it("filters across the provider and the model", function()
    local u = ui()
    open(u)
    u:press("g")
    u:press("p")
    u:press("t")
    local text = joined(u)
    assert.truthy(text:find("gpt-6", 1, true), "the openai model shows:\n" .. text)
    -- The status line names the current model, so the row's own spelling —
    -- the mark — is what says the zai rows are gone.
    assert.falsy(text:find("\u{25cf} glm", 1, true), "the zai rows are filtered out")
    u:press("<Esc>")

    -- The typed provider name finds its models too: the filter runs over
    -- the qualified id.
    u:eval([[rb.ui.pickers.open("model")]])
    u:press("z")
    u:press("a")
    u:press("i")
    text = joined(u)
    assert.truthy(text:find("glm-5", 1, true), "the zai models show:\n" .. text)
    assert.falsy(text:find("gpt-6", 1, true), "the openai row is filtered out")
  end)

  it("closes on Esc with no request at all", function()
    local u = ui()
    open(u)
    local before = #u:sent()
    u:press("<Esc>")
    assert.falsy(set_model(u), "no SetModel went out")
    assert.equal(before, #u:sent())
    assert.falsy(joined(u):find("Models", 1, true), "the window closed")
  end)

  it("opens on the cached list and asks for a fresh one", function()
    local u = ui()
    -- The list the snapshot holds (a `ModelList` the client reduced) draws
    -- at once, before any answer of this open lands.
    answer(u, MODELS, "glm-5")
    u:eval([[rb.ui.pickers.open("model")]])
    assert.truthy(joined(u):find("glm-5", 1, true), "the cached list drew")
    assert.truthy(asked_for_models(u), "the fresh list was asked for")
  end)

  it("refreshes from an answer keeping the query and the highlight", function()
    local u = ui()
    open(u)
    u:press("g")
    u:press("l")
    u:press("m")
    -- The new model lands BEFORE the current one, so the highlight can only
    -- stay put by following the value, not the index.
    answer(u, { "zai/glm-5-air", "zai/glm-5-mini", "zai/glm-5", "openai/gpt-6" }, "glm-5")
    local text = joined(u)
    assert.truthy(text:find("glm-5-mini", 1, true), "the new model shows:\n" .. text)
    assert.falsy(text:find("gpt-6", 1, true), "the query still filters")
    assert.truthy(text:find("glm", 1, true), "the query line still holds it")
    u:press("<CR>")
    local set = set_model(u)
    assert.truthy(set, "SetModel went out")
    assert.equal("zai/glm-5", set.model, "the highlight followed its item")
  end)

  it("closes on an empty answer with the providers hint", function()
    local u = ui()
    open(u)
    answer(u, {}, "")
    local text = joined(u)
    assert.falsy(text:find("Models", 1, true), "the window closed:\n" .. text)
    -- The hint is a notice, read from the message layer's history: the
    -- status line holds no events.
    local hints = 0
    for _, rec in ipairs(u:eval("return rb.ui.msg.history()")) do
      if rec.text:find("No registered providers. Open /providers to register one.", 1, true) then
        hints = hints + 1
      end
    end
    assert.equal(1, hints, "the hint is one notice")
    assert.falsy(set_model(u), "no SetModel went out")
  end)

  it("draws a scrollbar over a long list", function()
    local u = ui([[rb.opt.ui.scrollbar = { track = ".", thumb = "#" }]])
    local models = {}
    for index = 1, 40 do
      models[index] = string.format("zai/m%02d", index)
    end
    open(u, models, "m01")
    assert.truthy(joined(u):find("#", 1, true), "the thumb shows")
  end)

  it("takes a paste into the query, not the input", function()
    local u = ui()
    open(u)
    u:paste("glm")
    local text = joined(u)
    assert.truthy(text:find("glm-5", 1, true), "the paste filtered the list:\n" .. text)
    assert.falsy(text:find("gpt-6", 1, true))
    u:press("<Esc>")
    assert.equal("", u:eval("return rb.ui.input.get().text"), "the input never saw the paste")
  end)

  it("opens from the bare /model command and the /models alias", function()
    local u = ui()
    u:command("/model")
    answer(u)
    assert.truthy(joined(u):find("Models", 1, true), "the picker opened")
    u:press("<CR>")
    local set = set_model(u)
    assert.truthy(set, "SetModel went out")
    assert.equal("zai/glm-5", set.model)
    u:command("/models")
    assert.truthy(joined(u):find("Models", 1, true), "the alias opened it too")
  end)
end)

describe("the model picker's columns", function()
  it("take their order from rb.opt.ui.picker.columns.model", function()
    local u = ui([[
      rb.opt.ui.picker = { columns = { model = { "model", "provider", "context" } } }
    ]])
    open(u, MODELS, "glm-5", 200000)
    for _, row in ipairs(u:text()) do
      -- The marked row, not the status line's spelling of the model name.
      if row:find("\u{25cf} glm%-5", 1, false) then
        assert.truthy(row:find("zai", 1, true) > row:find("glm-5", 1, true),
          "the provider column sits right of the model:\n" .. row)
        return
      end
    end
    error("the current model's row never drew")
  end)

  it("style the model column from ui.picker.col.model", function()
    -- The group maps by position: the option has to name the columns for a
    -- theme's `ui.picker.col.model` to find the model's cells. The current
    -- model's name draws in `ui.picker.current` instead.
    local styled = ui([[
      rb.opt.ui.picker = { columns = { model = { "model", "provider", "context", "cost" } } }
      rb.ui.hl.set("ui.picker.col.model", { fg = "#123456" })
    ]])
    open(styled)
    local rows, fgs = frame_rows(styled)
    local found = false
    for y, row in ipairs(rows) do
      if row:find("gpt%-6", 1, false) then
        for x = 1, #row do
          if row:sub(x, x) ~= " " and fgs[y][x] == "Rgb(18, 52, 86)" then
            found = true
          end
        end
      end
    end
    assert.truthy(found, "the model column drew in the group's color")

    local plain = ui()
    open(plain)
    local _fgs
    rows, _fgs = frame_rows(plain)
    for y, row in ipairs(rows) do
      if row:find("gpt%-6", 1, false) then
        for x = 1, #row do
          assert.falsy(
            _fgs[y][x] == "Rgb(18, 52, 86)",
            "no column carries the color unprompted"
          )
        end
      end
    end
  end)

  it("draw the provider, window and price dimmed, the current model's name in the current group", function()
    local u = ui([[
      rb.ui.hl.set("ui.picker.dim", { fg = "#445566" })
      rb.ui.hl.set("ui.picker.current", { fg = "#00ff00" })
    ]])
    open(u, MODELS, "glm-5", 200000, DETAILS)
    local rows, fgs = frame_rows(u)
    local dim_provider, current_name = false, false
    for y, row in ipairs(rows) do
      local openai = row:find("openai", 1, true)
      if openai and fgs[y][openai] == "Rgb(68, 85, 102)" then
        dim_provider = true
      end
      local name = row:find("glm-5", 1, true)
      local zai = row:find("zai", 1, true)
      if zai and name and not row:find("glm-5-air", 1, true)
        and fgs[y][name] == "Rgb(0, 255, 0)" then
        current_name = true
      end
    end
    assert.truthy(dim_provider, "the provider draws dimmed")
    assert.truthy(current_name, "the current model's name draws in ui.picker.current")
  end)

  it("a picker.row hook keyed to the model rewrites a row, ctx.default keeps the rest", function()
    local u = ui([[
      rb.ui.hook.set("picker.row", function(vm, ctx)
        if vm.value.current then
          return { { text = "MARKED" }, ctx.default()[2] }
        end
      end, { key = "model" })
    ]])
    open(u)
    local text = joined(u)
    assert.truthy(text:find("MARKED", 1, true), "the hook's cell shows:\n" .. text)
    assert.truthy(text:find("glm-5", 1, true), "the built-in model cell stands in")
    assert.truthy(text:find("zai", 1, true), "an untouched row keeps its provider")
    assert.truthy(text:find("gpt-6", 1, true), "an untouched row keeps its own columns")
  end)

  it("keeps the built-in columns when the hook raises", function()
    local u = ui([[
      rb.ui.hook.set("picker.row", function() error("no rows today") end, { key = "model" })
    ]])
    open(u)
    assert.truthy(joined(u):find("\u{25cf} zai", 1, true), "the built-in columns drew")
  end)
end)

describe("the model picker's surface", function()
  it("runs a replacement in place of the built-in, and restore brings it back", function()
    local u = ui([[
      rb.ui.replace("picker.model", function(opts)
        SEEN_SESSION = opts.session_id
        rb.ui.picker.open({
          id = "instead",
          title = "REPLACED",
          items = { { label = "one" } },
          on_select = function() end,
        })
        return true
      end)
    ]])
    u:eval([[rb.ui.pickers.open("model")]])
    assert.truthy(joined(u):find("REPLACED", 1, true), "the replacement drew")
    assert.equal("s-1", u:eval("return SEEN_SESSION"), "the opts carry the session")
    assert.falsy(asked_for_models(u), "the replacement asked the daemon for nothing")
    u:press("<Esc>")

    u:eval([[rb.ui.restore("picker.model")]])
    u:eval([[rb.ui.pickers.open("model")]])
    local text = joined(u)
    assert.falsy(text:find("REPLACED", 1, true), "the replacement is gone:\n" .. text)
    assert.truthy(text:find("Models", 1, true), "the shipped picker is back")
    assert.truthy(asked_for_models(u), "the built-in asked for its models")
  end)

  it("falls back to the built-in when a replacement raises", function()
    local u = ui([[
      rb.ui.replace("picker.model", function() error("no models today") end)
    ]])
    u:eval([[rb.ui.pickers.open("model")]])
    local text = joined(u)
    assert.truthy(text:find("Models", 1, true), "the built-in opened:\n" .. text)
    assert.truthy(asked_for_models(u), "the built-in asked for its models")
    assert.truthy(text:find("no models today", 1, true), "the failure is one notice")
  end)

  it("a user replacement beats a plugin's, and restore uncovers the plugin's", function()
    -- The shipped opener is the chain's built-in, under every replacement.
    local files = {
      ["plugins/demo/plugin.json"] = '{ "name": "demo", "version": "1.0.0" }',
      ["plugins/demo/ui/surface.lua"] = [[
        rb.ui.replace("picker.model", function()
          rb.ui.picker.open({
            id = "plug",
            title = "PLUGIN",
            items = { { label = "p" } },
            on_select = function() end,
          })
          return true
        end)
      ]],
      ["init.lua"] = [[
        rb.ui.replace("picker.model", function()
          rb.ui.picker.open({
            id = "user",
            title = "USERWINS",
            items = { { label = "u" } },
            on_select = function() end,
          })
          return true
        end)
      ]],
    }
    local u = rb.test.ui({
      size = { width = 100, height = 40 },
      plugin_dirs = { "plugins/demo" },
      files = files,
    })
    u:eval([[rb.ui.pickers.open("model")]])
    assert.truthy(joined(u):find("USERWINS", 1, true), "the user's replacement wins")
    u:press("<Esc>")
    -- The user's restore takes the user's entry off the stack, and the
    -- plugin's shows from one rank below.
    u:eval([[rb.ui.restore("picker.model")]])
    u:eval([[rb.ui.pickers.open("model")]])
    local text = joined(u)
    assert.falsy(text:find("USERWINS", 1, true), "the user's is off the stack:\n" .. text)
    assert.truthy(text:find("PLUGIN", 1, true), "the plugin's replacement runs next")
  end)
end)
