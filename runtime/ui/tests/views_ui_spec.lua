-- The views that were once drawn by the client and are Lua now: the rewind
-- and fork pickers, /jobs, /mcp, and the text of /layout and /mouse.

local function joined(rows)
  return table.concat(rows, "\n")
end

-- The first sent request of a kind, or nil.
local function request(sent, kind)
  for _, one in ipairs(sent) do
    if one[kind] then return one[kind] end
  end
end

local function count(sent, kind)
  local n = 0
  for _, one in ipairs(sent) do
    if one[kind] then n = n + 1 end
  end
  return n
end

-- Every request of a kind, oldest first.
local function requests(sent, kind)
  local out = {}
  for _, one in ipairs(sent) do
    if one[kind] then out[#out + 1] = one[kind] end
  end
  return out
end

local function turn(index, prompt, files)
  return {
    message_id = "m" .. index,
    index = index,
    created_at = os.time() - 120,
    preview = (prompt:match("^[^\n]*")),
    prompt = prompt,
    removed_messages = 10 - index,
    files_changed = files or 0,
  }
end

local function list_turns(u)
  u:receive({ TurnList = {
    session_id = "s-1",
    revision = 7,
    turns = {
      turn(1, "fix the parser"),
      turn(2, "add retries\nwith backoff"),
      turn(3, "fix the lexer"),
    },
  } })
end

describe("/rewind", function()
  it("shows the newest prompt at the bottom, just above HEAD", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:command("/rewind")
    assert.equal(1, count(u:sent(), "ListTurns"))
    assert.equal("s-1", request(u:sent(), "ListTurns").session_id)
    list_turns(u)
    local text = joined(u:text())
    assert.matches(text, "Rewind to")
    local lexer = text:find("fix the lexer", 1, true)
    local parser = text:find("fix the parser", 1, true)
    assert.truthy(lexer and parser and parser < lexer and lexer < text:find("HEAD", 1, true), text)
    assert.matches(text, "2m ago")
  end)

  it("filters on every word of the whole prompt", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:command("/rewind")
    list_turns(u)
    u:press("backoff")
    local text = joined(u:text())
    assert.matches(text, "add retries")
    assert.falsy(text:find("fix the lexer", 1, true))
  end)

  it("asks again, and only y cuts", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:command("/rewind")
    list_turns(u)
    u:press("<Up>")
    u:press("<Enter>")
    local text = joined(u:text())
    assert.matches(text, "Rewind to before turn 2")
    assert.matches(text, "8 messages")
    -- The message wraps; both halves are pinned.
    assert.matches(text, "Workspace")
    assert.matches(text, "shell effects stay")
    assert.matches(text, "Yes, rewind")
    assert.equal(0, count(u:sent(), "RewindSession"), "Enter alone sends nothing")

    u:press("<Enter>")
    assert.equal(0, count(u:sent(), "RewindSession"), "a habitual Enter is safe")

    u:press("y")
    local rewind = request(u:sent(), "RewindSession")
    assert.truthy(rewind, "y sent the rewind")
    assert.equal("s-1", rewind.session_id)
    assert.equal("m2", rewind.message_id)
    assert.equal(7, rewind.expected_revision)
    assert.equal("conversation", rewind.restore, "nothing changed, so files are not asked for")
    assert.falsy(joined(u:text()):find("Rewind to before turn", 1, true), "the question is gone")
  end)

  it("counts the files a rewind would touch on each row", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:command("/rewind")
    u:receive({ TurnList = {
      session_id = "s-1",
      revision = 7,
      turns = {
        turn(1, "fix the parser", 2),
        turn(2, "add retries\nwith backoff"),
        turn(3, "fix the lexer", 1),
      },
    } })
    local text = joined(u:text())
    assert.matches(text, "2 files")
    assert.matches(text, "1 file")
    for _, row in ipairs(u:text()) do
      if row:find("add retries", 1, true) then
        assert.falsy(row:find("file", 1, true), "a turn that touched nothing shows no count: " .. row)
      end
    end
  end)

  it("asks what happens to the files, and Enter alone is safe", function()
    local u = rb.test.ui({ size = { width = 110, height = 30 } })
    u:command("/rewind")
    u:receive({ TurnList = {
      session_id = "s-1",
      revision = 7,
      turns = { turn(1, "fix the parser", 2) },
    } })
    u:press("<Enter>")
    local text = joined(u:text())
    assert.matches(text, "Rewind to before turn 1")
    assert.matches(text, "2 files")
    assert.matches(text, "changed since")
    -- Even when they need several rows, all four choices keep their hotkey.
    for _, width in ipairs({ 110, 72, 42 }) do
      u:resize(width, 20)
      local view = joined(u:text())
      for _, label in ipairs({ "Restore code and conversation", "Conversation only", "Code only", "Don't rewind" }) do
        assert.truthy(view:find(label, 1, true), view)
      end
    end

    u:press("<Enter>")
    assert.equal(0, count(u:sent(), "RewindSession"))
    u:press("r")
    local sent = requests(u:sent(), "RewindSession")
    assert.equal(1, #sent)
    assert.equal("both", sent[1].restore)
    assert.equal("m1", sent[1].message_id)
    assert.equal(7, sent[1].expected_revision)
  end)

  it("takes the code and the conversation apart by hotkey", function()
    local u = rb.test.ui({ size = { width = 110, height = 30 } })
    local function ask()
      u:command("/rewind")
      u:receive({ TurnList = {
        session_id = "s-1",
        revision = 7,
        turns = { turn(1, "fix the parser", 2) },
      } })
      u:press("<Enter>")
    end

    ask()
    u:press("c")
    ask()
    u:press("e")
    ask()
    u:press("n")

    local sent = requests(u:sent(), "RewindSession")
    assert.equal(2, #sent, "n never sends: " .. #sent)
    assert.equal("conversation", sent[1].restore)
    assert.equal("code", sent[2].restore)
  end)

  it("keeps the conversation on n", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:command("/rewind")
    list_turns(u)
    u:press("<Enter>")
    u:press("n")
    assert.equal(0, count(u:sent(), "RewindSession"))
    assert.falsy(joined(u:text()):find("Rewind to before turn", 1, true))
  end)

  it("says so when there are no turns", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:command("/rewind")
    u:receive({ TurnList = { session_id = "s-1", revision = 1, turns = {} } })
    assert.matches(joined(u:text()), "No turns yet")
  end)

  it("stays shut when nobody asked for the list", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    list_turns(u)
    assert.falsy(joined(u:text()):find("Rewind to", 1, true))
  end)
end)

describe("/undo", function()
  it("rewinds the last user turn as soon as the list arrives, with no picker", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:command("/undo")
    assert.equal(1, count(u:sent(), "ListTurns"))
    assert.equal("s-1", request(u:sent(), "ListTurns").session_id)
    list_turns(u)
    local rewind = request(u:sent(), "RewindSession")
    assert.truthy(rewind, "the list arrival sent the rewind by itself")
    assert.equal("s-1", rewind.session_id)
    assert.equal("m3", rewind.message_id, "the newest turn is the one cut at")
    assert.equal(7, rewind.expected_revision)
    assert.falsy(joined(u:text()):find("Rewind to", 1, true), "no picker opened")
    assert.falsy(joined(u:text()):find("Yes, rewind", 1, true), "no question asked")
  end)

  it("says so when there is nothing to undo", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:command("/undo")
    u:receive({ TurnList = { session_id = "s-1", revision = 1, turns = {} } })
    assert.matches(joined(u:text()), "Nothing to undo")
    assert.equal(0, count(u:sent(), "RewindSession"))
  end)

  it("warns when the workspace has no file snapshots", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:command("/rewind")
    u:receive({
      TurnList = {
        session_id = "s-1",
        revision = 1,
        turns = {},
        snapshot_refusal = "the workspace is over rb.opt.snapshots.max_files",
      },
    })
    assert.matches(joined(u:text()), "No file snapshots")
    -- The reason is the message's detail, for `/messages`, not the toast.
    assert.equal("the workspace is over rb.opt.snapshots.max_files", u:eval([[return rb.ui.msg.history({ find = "No file snapshots" })[1].detail]]))
  end)
end)

-- A rewind that restored files, the event the daemon answers with. Only the
-- fields the UI reads are given real values; the rest must be there for the
-- event to deserialize.
local function rewound_with_code(u)
  u:receive({ SessionRewound = {
    session_id = "s-1",
    revision = 3,
    removed_messages = 2,
    messages = {},
    earlier = 0,
    permission_mode = "regular",
    usage_total = { input_tokens = 0, output_tokens = 0 },
    last_context_tokens = 0,
    session_cost = 0.0,
    provider = "anthropic",
    model = "claude-sonnet-4-5",
    reasoning_effort = "high",
    context_window = 200000,
    code = { restored = { "a.txt" }, removed = {}, skipped = {} },
  } })
end

describe("/redo", function()
  it("puts the last code restore back, asking nothing", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:command("/redo")
    local redo = request(u:sent(), "RedoRestore")
    assert.truthy(redo, "/redo sent RedoRestore by itself")
    assert.equal("s-1", redo.session_id)
    assert.falsy(joined(u:text()):find("Rewind to", 1, true), "no picker opened")
  end)

  it("goes straight there when the restore was the last thing to touch the files", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    rewound_with_code(u)
    u:command("/redo")
    local redo = request(u:sent(), "RedoRestore")
    assert.truthy(redo, "/redo sent RedoRestore without asking")
    assert.equal("s-1", redo.session_id)
    assert.falsy(joined(u:text()):find("Turns ran", 1, true), "no question was asked")
  end)

  it("asks before stepping over turns that ran since the restore, and Enter keeps them", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    rewound_with_code(u)
    u:receive({ TurnReady = { session_id = "s-1" } })
    u:command("/redo")
    assert.equal(0, count(u:sent(), "RedoRestore"), "the question comes before any request")
    local text = joined(u:text())
    assert.matches(text, "Turns ran since that restore")
    assert.matches(text, "Yes, put them back")
    assert.matches(text, "No, keep them")

    -- Enter starts on No: the newer work stays.
    u:press("<Enter>")
    assert.equal(0, count(u:sent(), "RedoRestore"), "a habitual Enter keeps the files")

    u:press("y")
    local redo = request(u:sent(), "RedoRestore")
    assert.truthy(redo, "y sent the redo")
    assert.equal("s-1", redo.session_id)
  end)

  it("does not count another session's turns", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    rewound_with_code(u)
    u:receive({ TurnReady = { session_id = "s-other" } })
    u:command("/redo")
    assert.truthy(request(u:sent(), "RedoRestore"), "another session's turn is not stepped over")
    assert.falsy(joined(u:text()):find("Turns ran", 1, true))
  end)
end)

describe("/fork", function()
  it("starts at HEAD and pins the whole conversation to the listed revision", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:command("/fork")
    list_turns(u)
    assert.matches(joined(u:text()), "the whole conversation")
    u:press("<Enter>")
    local fork = request(u:sent(), "ForkSession")
    assert.truthy(fork)
    assert.equal("s-1", fork.session_id)
    assert.falsy(fork.message_id)
    assert.equal(7, fork.expected_revision)
  end)

  it("copies what came before a turn", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:command("/fork")
    list_turns(u)
    u:press("<Up>")
    u:press("<Enter>")
    local fork = request(u:sent(), "ForkSession")
    assert.equal("m3", fork.message_id)
    assert.equal(7, fork.expected_revision)
  end)
end)

describe("prompt tree", function()
  it("links a branch after the inherited prompt and resumes its exact id in either command", function()
    for _, command in ipairs({ "/rewind", "/fork" }) do
      local u = rb.test.ui({ size = { width = 72, height = 26 } })
      u:command(command)
      u:receive({ TurnList = {
        session_id = "s-1", revision = 53,
        turns = { turn(1, "基礎"), turn(2, "second prompt"), turn(3, "last prompt") },
        branches = {
          { session_id = "s-other", title = "Old idea", relation = "sibling" },
          { session_id = "s-copy", title = "New idea", relation = "fork", after_turn = 2 },
        },
      } })
      local view = joined(u:text())
      local old = view:find("◇", 1, true)
      local first = view:find("基", 1, true)
      local second = view:find("second prompt", 1, true)
      local split = view:find("├────◆", 1, true)
      local last = view:find("last prompt", 1, true)
      local head = view:find("HEAD", 1, true)
      assert.truthy(old and first and second and split and last and head, view)
      assert.truthy(old < first and first < second and second < split and split < last and last < head, view)
      if command == "/fork" then u:press("<Up>") end
      u:press("<Up>")
      u:resize(43, 18)
      assert.truthy(joined(u:text()):find("Resume New idea", 1, true), joined(u:text()))
      u:press("<Enter>")
      assert.equal("s-copy", request(u:sent(), "OpenSession").resume)
      assert.falsy(request(u:sent(), "RewindSession"))
      assert.falsy(request(u:sent(), "ForkSession"))
    end
  end)

  it("keeps the latest prompt visible on long histories and refuses the empty prefix", function()
    local u = rb.test.ui({ size = { width = 42, height = 17 } })
    local turns = {}
    for i = 1, 90 do
      turns[i] = turn(i, "Message " .. i)
      turns[i].removed_messages = 91 - i
    end
    u:command("/branch")
    u:receive({ TurnList = { session_id = "s-1", revision = 7, turns = turns } })
    local view = joined(u:text())
    assert.truthy(view:find("Message 90", 1, true) and view:find("HEAD", 1, true), view)
    u:press("<Home>")
    u:press("<Enter>")
    assert.falsy(request(u:sent(), "ForkSession"))
    assert.matches(joined(u:text()), "No earlier prompt")
  end)
end)

local function job(id, status, started_at, extra)
  local out = {
    id = id,
    command = "sleep " .. id,
    status = status,
    started_at = started_at,
    log_path = "/tmp/" .. id .. ".log",
    log_bytes = 2048,
  }
  for key, value in pairs(extra or {}) do out[key] = value end
  return out
end

local function receive_jobs(u)
  u:receive({ JobList = {
    session_id = "s-1",
    jobs = {
      job("job_old", "exited", 10, { exit_code = 0, finished_at = 20 }),
      job("job_dev", "running", os.time() - 5),
    },
  } })
end

describe("/jobs", function()
  it("opens a view that lists running jobs first and asks for the list", function()
    local u = rb.test.ui({ size = { width = 110, height = 30 } })
    u:command("/jobs")
    assert.equal("s-1", request(u:sent(), "ListJobs").session_id)
    receive_jobs(u)
    local text = joined(u:text())
    assert.matches(text, "jobs")
    assert.matches(text, "1 running")
    local dev = text:find("job_dev", 1, true)
    local old = text:find("job_old", 1, true)
    assert.truthy(dev and old and dev < old)
    assert.matches(text, "sleep job_dev")
    assert.matches(text, "/tmp/job_dev.log")
    assert.matches(text, "2.0 KiB")
  end)

  it("says so when there are none", function()
    local u = rb.test.ui({ size = { width = 110, height = 30 } })
    u:command("/jobs")
    assert.matches(joined(u:text()), "No background jobs")
  end)

  it("stops the selected running job with x", function()
    local u = rb.test.ui({ size = { width = 110, height = 30 } })
    u:command("/jobs")
    receive_jobs(u)
    u:press("x")
    local kill = request(u:sent(), "KillJob")
    assert.truthy(kill)
    assert.equal("job_dev", kill.job_id)
    assert.equal("s-1", kill.session_id)
  end)

  it("leaves a finished job alone", function()
    local u = rb.test.ui({ size = { width = 110, height = 30 } })
    u:command("/jobs")
    receive_jobs(u)
    u:press("j")
    u:press("x")
    assert.equal(0, count(u:sent(), "KillJob"))
    assert.matches(joined(u:text()), "job_old already ended")
  end)

  it("keeps the cursor on its job while the list changes", function()
    local u = rb.test.ui({ size = { width = 110, height = 30 } })
    u:command("/jobs")
    receive_jobs(u)
    u:press("j")
    -- The running job ends and drops below: the cursor stays on job_old.
    u:receive({ JobUpdated = { session_id = "s-1",
      job = job("job_dev", "exited", os.time() - 5, { exit_code = 0, finished_at = os.time() }) } })
    u:press("x")
    assert.equal(0, count(u:sent(), "KillJob"))
  end)

  it("swallows keys so the input stays untouched, and q closes", function()
    local u = rb.test.ui({ size = { width = 110, height = 30 } })
    u:command("/jobs")
    receive_jobs(u)
    u:press("h")
    assert.equal("", u:eval("return rb.ui.input.get().text"))
    u:press("q")
    assert.falsy(joined(u:text()):find("job_dev", 1, true))
  end)

  it("keeps /jobs kill <id>", function()
    local u = rb.test.ui()
    u:command("/jobs kill job_ab12cd")
    assert.equal("job_ab12cd", request(u:sent(), "KillJob").job_id)
  end)
end)

local function server(name, state, extra)
  local out = {
    name = name,
    state = state,
    scope = "user",
    transport = "stdio",
    target = name .. "-server --flag",
    tools = { "mcp__" .. name .. "__a", "mcp__" .. name .. "__b" },
  }
  for key, value in pairs(extra or {}) do out[key] = value end
  return out
end

local function receive_servers(u)
  u:receive({ McpServers = {
    session_id = "s-1",
    servers = {
      server("db", "failed", { error = "the server exited (exit status: 1)", tools = {} }),
      server("github", "ready"),
      server("off", "disabled"),
    },
    problems = { "/p/.mcp.json: not valid JSON" },
  } })
end

describe("/mcp", function()
  it("lists servers with their state, details of the selected one and problems", function()
    local u = rb.test.ui({ size = { width = 110, height = 30 } })
    u:command("/mcp")
    assert.equal("s-1", request(u:sent(), "McpStatus").session_id)
    receive_servers(u)
    local text = joined(u:text())
    assert.matches(text, "mcp servers")
    assert.matches(text, "1 of 3 up")
    assert.matches(text, "github")
    assert.matches(text, "2 tools")
    assert.matches(text, "failed")
    assert.matches(text, "exit status: 1")
    assert.matches(text, "not valid JSON")
  end)

  it("says so when there are none", function()
    local u = rb.test.ui({ size = { width = 110, height = 30 } })
    u:command("/mcp")
    assert.matches(joined(u:text()), "No MCP servers")
  end)

  it("sends typed actions for the selected server", function()
    local u = rb.test.ui({ size = { width = 110, height = 30 } })
    u:command("/mcp")
    receive_servers(u)
    u:press("r")
    local first = request(u:sent(), "McpServerAction")
    assert.equal("db", first.server)
    assert.equal("reconnect", first.action)
    assert.equal("s-1", first.session_id)

    u:press("j")
    u:press("j")
    u:press("e")
    local actions = {}
    for _, one in ipairs(u:sent()) do
      if one.McpServerAction then actions[#actions + 1] = one.McpServerAction end
    end
    assert.equal("off", actions[2].server)
    assert.equal("enable", actions[2].action)

    u:press("k")
    u:press("e")
    actions = {}
    for _, one in ipairs(u:sent()) do
      if one.McpServerAction then actions[#actions + 1] = one.McpServerAction end
    end
    assert.equal("github", actions[3].server)
    assert.equal("disable", actions[3].action)
    u:press("a")
    u:press("l")
  end)

  it("keeps /mcp <action> <server>", function()
    local u = rb.test.ui()
    u:command("/mcp approve db")
    local sent = request(u:sent(), "McpServerAction")
    assert.equal("approve", sent.action)
    assert.equal("db", sent.server)
  end)
end)

describe("/keys", function()
  local function ui()
    return rb.test.ui({ size = { width = 140, height = 40 } })
  end

  it("opens a window with a tab per mode, on the mode asked for", function()
    local u = ui()
    u:command("/keys insert")
    local text = joined(u:text())
    assert.matches(text, "keys")
    assert.matches(text, "all")
    assert.matches(text, "insert")
    assert.matches(text, "normal")
    assert.matches(text, "filter keys")
    assert.matches(text, "<C%-n>%s+autocomplete%.next%s+plugin:ui")
    assert.falsy(text:find("codeblock.cancel", 1, true), "the insert tab shows insert keys")
  end)

  it("filters every tab as you type, letters that move elsewhere included", function()
    local u = ui()
    u:command("/keys")
    u:press("codeblock.copy")
    local text = joined(u:text())
    assert.matches(text, "/ codeblock%.copy")
    assert.matches(text, "codeblock%.copy")
    assert.falsy(text:find("copy.last_message", 1, true))
    assert.equal(1, u:eval("return #rb.ui.win.list()"), "q and j were typed, not run")
    u:press("<Backspace>")
    u:press("<Backspace>")
    u:press("<Backspace>")
    u:press("<Backspace>")
    u:press("<Backspace>")
    local after = joined(u:text())
    assert.matches(after, "/ codeblock%s")
    assert.matches(after, "codeblock%.next")
  end)

  it("clears the filter on esc, then closes", function()
    local u = ui()
    u:command("/keys")
    u:press("zzzz")
    assert.matches(joined(u:text()), "No key matches")
    u:press("<Esc>")
    assert.matches(joined(u:text()), "filter keys")
    u:press("<Esc>")
    assert.equal(0, u:eval("return #rb.ui.win.list()"))
  end)

  it("switches modes with tab", function()
    local u = ui()
    u:command("/keys")
    assert.matches(joined(u:text()), "mode%s+key%s+action")
    u:press("<Tab>")
    assert.falsy(joined(u:text()):find("mode%s+key%s+action"), "a mode tab has no mode column")
  end)
end)

describe("/layout", function()
  it("opens a picker of the layouts with the active one marked", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:command("/layout")
    local text = joined(u:text())
    assert.matches(text, "Layout")
    assert.matches(text, "default")
    assert.matches(text, "focus")
    assert.matches(text, "in use")
  end)

  it("previews the highlighted layout and restores the first on esc", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:command("/layout")
    u:press("<Down>")
    assert.equal("focus", u:eval("return rb.ui.layout.active()"))
    u:press("<Esc>")
    assert.equal("default", u:eval("return rb.ui.layout.active()"))
  end)

  it("keeps the highlighted layout on enter", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:command("/layout")
    u:press("<Down>")
    u:press("<Enter>")
    assert.equal("focus", u:eval("return rb.ui.layout.active()"))
    assert.matches(joined(u:text()), "layout: focus")
  end)

  it("activates a layout by id with a toast", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:command("/layout focus")
    assert.equal("focus", u:eval("return rb.ui.layout.active()"))
    assert.matches(joined(u:text()), "layout: focus")
  end)

  it("leaves the active layout on an unknown id", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:command("/layout bogus")
    assert.equal("default", u:eval("return rb.ui.layout.active()"))
    assert.matches(joined(u:text()), "No layout named bogus")
  end)
end)

describe("/mouse", function()
  it("says what it takes when the argument is not on or off", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:command("/mouse sideways")
    assert.matches(joined(u:text()), "usage: /mouse %[on|off%]")
  end)
end)

describe("/help", function()
  it("puts the command in the input on enter and runs nothing", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:command("/help")
    u:press("rewind")
    u:press("<Enter>")
    assert.equal("/rewind ", u:eval("return rb.ui.input.get().text"))
    assert.equal(0, count(u:sent(), "ListTurns"))
    assert.falsy(joined(u:text()):find("Help", 1, true), "the picker closed")
  end)

  it("closes on esc", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:command("/help")
    assert.matches(joined(u:text()), "Help")
    u:press("<Esc>")
    assert.falsy(joined(u:text()):find(" Help ", 1, true))
  end)
end)

describe("a command that returns a slash command", function()
  it("stops after 8 levels instead of looping", function()
    local u = rb.test.ui({
      size = { width = 100, height = 30 },
      files = { ["init.lua"] = [[
        rb.ui.command.register("loopy", { description = "x", slash = true, args = {},
          run = function() return { kind = "ui_action", action = "/loopy" } end })
      ]] },
    })
    u:command("/loopy")
    assert.matches(joined(u:notifications()), "8 deep")
  end)
end)
