-- Saved transcript search uses a project-limited request by default.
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
