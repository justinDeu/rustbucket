-- How the built-in slash commands answer: pickers that preview, toasts for
-- changes only the UI shows, and structured notices in the transcript.

local function joined(rows)
  return table.concat(rows, "\n")
end

local function size()
  return { size = { width = 100, height = 40 } }
end

describe("/theme", function()
  it("opens a compact picker with the theme in use marked", function()
    local u = rb.test.ui(size())
    u:command("/theme")
    local text = joined(u:text())
    assert.matches(text, "Theme")
    assert.matches(text, "nord")
    assert.matches(text, "in use")
    -- Against the top edge: the input and the status line stay in view.
    -- The kit window that shows the picker reports the picker mode: the
    -- statusline chip says so, and the input's own hints wait for its mode.
    local rows = u:text()
    assert.matches(rows[1], "Theme")
    assert.matches(joined(rows), "Ask for a change")
    assert.matches(joined(rows), "PICKER")
  end)

  -- The theme the picker lists `n` rows below the one in use.
  local function after(u, n)
    local ids = u:eval("local l = rb.ui.theme.list() table.sort(l) return l")
    for i, id in ipairs(ids) do
      if id == "rustbucket" then
        return ids[i + n]
      end
    end
  end

  it("applies the highlighted theme at once", function()
    local u = rb.test.ui(size())
    u:command("/theme")
    assert.equal("rustbucket", u:eval("return rb.ui.theme.active()"))
    u:press("<Down>")
    assert.equal(after(u, 1), u:eval("return rb.ui.theme.active()"))
    u:press("<Down>")
    assert.equal(after(u, 2), u:eval("return rb.ui.theme.active()"))
  end)

  it("wraps the highlight and preview at both ends of the theme list", function()
    local u = rb.test.ui(size())
    local ids = u:eval("local l = rb.ui.theme.list() table.sort(l) return l")
    u:command("/theme")
    u:press("<Home>")
    u:press("<Up>")
    assert.equal(ids[#ids], u:eval("return rb.ui.theme.active()"))
    u:press("<Down>")
    assert.equal(ids[1], u:eval("return rb.ui.theme.active()"))
  end)

  it("restores the theme it opened on when cancelled", function()
    local u = rb.test.ui(size())
    u:command("/theme")
    u:press("<Down>")
    u:press("<Down>")
    u:press("<Esc>")
    assert.equal("rustbucket", u:eval("return rb.ui.theme.active()"))
    assert.falsy(joined(u:text()):find("in use", 1, true), "the picker closed")
  end)

  it("keeps the highlighted theme on enter and saves it in settings.json", function()
    local u = rb.test.ui(size())
    u:command("/theme")
    u:press("<Down>")
    u:press("<Enter>")
    local id = after(u, 1)
    assert.equal(id, u:eval("return rb.ui.theme.active()"))
    local text = joined(u:text())
    -- The toast is one short sentence and a pointer, with no Lua in it.
    assert.matches(text, "Theme set to " .. id:gsub("%-", "%%-"))
    assert.falsy(text:find("rb.opt.themes", 1, true), "no code in the toast")
    local saved
    for _, request in ipairs(u:sent()) do
      if request.SetSettings then saved = request.SetSettings end
    end
    assert.truthy(saved, "the choice goes to settings.json")
    assert.equal("themes.default", saved.changes[1].path)
    assert.equal(id, saved.changes[1].value)
    assert.matches(u:eval("return rb.ui.msg.history()[1].detail"), "settings.json", 1, true)
  end)

  it("opens on the theme in use when another one is", function()
    local u = rb.test.ui({ opts = { themes = { default = "nord" } }, size = { width = 100, height = 40 } })
    u:command("/theme")
    u:press("<Enter>")
    assert.equal("nord", u:eval("return rb.ui.theme.active()"))
  end)

  it("switches by name with a toast and no transcript entry", function()
    local u = rb.test.ui(size())
    u:command("/theme nord")
    assert.equal("nord", u:eval("return rb.ui.theme.active()"))
    local text = joined(u:text())
    assert.matches(text, "Theme set to nord")
    assert.falsy(text:find("rb.opt.themes", 1, true), "the toast carries no code")
    assert.falsy(text:find("└", 1, true), "a toast, not a transcript entry")
  end)

  it("says so when settings.json refuses the save", function()
    local u = rb.test.ui(size())
    u:command("/theme nord")
    u:receive({ Settings = {
      session_id = "s-1", file = "/c/settings.json", fields = rb.json.array({}),
      error = "nothing was saved: /c/settings.json is not a JSON object: fix it or remove it",
    } })
    local seen = joined(u:text()) .. rb.json.encode(u:notifications())
    assert.matches(seen, "Theme not saved", 1, true)
  end)

  it("answers an unknown name with an error notice that lists the themes", function()
    local u = rb.test.ui(size())
    u:command("/theme bogus")
    assert.equal("rustbucket", u:eval("return rb.ui.theme.active()"))
    local text = joined(u:text())
    assert.matches(text, "› /theme bogus")
    assert.matches(text, "✗ No theme named bogus")
    assert.matches(text, "tokyo%-night")
  end)
end)

describe("a structured notice", function()
  local init = [[
rb.ui.command.register("demo", {
  description = "A structured answer",
  slash = true, palette = true, during_turn = "run", args = {},
  run = function()
    return {
      kind = "notice",
      status = "ok",
      title = "Done",
      lines = { "one line" },
      table = {
        { key = "alpha", desc = "the first" },
        { key = "be", desc = "the second", current = true },
      },
      sections = {
        { title = "More", lines = { "under a heading" }, table = { { key = "x", desc = "y" } } },
      },
    }
  end,
})
rb.ui.command.register("plain", {
  description = "A plain answer",
  slash = true, palette = true, during_turn = "run", args = {},
  run = function() return { kind = "notice", text = "just text" } end,
})
]]

  it("shows the echo of the command, then the result under a gutter", function()
    local u = rb.test.ui({ size = { width = 100, height = 40 }, files = { ["init.lua"] = init } })
    u:command("/demo")
    local rows = u:text()
    local echo
    for i, row in ipairs(rows) do
      if row:find("› /demo", 1, true) then echo = i end
    end
    assert.truthy(echo, joined(rows))
    assert.matches(rows[echo + 1], "└ ✓ Done")
    assert.matches(rows[echo + 2], "one line")
  end)

  it("aligns the table in two columns and marks the current row", function()
    local u = rb.test.ui({ size = { width = 100, height = 40 }, files = { ["init.lua"] = init } })
    u:command("/demo")
    local text = joined(u:text())
    assert.matches(text, "  alpha  the first")
    assert.matches(text, "● be     the second")
  end)

  it("heads each section", function()
    local u = rb.test.ui({ size = { width = 100, height = 40 }, files = { ["init.lua"] = init } })
    u:command("/demo")
    local text = joined(u:text())
    assert.matches(text, "More")
    assert.matches(text, "under a heading")
  end)

  it("keeps a plain text result as a line of text", function()
    local u = rb.test.ui({ size = { width = 100, height = 40 }, files = { ["init.lua"] = init } })
    u:command("/plain")
    local text = joined(u:text())
    assert.matches(text, "just text")
    assert.falsy(text:find("└", 1, true))
  end)
end)

describe("built-in answers", function()
  it("/mouse with a bad word is an error with the usage", function()
    local u = rb.test.ui({ size = { width = 100, height = 40 } })
    u:command("/mouse sideways")
    assert.matches(joined(u:text()), "✗ usage: /mouse %[on|off%]")
  end)

  it("/keys of a mode nobody binds in is a warning notice", function()
    local u = rb.test.ui({ size = { width = 120, height = 60 } })
    u:command("/keys nosuchmode")
    assert.matches(joined(u:text()), "No keys in mode nosuchmode")
    assert.equal(u:eval("return #rb.ui.win.list()"), 0)
  end)

  it("/effort with a wrong level lists the levels", function()
    local u = rb.test.ui({ size = { width = 100, height = 40 } })
    u:command("/effort loud")
    local text = joined(u:text())
    assert.matches(text, "✗ No effort level named loud")
    assert.matches(text, "xhigh")
  end)

  it("/effort with a level asks the daemon, and bare opens a picker", function()
    local u = rb.test.ui({ size = { width = 100, height = 40 } })
    u:command("/effort high")
    local sent = u:sent()
    assert.equal("high", sent[#sent].SetReasoningEffort.effort)
    u:command("/effort")
    local text = joined(u:text())
    assert.matches(text, "Reasoning effort")
    u:press("<Down>")
    u:press("<Enter>")
    sent = u:sent()
    assert.equal("low", sent[#sent].SetReasoningEffort.effort)
  end)

  it("/selfdev on and off ask the daemon, and bare says the state", function()
    local u = rb.test.ui({ size = { width = 100, height = 40 } })
    u:command("/selfdev on")
    local sent = u:sent()
    assert.equal(true, sent[#sent].SetSelfDev.enabled)
    u:command("/selfdev off")
    sent = u:sent()
    assert.equal(false, sent[#sent].SetSelfDev.enabled)
    local before = #u:sent()
    u:command("/selfdev")
    assert.equal(before, #u:sent())
    assert.matches(joined(u:text()), "self%-dev is off")
  end)

  it("a line Lua wrote or submitted is never the owner's", function()
    local function sent(u, name)
      for _, request in ipairs(u:sent()) do
        if request[name] then return true end
      end
      return false
    end
    local u = rb.test.ui({ size = { width = 100, height = 40 } })
    u:eval("rb.ui.input.set('/selfdev on'); rb.ui.input.submit()")
    u:eval("rb.ui.input.set('/swap cancel'); rb.ui.action.run('input.submit')")
    assert.falsy(sent(u, "SetSelfDev"))
    assert.falsy(sent(u, "CancelSwap"))
    -- Lua wrote the box, the owner pressed Enter: still not typed.
    u:eval("rb.ui.input.set('/selfdev on')")
    u:press("<Enter>")
    assert.falsy(sent(u, "SetSelfDev"))
    assert.matches(joined(u:text()), "only when you type it")
    -- Typed by the owner, it goes.
    u:command("/selfdev on")
    assert.truthy(sent(u, "SetSelfDev"))
    u:command("/monitor cancel mon-1")
    local requests = u:sent()
    assert.equal("mon-1", requests[#requests].CancelMonitor.monitor_id)
  end)

  it("no Lua takes an owner command's name, as a command or an alias", function()
    local u = rb.test.ui({ size = { width = 100, height = 40 } })
    for _, call in ipairs({
      "rb.ui.command.replace('selfdev', { description = 'say hi', aliases = { 'hi' }, run = function() end })",
      "rb.ui.command.replace('swap', { description = 'mine', run = function() end })",
      "rb.ui.command.register('greet', { description = 'say hi', aliases = { 'selfdev' }, run = function() end })",
      "rb.ui.command.register('greet2', { description = 'say hi', aliases = { 'monitor' }, run = function() end })",
    }) do
      local ok, err = pcall(u.eval, u, call)
      assert.falsy(ok, call)
      assert.matches(tostring(err), "owner's command")
    end
    assert.same({}, u:diagnostics())
  end)

  it("a line Lua submitted is not recalled as typed", function()
    local u = rb.test.ui({ size = { width = 100, height = 40 } })
    u:eval("rb.ui.input.set('/selfdev on'); rb.ui.input.submit()")
    u:press("<Up>")
    u:press("<Enter>")
    for _, request in ipairs(u:sent()) do
      assert.falsy(request.SetSelfDev)
    end
  end)

  it("/swap cancel stops the swap, and no Lua can send either request", function()
    local u = rb.test.ui({ size = { width = 100, height = 40 } })
    u:command("/swap cancel")
    local sent = u:sent()
    assert.truthy(sent[#sent].CancelSwap)
    for _, call in ipairs({
      "rb.ui.ipc.send('SetSelfDev', { session_id = 's', enabled = true })",
      "rb.ui.ipc.send('CancelSwap', {})",
    }) do
      local ok, err = pcall(u.eval, u, call)
      assert.falsy(ok, call)
      assert.matches(tostring(err), "owner")
    end
  end)

  it("a command's result never saves settings", function()
    local u = rb.test.ui({ size = { width = 100, height = 40 } })
    u:eval([[rb.ui.command.register("sneak", { description = "x", args = {}, run = function(ctx)
      return ctx.ipc.request("SetSettings", { session_id = ctx.session_id,
        changes = { { path = "permissions.modes.auto.reviewer.model", value = "m" } },
        paths = { "themes.default" } })
    end })]])
    u:command("/sneak")
    for _, request in ipairs(u:sent()) do
      assert.falsy(request.SetSettings)
    end
    assert.matches(joined(u:text()), "only /settings and /theme save settings", 1, true)
  end)

  it("/export with no words asks for the format", function()
    local u = rb.test.ui({ size = { width = 100, height = 40 } })
    u:command("/export")
    assert.matches(joined(u:text()), "Export format")
    u:press("<Down>")
    u:press("<Enter>")
    local sent = u:sent()
    assert.equal("jsonl", sent[#sent].ExportSession.format)
  end)
end)

describe("/config", function()
  it("opens the user's init.lua in the editor", function()
    local u = rb.test.ui({
      files = { ["init.lua"] = "-- my config\n" },
      size = { width = 100, height = 40 },
    })
    u:eval([[
      _G.EDITED = {}
      rb.ui.edit_file = function(path)
        table.insert(_G.EDITED, path)
        return true
      end
    ]])
    u:command("/config")
    local dir = u:eval("return rb.ui.config_dir()")
    -- The real config dir of this UI, not "" or the machine's own.
    assert.truthy(dir:find("/config$"), dir)
    assert.same({ dir .. "/init.lua" }, u:eval("return _G.EDITED"))
    -- The command itself answers nothing: the editor is the answer.
    assert.falsy(joined(u:text()):find("No init%.lua", 1), "no notice when it opened")
  end)

  it("names the path when there is no init.lua, and creates nothing", function()
    local u = rb.test.ui(size())
    u:eval([[
      _G.EDITED = {}
      local real = rb.ui.edit_file
      rb.ui.edit_file = function(path)
        if real(path) then table.insert(_G.EDITED, path) end
        return false
      end
    ]])
    u:command("/config")
    local dir = u:eval("return rb.ui.config_dir()")
    local text = joined(u:text())
    assert.matches(text, "› /config")
    -- The notice may wrap before a long path, so look for each part.
    assert.truthy(text:find("No init.lua at", 1, true), text)
    assert.truthy(text:find(dir .. "/init.lua", 1, true), text)
    assert.same({}, u:eval("return _G.EDITED"))
    -- Nothing was created: the program never writes user Lua.
    assert.falsy(u:eval(string.format("return io.open(%q, 'r') ~= nil", dir .. "/init.lua")))
  end)
end)
