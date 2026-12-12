-- Keys take their slots by the rank of the owner that sets them. A taken key
-- is listed in /keys and the UI tab of /health, never an error.

local function joined(rows)
  return table.concat(rows, "\n")
end

local function slot(u, mode, key)
  return u:eval(string.format(
    [[for _, row in ipairs(rb.ui.keymap.list()) do
        if row.mode == %q and row.key == %q and not row.context then return row end
      end]],
    mode,
    key
  ))
end

-- A plugin of the session with two scripts. Its first binds a key the bundled
-- keymap holds; the second must still run.
local wordcount = {
  plugin_dirs = { "plugins/wordcount" },
  files = {
    ["plugins/wordcount/plugin.json"] = '{ "name": "wordcount", "version": "1.0.0" }',
    ["plugins/wordcount/ui/a.lua"] = [[
      rb.ui.action.register("wordcount.toggle", function() end)
      rb.ui.keymap.set("insert", "<C-y>", "wordcount.toggle", { desc = "Count words" })
    ]],
    ["plugins/wordcount/ui/b.lua"] = [[
      rb.ui.action.register("wordcount.second_script", function() end)
    ]],
  },
}

local function with_user_binding(size)
  local spec = { plugin_dirs = wordcount.plugin_dirs, files = {}, size = size }
  for path, text in pairs(wordcount.files) do
    spec.files[path] = text
  end
  spec.files["init.lua"] = [[
    rb.ui.keymap.set('insert', '<C-y>', 'mouse.toggle')
  ]]
  return rb.test.ui(spec)
end

