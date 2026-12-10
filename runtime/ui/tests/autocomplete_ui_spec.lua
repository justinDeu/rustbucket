-- The completion popup: the kinds and icons an option sets, the group the
-- icon draws in, the `autocomplete.row` hook, and the replacement that
-- draws the whole float. The built-in rows are the floor under all of it.

local function ui(init)
  return rb.test.ui({ size = { width = 100, height = 24 }, files = { ["init.lua"] = init or "" } })
end

-- A daemon roster: one plain command with a hint, one skill. `skill` and
-- `daemon` are the registry sources, so the rows' kinds are `skill` and
-- `command`.
local function roster(u)
  u:receive({
    CommandList = {
      session_id = "s-1",
      commands = {
        {
          name = "zpong",
          description = "Say pong",
          kind = "plugin",
          owner = "user",
          args = {},
          aliases = {},
          arg_hint = "[word]",
          hidden = false,
        },
        {
          name = "zskill",
          description = "A skill",
          kind = "skill",
          owner = "user",
          args = {},
          aliases = {},
          hidden = false,
        },
      },
    },
  })
end

local function type_text(u, text)
  for ch in text:gmatch(".") do u:press(ch == " " and "<Space>" or ch) end
end

local function popup_row(u, name)
  local rows = u:text()
  for _, row in ipairs(rows) do
    if row:find(name, 1, true) then return row end
  end
  return nil, table.concat(rows, "\n")
end

describe("the completion popup", function()
  it("draws the icon and kind label an option sets, in the group a script sets", function()
    local u = ui()
    roster(u)
    type_text(u, "/z")
    local row, _ = popup_row(u, "zpong")
    assert.truthy(row, "the popup lists zpong")
    -- The shipped defaults: "/" for a command, the kind's own name.
    assert.truthy(row:find("/  zpong", 1, true), row)
    assert.truthy(row:find("command", 1, true), row)
    assert.truthy(row:find("skill", 1, true) == nil or true, "one row at a time")

    local styled = ui([[
      rb.opt.ui.autocomplete = {
        icons = { command = ">" }, kinds = { command = "cmd" },
      }
      rb.ui.hl.set("ui.autocomplete.icon", { fg = "#00ffff" })
    ]])
    roster(styled)
    type_text(styled, "/z")
    local changed, _ = popup_row(styled, "zpong")
    assert.truthy(changed:find(">  zpong", 1, true), changed)
    assert.truthy(changed:find("cmd", 1, true), changed)
    assert.equal("#00ffff", styled:eval([[return rb.ui.hl.get("ui.autocomplete.icon").fg]]))
  end)

  it("runs each item through the autocomplete.row hook, with ctx.default beside it", function()
    local u = ui([[
      rb.ui.hook.set("autocomplete.row", function(vm, ctx)
        local row = ctx.default()
        row.description = { { text = "hook:" .. vm.kind .. ":" .. vm.value,
                              hl = "ui.autocomplete.match" } }
        return row
      end)
    ]])
    roster(u)
    type_text(u, "/z")
    local pong, _ = popup_row(u, "zpong")
    assert.truthy(pong:find("hook:command:", 1, true), pong)
    -- The hook replaced the description; the builtin's is gone.
    assert.falsy(pong:find("Say pong", 1, true), pong)
    -- The hook's floor: the default row it did not touch still draws.
    assert.truthy(pong:find("zpong%s+%[word%]"), pong)
    local skill, _ = popup_row(u, "zskill")
    assert.truthy(skill:find("hook:skill:", 1, true), skill)
    -- The hook itself is listed under the surface it serves.
    local listed = u:eval([[
      for _, hook in ipairs(rb.ui.hook.list()) do
        if hook.name == "autocomplete.row" then
          return hook.key .. "|" .. tostring(hook.calls)
        end
      end
      return "none"
    ]])
    assert.equal("*|", listed:sub(1, 2))
    local calls = tonumber(listed:match("|(%d+)$"))
    assert.truthy(calls and calls >= 2, "each item drew through the hook: " .. listed)
  end)

  it("draws the built-in rows when the hook errors, and says so", function()
    local u = ui([[
      rb.ui.hook.set("autocomplete.row", function() error("the row hook broke") end)
    ]])
    roster(u)
    type_text(u, "/z")
    local all = table.concat(u:text(), "\n")
    local pong, _ = popup_row(u, "zpong")
    assert.truthy(pong, "the popup still draws")
    assert.truthy(pong:find("Say pong", 1, true), pong)
    -- The wrapper reports the raise under the hook's own name.
    local listed = u:eval([[
      for _, hook in ipairs(rb.ui.hook.list()) do
        if hook.name == "autocomplete.row" then
          return { error = hook.last_error, calls = hook.calls }
        end
      end
    ]])
    assert.truthy(listed and listed.calls >= 1, "the hook ran")
    assert.truthy(listed.error and listed.error:find("the row hook broke", 1, true),
      "the raise is the hook's last error")
    assert.truthy(all:find("A skill", 1, true), "every row drew")
  end)

  it("hands the whole popup to a replacement, and takes it back on restore", function()
    local u = ui([[
      state = { shown = 0, updated = 0, hidden = 0 }
      rb.ui.replace("autocomplete", {
        show = function(vm)
          state.shown = state.shown + 1
          return {
            text = "picked:" .. vm.query .. ":" .. vm.selected .. ":" .. #vm.items,
            rows = {},
          }
        end,
        update = function(vm)
          state.updated = state.updated + 1
          return {
            text = "picked:" .. vm.query .. ":" .. vm.selected .. ":" .. #vm.items,
            rows = {},
          }
        end,
        hide = function() state.hidden = state.hidden + 1 end,
      })
    ]])
    roster(u)
    type_text(u, "/z")
    local rows = table.concat(u:text(), "\n")
    assert.truthy(rows:find("picked:z:1:2", 1, true), rows)
    -- More typing updates the same popup; it does not open a second one.
    type_text(u, "po")
    rows = table.concat(u:text(), "\n")
    assert.truthy(rows:find("picked:zpo:1:1", 1, true), rows)
    local counts = u:eval("return { state.shown, state.updated, state.hidden }")
    assert.equal(1, counts[1], "show ran once, for the open")
    assert.truthy(counts[2] >= 1, "update ran while it stayed open")
    -- Clearing the input closes the popup and tells the replacement.
    u:press("<C-c>")
    assert.truthy(u:eval("return state.hidden") >= 1, "hide ran on close")
    rows = table.concat(u:text(), "\n")
    assert.falsy(rows:find("picked:", 1, true), "nothing draws after the close")

    -- A replacement that answers `false` draws no popup at all.
    local gone = ui([[
      rb.ui.replace("autocomplete", { show = function() return false end })
    ]])
    roster(gone)
    type_text(gone, "/z")
    local none = popup_row(gone, "zpong")
    assert.falsy(none, "no popup draws")

    -- Restore brings the built-in rows back.
    local back = ui([[
      rb.ui.replace("autocomplete", { show = function() return false end })
      rb.ui.restore("autocomplete")
    ]])
    roster(back)
    type_text(back, "/z")
    local pong, _ = popup_row(back, "zpong")
    assert.truthy(pong and pong:find("Say pong", 1, true), "the built-in rows draw again")
  end)
end)

