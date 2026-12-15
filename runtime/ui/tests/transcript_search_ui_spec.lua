-- Search inside the active transcript, or across saved conversations.
local function sent(u, name)
  local last
  for _, req in ipairs(u:sent()) do
    if req[name] then last = req[name] end
  end
  return last
end

local function text(u)
  return table.concat(u:text(), "\n")
end

describe("current transcript search", function()
  local function conversation()
    local u = rb.test.ui({ size = { width = 120, height = 24 } })
    for index, words in ipairs({ "Build the parser", "Build finished", "Run tests", "Rebuild the parser" }) do
      u:receive({ MessageAdded = { message = {
        id = "m-" .. index, role = index % 2 == 1 and "User" or "Assistant",
        content = { { type = "text", text = words } }, created_at = index,
      } } })
    end
    return u
  end

  local function counter(u, expected)
    local screen = text(u)
    assert.truthy(screen:find("[" .. expected .. "]", 1, true), screen)
  end

  it("starts at the newest message, counts chronologically and accepts the chosen hit", function()
    local u = conversation()
    u:press("<C-r>")
    assert.matches(text(u), "reverse search")
    u:paste("build")
    counter(u, "3/3")
    u:press("<C-r>")
    counter(u, "2/3")
    u:press("<Up>")
    counter(u, "1/3")
    u:press("<C-f>")
    counter(u, "2/3")
    u:press("<Down>")
    counter(u, "3/3")
    u:press("<Up>")
    u:press("<Enter>")
    counter(u, "2/3")
    u:press("n")
    counter(u, "1/3")
    assert.falsy(sent(u, "SearchSessions"))
  end)

  it("leaves the draft alone on cancellation and keeps Ctrl-F oldest first", function()
    local u = conversation()
    u:paste("unfinished prompt")
    u:press("<C-r>")
    u:press("z")
    counter(u, "no matches")
    u:press("<Esc>")
    assert.matches(text(u), "unfinished prompt")
    assert.falsy(text(u):find("reverse search", 1, true))
    u:press("<C-f>")
    u:paste("build")
    counter(u, "1/3")
    u:press("<Down>")
    counter(u, "2/3")
    u:press("<Esc>")
    assert.matches(text(u), "unfinished prompt")
    assert.falsy(sent(u, "SearchSessions"))
  end)
end)

local function results(u, id, more, empty)
  u:receive({ SessionSearchResults = {
    request_id = id,
    scanned = 2, skipped = 0,
    next = more and { session_id = "another", message_id = "old" } or nil,
    hits = empty and {} or {
      { session_id = "s-one", title = "Parser notes", turn = 2,
        message_id = "a", role = "Assistant", working_dir = "/project",
        excerpt = "Walk the tree before rewriting the parser." },
      { session_id = "s-two", title = "Syntax", turn = 9,
        message_id = "b", role = "User", working_dir = "/elsewhere",
        excerpt = "Where is the syntax tree?" },
    },
  } })
end

describe("saved transcript search", function()
  it("asks for missing text and only reads logs once a phrase is submitted", function()
    local u = rb.test.ui({})
    u:command("/search")
    assert.truthy(text(u):find("Search this directory", 1, true), text(u))
    u:paste("count down")
    assert.falsy(sent(u, "SearchSessions"))
    u:press("<CR>")
    assert.equal("count down", sent(u, "SearchSessions").query)
    u:press("<Esc>")
    assert.falsy(sent(u, "OpenSession"))
  end)

  it("defaults to the current project and opens the selected hit with Enter", function()
    local u = rb.test.ui({ size = { width = 72, height = 26 } })
    u:command("/search tree")
    local request = sent(u, "SearchSessions")
    assert.truthy(request, text(u))
    assert.truthy(request.directory)
    assert.equal("tree", request.query)
    assert.falsy(request.include_tools)
    results(u, request.request_id + 7)
    assert.falsy(text(u):find("Parser notes", 1, true))
    results(u, request.request_id)
    assert.truthy(text(u):find("Parser notes", 1, true), text(u))
    assert.truthy(text(u):find("Walk the tree", 1, true), text(u))
    u:press("<Down>")
    assert.truthy(text(u):find("/elsewhere", 1, true), text(u))
    u:press("<CR>")
    assert.equal("s-two", sent(u, "OpenSession").resume)
  end)

  it("keeps explicit scope and phrase while paging and stops requesting after Esc", function()
    local u = rb.test.ui({})
    u:command("/search --tools --all syntax tree")
    local first = sent(u, "SearchSessions")
    assert.truthy(first.include_tools)
    assert.falsy(first.directory)
    assert.equal("syntax tree", first.query)
    results(u, first.request_id, true, true)
    local next_request = sent(u, "SearchSessions")
    assert.equal("old", next_request.cursor.message_id)
    results(u, next_request.request_id, true)
    u:press("n")
    local older = sent(u, "SearchSessions")
    assert.truthy(older.request_id > next_request.request_id)
    assert.truthy(older.include_tools)
    assert.falsy(older.directory)
    assert.equal("syntax tree", older.query)
    results(u, older.request_id)
    u:press("p")
    local previous = sent(u, "SearchSessions")
    assert.truthy(previous.request_id > older.request_id)
    assert.falsy(previous.cursor)
    u:press("<Esc>")
    results(u, previous.request_id, true, true)
    assert.equal(previous.request_id, sent(u, "SearchSessions").request_id)
    assert.falsy(sent(u, "OpenSession"))
  end)

  it("can search for a literal option and never opens an empty result", function()
    local u = rb.test.ui({})
    u:command("/search -- --all")
    local request = sent(u, "SearchSessions")
    assert.truthy(request.directory)
    assert.equal("--all", request.query)
    results(u, request.request_id, false, true)
    assert.truthy(text(u):find("No matches", 1, true), text(u))
    u:press("<CR>")
    assert.falsy(sent(u, "OpenSession"))
  end)
end)

