-- Session lineage, turn previews, and the operations the tree requests.
local function sent(u, name)
  for _, request in ipairs(u:sent()) do
    if request[name] then return request[name] end
  end
end

local function text(u)
  return table.concat(u:text(), "\n")
end

local function session(id, name, parent)
  return {
    id = id, created_at = 1, updated_at = 2,
    working_dir = "/work/demo", model_name = "fake", provider_name = "fake",
    title = { text = name, source = "user" }, message_count = 4,
    forked_from = parent, copied_turns = parent and 2 or nil,
    checkout = { root = "/work/demo", branch = "main", revision = "1234567890abcdef" },
  }
end

local function prompts(u, id)
  u:receive({ TurnList = {
    session_id = id, revision = 53,
    turns = {
      { message_id = "old", index = 1, preview = "First prompt", prompt = "First prompt",
        created_at = 1, removed_messages = 4 },
      { message_id = "cut", index = 2, preview = "Fix the parser", prompt = "Fix the parser",
        created_at = 2, removed_messages = 2, files_changed = 4, snapshot_paths = { "src/parser.rs", "Cargo.toml" } },
    },
  } })
end

local function tree()
  local u = rb.test.ui({ size = { width = 100, height = 30 } })
  u:command("/tree")
  assert.truthy(sent(u, "ListSessions"))
  assert.equal("s-1", sent(u, "ListTurns").session_id)
  prompts(u, "s-1")
  -- The most recent sessions come first on the wire.
  u:receive({ SessionList = { sessions = {
    session("s-1", "Current branch", "source"),
    session("source", "Initial approach"),
    session("lost", "Orphaned branch", "missing"),
  } } })
  return u
end

describe("session tree", function()
  it("opens on the active branch with its fork point, starting checkout and shared folder", function()
    local u = tree()
    local view = text(u)
    local parent = view:find("Initial approach", 1, true)
    local child = view:find("Current branch", 1, true)
    assert.truthy(parent and child and parent < child, view)
    for _, s in ipairs({ "after turn 2", "main", "1234567890", "/work/demo", "Forks share files", "Orphaned branch" }) do
      assert.truthy(view:find(s, 1, true), view)
    end
    u:press("<Left>") -- close the branch
    assert.falsy(text(u):find("Fix the parser", 1, true))
    u:press("<Left>") -- parent
    u:press("<CR>")
    assert.equal("source", sent(u, "OpenSession").resume)
    assert.falsy(sent(u, "RewindSession"))
  end)

  it("shows the rewind effects at narrow widths and requires a deliberate choice", function()
    local u = tree()
    u:resize(72, 26)
    u:press("<CR>") -- current branch to the latest prompt
    local view = text(u)
    for _, s in ipairs({ "Before turn 2", "Remove 2 messages", "4 files", "src/parser.rs", "+2 more" }) do
      assert.truthy(view:find(s, 1, true), view)
    end
    u:press("r")
    assert.truthy(text(u):find("Shell effects stay", 1, true), text(u))
    u:press("<CR>")
    assert.falsy(sent(u, "RewindSession"))
    u:press("c")
    local cut = sent(u, "RewindSession")
    assert.equal("s-1", cut.session_id)
    assert.equal("cut", cut.message_id)
    assert.equal(53, cut.expected_revision)
    assert.equal("conversation", cut.restore)
  end)

  it("forks at the selected prompt, or copies the selected branch whole", function()
    for _, before in ipairs({ true, false }) do
      local u = tree()
      if before then u:press("<Down>") end
      u:press("f")
      local request = sent(u, "ForkSession")
      assert.truthy(request, text(u))
      assert.equal("s-1", request.session_id)
      assert.equal(before and "cut" or nil, request.message_id)
      assert.equal(53, request.expected_revision)
      assert.falsy(sent(u, "RewindSession"))
    end
  end)

  it("ignores another session's turn list and keeps a missing snapshot distinct from no changes", function()
    local u = rb.test.ui({})
    u:command("/tree")
    u:receive({ SessionList = { sessions = {} } })
    prompts(u, "another")
    assert.falsy(text(u):find("First prompt", 1, true))
    prompts(u, "s-1")
    u:press("G")
    assert.truthy(text(u):find("No matching snapshot", 1, true), text(u))
    u:press("f")
    assert.falsy(sent(u, "ForkSession"), "nothing to copy before the first turn")
    u:press("<Esc>")
    assert.falsy(sent(u, "RewindSession"))
  end)
end)
