-- The file picker built-in (`runtime/ui/lua/rb/ui/pickers/file.lua`): the
-- files of the working directory, the MCP resources and the entries of the
-- mention sources in one fixed list, the query on the picker's own line,
-- and the contracts around it: the `picker.row` hook keyed `file`, the
-- `columns` and `prompts` options, and `rb.ui.replace`.
--
-- The working directory of a spec's UI is its config directory, so the
-- `files` of `rb.test.ui` are the tree the picker lists.

local function ui(init, files)
  local all = { ["init.lua"] = init or "" }
  for name, text in pairs(files or {}) do
    all[name] = text
  end
  return rb.test.ui({ size = { width = 100, height = 40 }, files = all })
end

local function joined(u)
  return table.concat(u:text(), "\n")
end

-- How many times a plain needle shows on screen.
local function count(u, needle)
  local text, n, at = joined(u), 0, nil
  at = text:find(needle, 1, true)
  while at do
    n = n + 1
    at = text:find(needle, at + 1, true)
  end
  return n
end

local function type_text(u, text)
  for ch in text:gmatch(".") do
    u:press(ch == " " and "<Space>" or ch)
  end
end

local function input(u)
  return u:eval("local i = rb.ui.input.get(); return { i.text, i.cursor }")
end

describe("the file picker", function()
  it("opens on `@` with the files of the working directory", function()
    local u = ui(nil, { ["src/main.rs"] = "fn main() {}", ["src/lib.rs"] = "", ["README.md"] = "read" })
    u:press("@")
    local screen = joined(u)
    assert.truthy(screen:find("Files", 1, true), "the picker is titled:\n" .. screen)
    for _, path in ipairs({ "src/main.rs", "src/lib.rs", "README.md", "init.lua" }) do
      assert.truthy(screen:find(path, 1, true), path .. " is listed:\n" .. screen)
    end
    -- The `@` that opened it is all the input holds: the query is the
    -- picker's own line, with the `@` as its prefix.
    assert.same({ "@", 1 }, input(u))
    assert.truthy(screen:find("@", 1, true))
  end)

  it("types into its query, not the input, and filters the fixed list natively", function()
    local u = ui(nil, { ["src/main.rs"] = "", ["README.md"] = "" })
    u:press("@")
    type_text(u, "main")
    local screen = joined(u)
    assert.truthy(screen:find("@main", 1, true), "the query line shows what was typed:\n" .. screen)
    assert.truthy(screen:find("src/main.rs", 1, true), "the match is listed")
    assert.falsy(screen:find("README", 1, true), "the non-match is gone")
    assert.same({ "@", 1 }, input(u))
    -- A query nothing matches says so, still without touching the input.
    type_text(u, "zz")
    assert.truthy(joined(u):find("No matches.", 1, true))
    assert.same({ "@", 1 }, input(u))
  end)

  it("Enter replaces the `@` with the chosen path, cursor just past it", function()
    local u = ui(nil, { ["src/main.rs"] = "", ["README.md"] = "" })
    u:press("@")
    type_text(u, "main")
    u:press("<Enter>")
    assert.same({ "@src/main.rs", 12 }, input(u))
  end)

  it("Enter on the empty query chooses the first file", function()
    local u = ui(nil, { ["a.rs"] = "", ["src/main.rs"] = "" })
    u:press("@")
    u:press("<Enter>")
    assert.same({ "@a.rs", 5 }, input(u))
  end)

  it("Enter midline keeps the words around the mention", function()
    local u = ui(nil, { ["foo.rs"] = "" })
    -- The words after the `@` were never the query: a caller that names its
    -- own trigger owns the input state.
    u:eval('rb.ui.input.set("see @ more", 5)')
    u:eval('rb.ui.pickers.open("file", { trigger = 4 })')
    type_text(u, "foo")
    u:press("<Enter>")
    assert.same({ "see @foo.rs more", 11 }, input(u))
  end)

  it("Esc and Ctrl-c leave the `@` in the input", function()
    local u = ui(nil, { ["a.rs"] = "" })
    u:press("@")
    u:press("<Esc>")
    assert.falsy(joined(u):find("Files", 1, true), "the picker closed")
    assert.same({ "@", 1 }, input(u))
    u:press("@")
    u:press("<C-c>")
    assert.falsy(joined(u):find("Files", 1, true), "the picker closed again")
    assert.same({ "@@", 2 }, input(u))
  end)

  it("Backspace on the empty query closes the picker and takes the `@` back out", function()
    local u = ui(nil, { ["a.rs"] = "" })
    u:press("@")
    u:press("<BS>")
    assert.falsy(joined(u):find("Files", 1, true), "the picker closed")
    assert.same({ "", 0 }, input(u), "the `@` left with it")
  end)

  it("Backspace with a query edits the query and the picker stays open", function()
    local u = ui(nil, { ["src/main.rs"] = "", ["README.md"] = "" })
    u:press("@")
    type_text(u, "ma")
    u:press("<BS>")
    local screen = joined(u)
    assert.truthy(screen:find("Files", 1, true), "the picker is open")
    assert.truthy(screen:find("@m", 1, true), "the query lost one character:\n" .. screen)
    assert.same({ "@", 1 }, input(u))
  end)

  it("lists the MCP resources as server:uri and inserts the same", function()
    local u = ui(nil, { ["a.rs"] = "" })
    u:receive({
      McpResources = { session_id = "s-1", resources = {
        { server = "github", uri = "repo://docs", name = "docs" },
      } },
    })
    u:press("@")
    local screen = joined(u)
    assert.truthy(screen:find("github:repo://docs", 1, true), "the resource is listed:\n" .. screen)
    type_text(u, "docs")
    u:press("<Enter>")
    assert.same({ "@github:repo://docs", 19 }, input(u))
  end)

  it("joins the mention sources' entries, with their detail and their own insert", function()
    local u = ui([[
      rb.ui.mention.register("agents", function()
        return { { label = "@parser-fix", insert = "parser-fix ", detail = "agent · glm" } }
      end)
    ]], { ["a.rs"] = "" })
    u:press("@")
    local screen = joined(u)
    assert.truthy(screen:find("@parser-fix", 1, true), "the entry is listed:\n" .. screen)
    assert.truthy(screen:find("agent · glm", 1, true), "its detail shows beside it")
    type_text(u, "pars")
    u:press("<Enter>")
    assert.same({ "@parser-fix ", 12 }, input(u))
  end)

  it("asks the sources again per change of the query, and the query stays", function()
    local u = ui([[
      queries = {}
      rb.ui.mention.register("live", function(query)
        queries[#queries + 1] = query
        if query == "" then return {} end
        return { { label = "q-" .. query, detail = "asked again" } }
      end)
    ]], { ["src/main.rs"] = "", ["README.md"] = "" })
    u:press("@")
    assert.same({ "" }, u:eval("return queries"))
    u:press("a")
    assert.same({ "", "a" }, u:eval("return queries"))
    u:press("b")
    assert.same({ "", "a", "ab" }, u:eval("return queries"), "once per change")
    local screen = joined(u)
    assert.truthy(screen:find("q-ab", 1, true), "the refreshed entry is listed:\n" .. screen)
    assert.truthy(screen:find("@ab", 1, true), "the query line kept what was typed")
    assert.truthy(screen:find("asked again", 1, true), "the entry kept its shape")
    assert.falsy(screen:find("README", 1, true), "the fixed list still filters natively")
    assert.same({ "@", 1 }, input(u))
  end)

  it("builds the fixed part once, and only the script entries per keystroke", function()
    local u = ui([[
      rb.ui.mention.register("live", function(query)
        if query == "" then return {} end
        return { { label = "q-" .. query, detail = "asked again" } }
      end)
      counted = { opened = 0, refreshed = 0 }
      local real_open = rb.ui.picker.open
      rb.ui.picker.open = function(spec)
        counted.opened = counted.opened + #(spec.items or {})
        return real_open(spec)
      end
      local real_refresh = rb.ui.picker.refresh
      rb.ui.picker.refresh = function(id, items, opts)
        counted.refreshed = counted.refreshed + #items
        return real_refresh(id, items, opts)
      end
    ]], { ["src/main.rs"] = "", ["README.md"] = "", ["a.rs"] = "" })
    u:press("@")
    -- The fixed part was built once, where the picker opened: the three
    -- files and the config's init.lua, and nothing else.
    assert.same({ opened = 4, refreshed = 0 }, u:eval("return counted"))
    type_text(u, "ab")
    -- Two keystrokes rebuilt only the script entries, one item each.
    assert.same({ opened = 4, refreshed = 2 }, u:eval("return counted"),
      "the fixed part is not rebuilt per keystroke")
    assert.truthy(joined(u):find("q-ab", 1, true), "the entries arrived")
    -- The query filters the fixed list natively, and clearing it brings the
    -- files back: the group swap cost them nothing.
    u:press("<BS>")
    u:press("<BS>")
    assert.truthy(joined(u):find("src/main.rs", 1, true), "the files stayed")
  end)

  it("drops a script entry whose label a file already holds", function()
    local u = ui([[
      rb.ui.mention.register("shadow", function()
        return { { label = "dupe.txt", insert = "from-the-source" } }
      end)
    ]], { ["dupe.txt"] = "the file's own text" })
    u:press("@")
    assert.equal(1, count(u, "dupe.txt"), "one row, not two:\n" .. joined(u))
    type_text(u, "dupe")
    u:press("<Enter>")
    assert.same({ "@dupe.txt", 9 }, input(u), "the file keeps its own name")
  end)

  it("a source that fails costs only itself, once", function()
    local u = ui([[
      rb.ui.mention.register("good", function()
        return { { label = "@fix", insert = "fix " } }
      end)
      rb.ui.mention.register("bad", function() error("boom") end)
    ]], { ["a.rs"] = "" })
    -- The diagnostics that name the bad source, wrap-proof: read the
    -- report, not the screen.
    local function failures()
      local loud = {}
      for _, diag in ipairs(u:diagnostics()) do
        if tostring(diag.message):find("mention source bad", 1, true) then
          loud[#loud + 1] = diag.message
        end
      end
      return loud
    end
    u:press("@")
    local screen = joined(u)
    assert.truthy(screen:find("@fix", 1, true), "the good entry is listed:\n" .. screen)
    assert.truthy(screen:find("a.rs", 1, true), "the files are listed")
    assert.equal(1, #failures(), "the failure is one notice")
    -- The source runs again per change of the query; the report stays one.
    type_text(u, "x")
    assert.equal(1, #failures(), "still one, however often it ran: "
      .. table.concat(failures(), " | "))
  end)

  it("opens nothing when there is nothing to list", function()
    -- No files in the working directory, no resources, no sources with
    -- entries: the `@` stays in the input and no window opens.
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:press("@")
    assert.falsy(joined(u):find("Files", 1, true), "no picker:\n" .. joined(u))
    assert.same({ "@", 1 }, input(u))
  end)

  it("opens on the entries alone when there are no files", function()
    -- The fixed part is empty (a caller that hands over no paths, a session
    -- with no working directory), so the list is the script entries' group
    -- on its own: the picker still opens with something to choose.
    local u = ui([[
      rb.ui.mention.register("only", function()
        return { { label = "@parser-fix", insert = "parser-fix " } }
      end)
    ]])
    u:eval([[rb.ui.pickers.open("file", { paths = {} })]])
    local screen = joined(u)
    assert.truthy(screen:find("Files", 1, true), "the picker opened:\n" .. screen)
    assert.truthy(screen:find("@parser-fix", 1, true), "the entry is listed:\n" .. screen)
    assert.falsy(screen:find("init.lua", 1, true), "no file is listed:\n" .. screen)
    u:press("<Enter>")
    assert.same({ "@parser-fix ", 12 }, input(u))
  end)

  it("a caller that names its own trigger types no `@` of its own", function()
    local u = ui(nil, { ["a.rs"] = "" })
    u:eval('rb.ui.input.set("see ", 4)')
    u:eval('rb.ui.pickers.open("file", { trigger = 4 })')
    assert.same({ "see ", 4 }, input(u), "no byte was typed for the caller")
    u:press("<Enter>")
    assert.same({ "see @a.rs", 9 }, input(u))
  end)

  it("takes a paste into its query, not the input", function()
    local u = ui(nil, { ["src/main.rs"] = "", ["Cargo.toml"] = "" })
    u:press("@")
    u:paste("main.rs\n")
    local screen = joined(u)
    assert.truthy(screen:find("@main.rs", 1, true), "the paste joined the query:\n" .. screen)
    assert.truthy(screen:find("src/main.rs", 1, true))
    assert.falsy(screen:find("Cargo.toml", 1, true))
    assert.same({ "@", 1 }, input(u))
  end)
end)

describe("the file picker's surface", function()
  it("draws the cells a picker.row hook answers, keyed file", function()
    local u = ui([[
      rb.ui.hook.set("picker.row", function(vm, ctx)
        return { { text = "via " .. ctx.key } }
      end, { key = "file" })
    ]], { ["src/main.rs"] = "" })
    u:press("@")
    local screen = joined(u)
    assert.truthy(screen:find("via file", 1, true), "the hook's cells stand in:\n" .. screen)
    assert.falsy(screen:find("src/main.rs", 1, true), "the path gives way")
  end)

  it("keeps the paths when the hook raises", function()
    local u = ui([[
      rb.ui.hook.set("picker.row", function() error("no rows today") end, { key = "file" })
    ]], { ["src/main.rs"] = "" })
    u:press("@")
    assert.truthy(joined(u):find("src/main.rs", 1, true), "the built-in cells stand")
  end)

  it("names the cells of a row with the columns option", function()
    local u = ui([[rb.opt.ui.picker = { columns = { file = { "dir", "name" } } }]],
      { ["src/main.rs"] = "", ["a.rs"] = "" })
    u:press("@")
    local screen = joined(u)
    assert.truthy(screen:find("src/", 1, true), "the directory is its own cell:\n" .. screen)
    assert.truthy(screen:find("main.rs", 1, true), "the name is another")
    assert.falsy(screen:find("src/main.rs", 1, true), "the whole path is gone")
  end)

  it("takes its query prefix from prompts.file, over the shared prompt", function()
    local own = ui([[rb.opt.ui.picker = { prompt = "» ", prompts = { file = "@@" } }]],
      { ["a.rs"] = "" })
    own:press("@")
    own:press("x")
    assert.truthy(joined(own):find("@@x", 1, true), "the picker's own prefix:\n" .. joined(own))

    -- The shipped default of `prompts.file` is the `@` itself: the shared
    -- `prompt` does not take the file picker's prefix away.
    local shared = ui([[rb.opt.ui.picker = { prompt = "» " }]], { ["a.rs"] = "" })
    shared:press("@")
    shared:press("x")
    assert.truthy(joined(shared):find("@x", 1, true), "the `@` stands over the shared prompt:\n"
      .. joined(shared))
  end)

  it("runs a replacement in place of the shipped opener, and restore brings it back", function()
    local u = ui([[
      rb.ui.replace("picker.file", function(opts)
        rb.ui.picker.open({
          id = "instead",
          title = "MINE",
          items = { { label = opts.trigger and "kept the trigger" or "no trigger" } },
          on_select = function() end,
        })
        return true
      end)
    ]], { ["a.rs"] = "" })
    u:press("@")
    assert.truthy(joined(u):find("MINE", 1, true), "the replacement drew")
    assert.truthy(joined(u):find("kept the trigger", 1, true), "the opts carry the trigger")
    u:press("<Esc>")

    u:eval('rb.ui.restore("picker.file")')
    u:press("@")
    local screen = joined(u)
    assert.falsy(screen:find("MINE", 1, true), "the replacement is gone")
    assert.truthy(screen:find("Files", 1, true), "the shipped picker is back")
    assert.truthy(screen:find("a.rs", 1, true))
  end)

  it("lists the pre-scanned paths it is handed, without walking the tree", function()
    local u = ui("", { ["on_disk.rs"] = "" })
    u:eval([[rb.ui.pickers.open("file", { paths = { "handed/over.rs" } })]])
    local screen = joined(u)
    assert.truthy(screen:find("handed/over.rs", 1, true), "the handed path lists:\n" .. screen)
    assert.falsy(screen:find("on_disk.rs", 1, true), "the tree was not walked")
  end)

  it("falls back to the shipped opener when a replacement raises", function()
    local u = ui([[
      rb.ui.replace("picker.file", function() error("nofiles") end)
    ]], { ["a.rs"] = "" })
    u:press("@")
    local screen = joined(u)
    assert.truthy(screen:find("Files", 1, true), "the shipped picker opened:\n" .. screen)
    assert.truthy(screen:find("a.rs", 1, true))
    assert.equal(1, count(u, "nofiles"), "the failure is one notice")
  end)
end)