describe("searching inside a rendered message", function()
  local function add(u, id, role, words)
    u:receive({ MessageAdded = { message = {
      id = id, role = role, content = { { type = "text", text = words } }, created_at = 1,
    } } })
  end

  local function marked(u, style)
    local pieces = {}
    for _, row in ipairs(u:render("transcript").children) do
      for _, span in ipairs(row.spans or {}) do
        if span.style == style then pieces[#pieces + 1] = span.text end
      end
    end
    return pieces
  end

  it("updates the count, scroll and selection on each keystroke before Enter", function()
    local u = rb.test.ui({ size = { width = 80, height = 20 } })
    local lines = {}
    for i = 1, 120 do lines[i] = "row " .. i end
    lines[15], lines[50], lines[85] = "cat at row 15", "cab at row 50", "cup at row 85"
    add(u, "live", "User", table.concat(lines, "\n"))
    assert.matches(text(u), "row 120")
    u:press("<C-r>")
    local function check(key, count, row, selected)
      u:press(key)
      local screen = text(u)
      assert.truthy(screen:find(count, 1, true), screen)
      assert.truthy(screen:find(row, 1, true), screen)
      assert.same({ selected }, marked(u, "search.match.active"))
    end
    check("c", "3/3", "cup at row 85", "c")
    check("a", "2/2", "cab at row 50", "ca")
    check("t", "1/1", "cat at row 15", "cat")
    check("<BS>", "2/2", "cab at row 50", "ca")
    check("<BS>", "3/3", "cup at row 85", "c")
    u:press("<BS>")
    assert.matches(text(u), "row 120")
    assert.same({}, marked(u, "search.match.active"))
  end)

  it("distinguishes individual hits on one line in source order", function()
    local u = rb.test.ui({})
    add(u, "repeated", "User", "needle left NEEDLE center Needle right")
    u:press("<C-r>")
    u:paste("needle")
    assert.same({ "Needle" }, marked(u, "search.match.active"))
    assert.same({ "needle", "NEEDLE" }, marked(u, "search.match"))
    u:press("<C-r>")
    assert.same({ "NEEDLE" }, marked(u, "search.match.active"))
    assert.same({ "needle", "Needle" }, marked(u, "search.match"))
    u:press("<Enter>")
    u:press("n")
    assert.same({ "needle" }, marked(u, "search.match.active"))
  end)

  it("skips the folded preview and selects occurrences inside thinking when included", function()
    local u = rb.test.ui({ size = { width = 80, height = 24 } })
    u:receive({ MessageAdded = { message = {
      id = "mixed", role = "Assistant", created_at = 1, content = {
        { type = "thinking", text = "first THINKING thought\nlast Thinking thought" },
        { type = "text", text = "answer thinking" },
      },
    } } })
    u:press("<C-r>")
    u:paste("thinking")
    assert.truthy(text(u):find("[1/1]", 1, true))
    assert.same({ "thinking" }, marked(u, "search.match.active"))
    assert.same({}, marked(u, "search.match"))
    u:press("<C-o>")
    u:press("<C-r>")
    assert.truthy(text(u):find("[2/3]", 1, true))
    assert.same({ "Thinking" }, marked(u, "search.match.active"))
    u:press("<C-r>")
    assert.same({ "THINKING" }, marked(u, "search.match.active"))
    u:press("<Esc>")
    assert.falsy(text(u):find("first THINKING thought", 1, true))
  end)

  it("reveals the last or first matching line and restores the reading position on cancel", function()
    local u = rb.test.ui({ size = { width = 68, height = 20 } })
    local lines = {}
    for i = 1, 108 do lines[i] = "row " .. i end
    lines[18] = "early ÉCLAIR marker"
    lines[58] = "later ÉCLAIR marker"
    add(u, "long", "User", table.concat(lines, "\n"))
    assert.matches(text(u), "row 108")
    u:press("<PageUp>")
    text(u)
    local function top()
      return u:eval([[
        local panel = rb.ui.state.get_panel("transcript")
        return { id = panel.top_id, row = panel.top_row }
      ]])
    end
    local before = top()
    assert.equal("long", before.id)
    assert.truthy(before.row > 0)
    u:press("<C-r>")
    u:paste("éclair")
    assert.matches(text(u), "later ÉCLAIR marker")
    u:press("<C-r>")
    assert.matches(text(u), "early ÉCLAIR marker")
    u:press("<Down>")
    assert.matches(text(u), "later ÉCLAIR marker")
    add(u, "more", "Assistant", "A new message after the original position.")
    u:press("<Esc>")
    text(u)
    assert.same(before, top())
    u:press("<C-f>")
    u:paste("éclair")
    u:press("<Enter>")
    assert.matches(text(u), "early ÉCLAIR marker")
    u:press("<PageDown>")
    assert.falsy(text(u):find("early ÉCLAIR marker", 1, true), "a completed seek never pins the view")
  end)

  it("reveals and highlights phrases and long words across many wrapped rows", function()
    for _, gap in ipairs({ " ", "" }) do
      local u = rb.test.ui({ size = { width = 40, height = 30 } })
      local phrase = table.concat({ "abcdefghijklmnopqrst", "uvwxyzABCDEFGHIJKLMN",
        "opqrstuvwxyzABCDEFGH", "IJKLMNOPQRSTUVWXYZab", "cdefghijklmnopqrstuv" }, gap)
      add(u, "long", "User", ("before\n"):rep(40) .. phrase .. ("\nafter"):rep(40))
      u:press("<C-r>")
      u:paste(phrase)
      text(u)
      local pieces = marked(u, "search.match.active")
      assert.truthy(#pieces >= 3)
      assert.equal(phrase, table.concat(pieces, gap))
    end
  end)

  it("finds the output inside its call and closes the preview on cancel", function()
    local u = rb.test.ui({ size = { width = 72, height = 20 } })
    local output = "status: 0\nstdout:\n" .. ("before\n"):rep(40)
      .. "proof of success\n" .. ("after\n"):rep(40) .. "\nstderr:\n"
    u:receive({ MessageAdded = { message = {
      id = "assistant", role = "Assistant", created_at = 1,
      content = { { type = "tool_use", id = "call", name = "shell", input = { command = "example" } } },
    } } })
    u:receive({ MessageAdded = { message = {
      id = "result", role = "Tool", created_at = 2,
      content = { { type = "tool_result", tool_use_id = "call", tool_name = "shell",
        output = output, is_error = false } },
    } } })
    assert.falsy(text(u):find("proof of success", 1, true))
    u:press("<C-r>")
    u:paste("proof")
    assert.matches(text(u), "proof of success")
    u:press("<Esc>")
    assert.falsy(text(u):find("proof of success", 1, true))
  end)

  it("highlights a whole word across renderer spans and leaves the cached rows pristine", function()
    local u = rb.test.ui({ files = { ["init.lua"] = [[
      rb.ui.renderer.replace("content.text", { render = function()
        return { kind = "line", spans = {
          { text = "left nee", style = "body" },
          { text = "dle right", style = "body.dim" },
        } }
      end })
    ]] } })
    add(u, "styled", "Assistant", "left needle right")
    local function highlighted()
      local words = {}
      for _, row in ipairs(u:render("transcript").children) do
        for _, span in ipairs(row.spans or {}) do
          if (span.style or ""):find("^search%.match") then words[#words + 1] = span.text end
        end
      end
      return table.concat(words)
    end
    u:press("<C-r>")
    u:paste("NEEDLE")
    assert.equal("needle", highlighted())
    u:press("<Esc>")
    assert.equal("", highlighted())
    assert.matches(text(u), "left needle right")
  end)
end)