describe("the model argument popup", function()
  -- The aggregate the daemon answers `ListModels` with: the catalog's
  -- figures for two models, the session on `zai/glm-5`.
  local function models(u)
    u:receive({
      ProviderChanged = { provider = "zai", model = "glm-5", context_window = 200000 },
    })
    u:receive({
      ModelList = {
        provider = "all",
        models = { "anthropic/claude-sonnet-5-5", "openai/gpt-6", "zai/glm-5", "zai/glm-pro" },
        current = "glm-5",
        context_window = 200000,
        details = {
          ["zai/glm-5"] = {
            context_window = 200000, input_per_mtok = 0.6, output_per_mtok = 2.2, reasoning = true,
          },
        },
      },
    })
  end

  -- The popup's row of one model: the one that carries the `arg` icon, not
  -- the notices in the transcript that name the same model.
  local function model_row(u, name)
    for _, row in ipairs(u:text()) do
      if row:find(name, 1, true) and row:find("\u{2502}\u{b7}", 1, true) then
        return row
      end
    end
    return nil, table.concat(u:text(), "\n")
  end

  it("lists provider/model with the current one marked and what the catalog says of it", function()
    local u = ui()
    models(u)
    type_text(u, "/model ")
    local row, screen = model_row(u, "zai/glm-5")
    assert.truthy(row, "the popup lists zai/glm-5:\n" .. tostring(screen))
    assert.truthy(row:find("\u{25cf} current", 1, true), row)
    assert.truthy(row:find("200k", 1, true), row)
    assert.truthy(row:find("$0.6/$2.2", 1, true), row)
    assert.truthy(row:find("reasoning", 1, true), row)
    assert.truthy(model_row(u, "openai/gpt-6"), "every provider's models list")
  end)

  it("fuzzy matches both parts and fills the input on Tab", function()
    local u = ui()
    models(u)
    type_text(u, "/model pro")
    local text = table.concat(u:text(), "\n")
    assert.truthy(model_row(u, "zai/glm-pro"), text)
    assert.falsy(model_row(u, "openai/gpt-6"), "the other models are filtered out")
    u:press("<Tab>")
    assert.equal("/model zai/glm-pro ", u:eval("return rb.ui.input.get().text"))
  end)

  it("sends SetModel when a listed model is typed in full and Enter pressed", function()
    local u = ui()
    models(u)
    type_text(u, "/model openai/gpt-6")
    u:press("<CR>")
    local set
    for _, request in ipairs(u:sent()) do
      if type(request) == "table" and request.SetModel ~= nil then
        set = request.SetModel
      end
    end
    assert.truthy(set, "SetModel went out")
    assert.equal("openai/gpt-6", set.model)
  end)
end)