-- The plugin under test loads as a plugin of the session, so here ui
-- and wordcount have one rank and the first to load holds a key.
local function messages(u)
  local out = {}
  for _, d in ipairs(u:diagnostics()) do
    out[#out + 1] = d.message
  end
  return out
end

describe("a plugin that binds a taken key", function()
  it("is listed as shadowed and keeps loading", function()
    local u = rb.test.ui(wordcount)
    local row = slot(u, "insert", "<C-y>")
    assert.equal(row.owner, "plugin:ui")
    assert.equal(row.action, "copy.last_message")
    assert.equal(row.shadowed[1].owner, "plugin:wordcount")
    assert.equal(row.shadowed[1].action, "wordcount.toggle")
    local names = u:eval([[local out = {}
      for _, a in ipairs(rb.ui.action.list()) do out[a.name] = true end
      return out]])
    assert.truthy(names["wordcount.second_script"], "the second script ran")
    assert.same(messages(u), {
      "insert <C-y>: plugin:wordcount's wordcount.toggle is shadowed by plugin:ui's copy.last_message",
    })
  end)
end)

describe("the user's binding", function()
  it("wins over a plugin and says so in the diagnostics", function()
    local u = with_user_binding()
    local row = slot(u, "insert", "<C-y>")
    assert.equal(row.owner, "user")
    assert.equal(row.action, "mouse.toggle")
    assert.equal(row.shadowed[1].owner, "plugin:ui")
    assert.equal(row.shadowed[2].owner, "plugin:wordcount")
    local found = table.concat(messages(u), "\n")
    assert.matches(
      found,
      "insert <C%-y>: plugin:wordcount's wordcount%.toggle is shadowed by user's mouse%.toggle"
    )
  end)

  it("is listed by /keys with the claimants it shadows", function()
    local u = with_user_binding({ width = 160, height = 200 })
    u:command("/keys insert")
    local screen = joined(u:text())
    assert.matches(screen, "keys")
    assert.matches(screen, "<C%-y>%s+mouse%.toggle%s+user")
    assert.matches(screen, "↳ copy%.last_message%s+plugin:ui%s+shadowed")
    assert.matches(screen, "↳ wordcount%.toggle%s+plugin:wordcount%s+shadowed")
  end)

  it("is in the notice /keys gives for output with no window", function()
    local u = with_user_binding()
    local notice = u:eval([[return require("rb.ui.keys_view").notice("insert")]])
    assert.equal(notice.kind, "notice")
    local rows = {}
    for _, row in ipairs(notice.sections[1].table) do
      rows[#rows + 1] = row.key .. " " .. row.desc
    end
    local text = table.concat(rows, "\n")
    assert.matches(text, "<C%-y> mouse%.toggle  user")
    assert.matches(text, "shadowed: plugin:wordcount's wordcount%.toggle")
  end)

  it("empties a key with unset, whatever binds it below", function()
    local u = rb.test.ui({
      plugin_dirs = wordcount.plugin_dirs,
      files = {
        ["plugins/wordcount/plugin.json"] = wordcount.files["plugins/wordcount/plugin.json"],
        ["plugins/wordcount/ui/a.lua"] = wordcount.files["plugins/wordcount/ui/a.lua"],
        ["init.lua"] = "rb.ui.keymap.unset('insert', '<C-y>')",
      },
    })
    local row = slot(u, "insert", "<C-y>")
    assert.equal(row.owner, "user")
    assert.falsy(row.action)
    assert.same(u:eval('return rb.ui.keymap.lookup("insert", "copy.last_message")'), {})
  end)
end)

describe("the /keys window's filter field", function()
  -- The window's id, nil once it closed.
  local function keys_win(u)
    return u:eval([[
      for _, w in ipairs(rb.ui.win.list()) do
        if w.name == "keys" then return w.id end
      end
    ]])
  end

  -- The query the host field holds.
  local function query(u)
    local id = keys_win(u)
    if not id then
      return nil
    end
    local field = u:eval(string.format("return rb.ui.field.get(%d, 'filter')", id))
    return field and field.value or ""
  end

  local function type_out(u, text)
    for c in text:gmatch(".") do
      u:press(c)
    end
  end

  local function open_keys()
    local u = with_user_binding({ width = 120, height = 30 })
    u:command("/keys")
    return u
  end

  it("owns the query and filters every tab at once, with the counts as badges", function()
    local u = open_keys()
    local screen = joined(u:text())
    assert.matches(screen, "filter keys")
    assert.equal(query(u), "")
    assert.matches(screen, "mode%s+key%s+action%s+owner")
    type_out(u, "wordcount")
    assert.equal(query(u), "wordcount")
    screen = joined(u:text())
    assert.matches(screen, "<C%-y>%s+mouse%.toggle%s+user")
    assert.matches(screen, "↳ wordcount%.toggle%s+plugin:wordcount%s+shadowed")
    assert.matches(screen, "%sall%s+1%s")
    assert.matches(screen, "insert%s+1%s")
    assert.falsy(screen:find("No key matches"))
  end)

  it("says so when nothing matches", function()
    local u = open_keys()
    type_out(u, "zzz")
    assert.equal(query(u), "zzz")
    assert.matches(joined(u:text()), "No key matches")
  end)

  it("clears the query on Esc and C-u before Esc closes the window", function()
    local u = open_keys()
    type_out(u, "zzz")
    u:press("<Esc>")
    assert.equal(query(u), "")
    assert.truthy(keys_win(u), "the first Esc clears the query, not the window")
    local screen = joined(u:text())
    assert.matches(screen, "filter keys")
    assert.falsy(screen:find("No key matches", 1, true))
    type_out(u, "user")
    assert.equal(query(u), "user")
    u:press("<C-u>")
    assert.equal(query(u), "")
    assert.truthy(keys_win(u), "C-u clears the query")
    u:press("<Esc>")
    assert.falsy(keys_win(u), "Esc on an empty query closes the window")
  end)

  it("switches tabs with Tab and S-Tab while every printable character types", function()
    local u = with_user_binding({ width = 140, height = 200 })
    u:command("/keys")
    assert.matches(joined(u:text()), "insert%s+<C%-y>%s+mouse%.toggle")
    u:press("<Tab>")
    assert.falsy(joined(u:text()):find("insert%s+<C%-y>"), "a mode tab lists no mode column")
    assert.truthy(keys_win(u), "Tab switches the tab, not the window")
    u:press("<S-Tab>")
    assert.matches(joined(u:text()), "insert%s+<C%-y>%s+mouse%.toggle")
    type_out(u, "42")
    assert.equal(query(u), "42")
  end)

  it("routes the arrows to the table and leaves the query alone", function()
    local u = open_keys()
    type_out(u, "mouse")
    assert.equal(query(u), "mouse")
    u:press("<Down>")
    u:press("<Up>")
    assert.equal(query(u), "mouse")
    assert.truthy(keys_win(u), "the arrows move the table, not the window")
    u:press("<BS>")
    u:press("<BS>")
    u:press("<BS>")
    u:press("<BS>")
    u:press("<BS>")
    assert.equal(query(u), "")
    assert.matches(joined(u:text()), "mode%s+key%s+action%s+owner")
  end)
end)

describe("the forms set and unset replaced", function()
  it("raise an error that names the replacement", function()
    local u = rb.test.ui()
    local replace = u:eval([[local ok, err = pcall(rb.ui.keymap.replace, "insert", "<C-y>", "quit")
      return err]])
    assert.matches(replace, "rb%.ui%.keymap%.replace is gone: use rb%.ui%.keymap%.set")
    local disable = u:eval([[local ok, err = pcall(rb.ui.keymap.disable, "insert", "<C-y>")
      return err]])
    assert.matches(disable, "rb%.ui%.keymap%.disable is gone: use rb%.ui%.keymap%.unset")
    local source = u:eval([[local ok, err = pcall(rb.ui.keymap.set, "insert", "<C-y>", "quit", { source = "x" })
      return err]])
    assert.matches(source, "`source` is gone")
  end)
end)

describe("the jump to the bottom", function()
  it("is Ctrl-End while typing and in navigation, under the transcript's own action", function()
    local u = rb.test.ui()
    for _, mode in ipairs({ "insert", "normal" }) do
      local row = slot(u, mode, "<C-End>")
      assert.truthy(row, mode .. " binds <C-End>")
      assert.equal("transcript.scroll_bottom", row.action)
      assert.matches(row.desc, "bottom")
    end
    -- G keeps jumping to the last item in navigation mode.
    assert.equal("transcript.cursor_last", slot(u, "normal", "G").action)
  end)

  it("has a pill that is on, worded from the rows and the key, and styled by its own group", function()
    local u = rb.test.ui()
    assert.equal(true, u:eval("return rb.opt.ui.transcript.jump_hint.enabled"))
    assert.matches(u:eval("return rb.opt.ui.transcript.jump_hint.text"), "{rows}.*{key}")
    assert.truthy(u:eval([[return rb.ui.hl.inspect("ui.transcript.jump_hint") ~= nil]]))
    local off = rb.test.ui({
      files = { ["init.lua"] = "rb.opt.ui.transcript.jump_hint = { enabled = false }" },
    })
    assert.equal(false, off:eval("return rb.opt.ui.transcript.jump_hint.enabled"))
  end)
end)
