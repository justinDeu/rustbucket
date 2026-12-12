-- /agents as a kit window: the rows come from the roster, a RunList changes
-- them, enter opens the child, `s` steers it and `x` cancels it only after a
-- confirm that defaults to keeping it. The descendants sit indented under
-- their parent with the badges of the run, `r` resumes a finished child, `a`
-- applies an isolated child's changes after a confirm, `D` discards them
-- after one that defaults to keeping them, and the detail lists the child's
-- changed files as the daemon answered `ListChildChanges`.

-- The second every roster is pinned to: the elapsed column counts from the
-- wall clock (`agent_list.now`), so the frame the spec reads back cannot be
-- a second past the one the runs started at.
local NOW = 1735689600

local function joined(u)
  return table.concat(u:text(), "\n")
end

local function run(id, alias, status, extra)
  local out = {
    run_id = id,
    parent_session_id = "s-1",
    agent = "explore",
    focus = "Fix the parser",
    status = status,
    background = true,
    model = "anthropic/claude-sonnet-5-5",
    alias = alias,
    last_action = "Read engine.rs",
    started_at = NOW - 63,
  }
  for key, value in pairs(extra or {}) do out[key] = value end
  return out
end

local function roster(u, runs)
  u:eval(("require('rb.ui.agent_list').now = function() return %d end"):format(NOW))
  u:receive({ RunList = { runs = runs } })
end

local function first_request(sent, kind)
  for _, one in ipairs(sent) do
    if one[kind] then return one[kind] end
  end
end

local function count_requests(sent, kind)
  local n = 0
  for _, one in ipairs(sent) do
    if one[kind] then n = n + 1 end
  end
  return n
end

local function type_text(u, text)
  for ch in text:gmatch(".") do u:press(ch == " " and "<Space>" or ch) end
end

local function ui()
  return rb.test.ui({ size = { width = 110, height = 30 } })
end

describe("/agents", function()
  it("lists the runs, running ones first, with alias, status, model, tokens, time and last action", function()
    local u = ui()
    u:command("/agents")
    roster(u, {
      run("c1", "parser-fix", "running", { usage = { input_tokens = 12000, output_tokens = 400 } }),
      run("c2", "done-one", "succeeded", {
        model = "anthropic/claude-haiku-5-5",
        elapsed_ms = 130000,
        last_action = nil,
      }),
    })
    local text = joined(u)
    assert.matches(text, "1 running")
    assert.matches(text, "1 finished")
    local live = text:find("parser-fix", 1, true)
    local done = text:find("done-one", 1, true)
    assert.truthy(live and done and live < done)
    assert.matches(text, "running")
    assert.matches(text, "done")
    assert.matches(text, "sonnet%-5%.5")
    assert.matches(text, "haiku%-5%.5")
    assert.matches(text, "12%.4k")
    assert.matches(text, "1m03s")
    assert.matches(text, "2m10s")
    assert.matches(text, "Read engine%.rs")
  end)

  it("says so when the session has no children", function()
    local u = ui()
    u:command("/agents")
    assert.matches(joined(u), "No agents")
  end)

  it("shows a schema child's recorded result as a tree, and a non-JSON one clipped", function()
    local u = ui()
    u:command("/agents")
    roster(u, {
      run("c2", "done-one", "succeeded", {
        elapsed_ms = 1000,
        last_action = nil,
        result = '{"summary":"clean","findings":[]}',
      }),
    })
    local text = joined(u)
    assert.matches(text, "result")
    assert.matches(text, "findings: {}")
    assert.matches(text, "summary: clean")
    roster(u, {
      run("c2", "done-one", "succeeded", {
        elapsed_ms = 1000,
        last_action = nil,
        result = "not json, just a long line of prose the run recorded",
      }),
    })
    text = joined(u)
    assert.truthy(text:find("not json, just a long line", 1, true))
  end)

  it("indents a descendant under its parent, finished parent and running child", function()
    local u = ui()
    u:command("/agents")
    roster(u, {
      run("c1", "parser-fix", "succeeded", { elapsed_ms = 90000, last_action = nil }),
      run("c2", "nested-scan", "running", { parent_session_id = "c1", depth = 1 }),
    })
    local text = joined(u)
    local parent = text:find("parser-fix", 1, true)
    local child = text:find("└ nested", 1, true)
    assert.truthy(parent and child and parent < child, "the child follows its parent, indented")
    assert.matches(text, "└", "the child row carries the branch mark")
    assert.matches(text, "1 running")
    assert.matches(text, "1 finished", "every row counts, descendants included")
  end)

  it("shows the badges of a run, and drops unapplied when the roster says applied", function()
    local u = ui()
    u:command("/agents")
    roster(u, {
      run("c1", "iso-run", "succeeded", {
        elapsed_ms = 1000,
        last_action = nil,
        isolation = "worktree",
        fork = true,
        schema = true,
        changes = { files = 2, added = 3, removed = 1, applied = false },
      }),
    })
    local text = joined(u)
    assert.matches(text, "wt")
    assert.matches(text, "fork")
    assert.matches(text, "schema")
    assert.matches(text, "unapplied")
    roster(u, {
      run("c1", "iso-run", "succeeded", {
        elapsed_ms = 1000,
        last_action = nil,
        isolation = "worktree",
        fork = true,
        schema = true,
        changes = { files = 2, added = 3, removed = 1, applied = true },
      }),
    })
    text = joined(u)
    assert.truthy(text:find("wt", 1, true), "the isolation badge stays")
    assert.falsy(text:find("unapplied", 1, true), "the apply took the badge away")
  end)

  it("names a project branch and keeps it out of snapshot apply and discard", function()
    local u = ui()
    u:command("/agents")
    roster(u, {
      run("c1", "branch-run", "succeeded", {
        isolation = "project_worktree",
        changes = { files = 1, added = 2, removed = 0, applied = false },
      }),
    })
    local text = joined(u)
    assert.truthy(text:find("rustbucket/c1", 1, true), text)
    assert.falsy(text:find("unapplied", 1, true))
    for _, key in ipairs({ "a", "D" }) do
      u:press(key)
      u:press("y")
      assert.equal(0, count_requests(u:sent(), "ApplyChildChanges"))
    end
  end)

  it("shows apply and discard shortcuts only for a selected snapshot", function()
    local u = ui()
    u:command("/agents")
    roster(u, {
      run("c1", "a-branch", "succeeded", {
        isolation = "project_worktree",
        changes = { files = 1, added = 1, removed = 0, applied = false },
      }),
      run("c2", "b-copy", "succeeded", {
        isolation = "worktree",
        changes = { files = 1, added = 1, removed = 0, applied = false },
      }),
    })
    local function shortcuts(expected)
      local shown = joined(u)
      for _, label in ipairs({ "D discard", "a apply" }) do
        assert.equal(expected, shown:find(label, 1, true) ~= nil, shown)
      end
    end
    shortcuts(false)
    u:press("j")
    shortcuts(true)
    u:press("k")
    shortcuts(false)
  end)

  it("asks for an isolated child's changes once and lists them in the detail", function()
    local u = ui()
    u:command("/agents")
    roster(u, {
      run("c1", "iso-run", "succeeded", {
        elapsed_ms = 1000,
        last_action = nil,
        isolation = "worktree",
        changes = { files = 2, added = 5, removed = 2, applied = false },
      }),
    })
    -- The selected finished isolated row asks once. The ask leaves with the
    -- next tick (a render may push it), and later frames do not ask again.
    u:press("j")
    assert.equal(1, count_requests(u:sent(), "ListChildChanges"))
    local listed = first_request(u:sent(), "ListChildChanges")
    assert.equal("c1", listed.spawn_id)
    assert.equal("s-1", listed.session_id)
    u:press("k")
    assert.equal(1, count_requests(u:sent(), "ListChildChanges"), "no second ask")
    u:receive({ ChildChangesListed = {
      session_id = "s-1",
      spawn_id = "c1",
      workspace = "/nowhere/agent-worktrees/c1",
      files = {
        { path = "src/a.rs", status = "modified", added = 4, removed = 2 },
        { path = "notes.txt", status = "added", added = 1, removed = 0 },
      },
      skipped = { { path = "vendor/", reason = "over the file cap" } },
      truncated = false,
      applied = false,
    } })
    local text = joined(u)
    assert.matches(text, "2 files")
    assert.matches(text, "%+5")
    assert.matches(text, "−2")
    assert.matches(text, "src/a%.rs")
    assert.matches(text, "notes%.txt")
    assert.matches(text, "skipped vendor/: over the file cap")
    -- More files than the pane draws: the rest is named, not drawn.
    local files = {}
    for at = 1, 22 do
      files[#files + 1] = { path = "src/f" .. at .. ".rs", status = "modified", added = 1, removed = 1 }
    end
    u:receive({ ChildChangesListed = {
      session_id = "s-1",
      spawn_id = "c1",
      workspace = "/nowhere/agent-worktrees/c1",
      files = files,
      skipped = {},
      truncated = false,
      applied = false,
    } })
    assert.matches(joined(u), "… 2 more")
  end)

  it("resumes a finished child with r, and refuses a running or a deeper one", function()
    local u = ui()
    u:command("/agents")
    roster(u, { run("c2", "done-one", "succeeded", { elapsed_ms = 1000, last_action = nil }) })
    u:press("r")
    assert.matches(joined(u), "Resume done%-one")
    type_text(u, "one more pass")
    u:press("<CR>")
    local resume = first_request(u:sent(), "ResumeChild")
    assert.truthy(resume)
    assert.equal("c2", resume.child_session_id)
    assert.equal("s-1", resume.parent_session_id)
    assert.equal("one more pass", resume.message)
    -- An empty answer sends nothing.
    u:press("r")
    u:press("<CR>")
    assert.equal(1, count_requests(u:sent(), "ResumeChild"))
    -- A running child is steered, not resumed.
    roster(u, { run("c1", "parser-fix", "running", {}) })
    u:press("r")
    assert.matches(joined(u), "is still running")
    assert.equal(1, count_requests(u:sent(), "ResumeChild"))
    -- A descendant belongs to the child that spawned it.
    roster(u, {
      run("c1", "parser-fix", "succeeded", { elapsed_ms = 1000, last_action = nil }),
      run("c3", "nested", "succeeded", {
        parent_session_id = "c1",
        depth = 1,
        elapsed_ms = 1000,
        last_action = nil,
      }),
    })
    u:press("j")
    u:press("r")
    local text = joined(u)
    assert.matches(text, "nested belongs to parser%-fix")
    assert.matches(text, "to resume it")
    assert.equal(1, count_requests(u:sent(), "ResumeChild"))
  end)

  it("applies an isolated child's changes with a, after a confirm naming the counts", function()
    local u = ui()
    u:command("/agents")
    roster(u, {
      run("c1", "iso-run", "succeeded", {
        elapsed_ms = 1000,
        last_action = nil,
        isolation = "worktree",
        changes = { files = 2, added = 12, removed = 5, applied = false },
      }),
    })
    u:press("a")
    local text = joined(u)
    assert.matches(text, "Apply iso%-run")
    assert.matches(text, "Apply 2 files %(%+12 −5%) to the workspace%?")
    -- Enter keeps them: the confirm defaults to no.
    u:press("<CR>")
    assert.equal(0, count_requests(u:sent(), "ApplyChildChanges"))
    u:press("a")
    u:press("y")
    local apply = first_request(u:sent(), "ApplyChildChanges")
    assert.truthy(apply)
    assert.equal("c1", apply.spawn_id)
    assert.equal("s-1", apply.session_id)
    assert.equal(nil, apply.paths)
    assert.equal(false, apply.discard)
    -- n keeps them.
    u:press("a")
    u:press("n")
    assert.equal(1, count_requests(u:sent(), "ApplyChildChanges"))
  end)

  it("discards an isolated child's copy with D, only when told yes", function()
    local u = ui()
    u:command("/agents")
    roster(u, {
      run("c1", "iso-run", "succeeded", {
        elapsed_ms = 1000,
        last_action = nil,
        isolation = "worktree",
        changes = { files = 1, added = 4, removed = 0, applied = false },
      }),
    })
    u:press("D")
    local text = joined(u)
    assert.matches(text, "Discard iso%-run")
    assert.matches(text, "without applying%?")
    -- The confirm starts on keep: enter keeps the copy.
    u:press("<CR>")
    assert.equal(0, count_requests(u:sent(), "ApplyChildChanges"))
    u:press("D")
    u:press("y")
    local apply = first_request(u:sent(), "ApplyChildChanges")
    assert.truthy(apply)
    assert.equal("c1", apply.spawn_id)
    assert.equal(true, apply.discard)
  end)

  it("says why an apply or a discard cannot run", function()
    local u = ui()
    u:command("/agents")
    roster(u, { run("c1", "shared", "succeeded", { elapsed_ms = 1000, last_action = nil }) })
    u:press("a")
    local text = joined(u)
    assert.matches(text, "shared ran in the parent's workspace")
    assert.matches(text, "nothing to apply")
    u:press("D")
    assert.matches(joined(u), "nothing to discard")
    roster(u, {
      run("c2", "live-iso", "running", {
        isolation = "worktree",
        changes = { files = 1, added = 1, removed = 0, applied = false },
      }),
    })
    u:press("a")
    assert.matches(joined(u), "live%-iso is still running")
    u:press("D")
    assert.matches(joined(u), "finish, or cancel it first")
    -- A descendant belongs to the child that spawned it.
    roster(u, {
      run("c1", "parser-fix", "succeeded", {
        elapsed_ms = 1000,
        last_action = nil,
        isolation = "worktree",
        changes = { files = 1, added = 1, removed = 0, applied = false },
      }),
      run("c3", "nested", "succeeded", {
        parent_session_id = "c1",
        depth = 1,
        elapsed_ms = 1000,
        last_action = nil,
        isolation = "worktree",
        changes = { files = 1, added = 1, removed = 0, applied = false },
      }),
    })
    u:press("j")
    u:press("a")
    local deeper = joined(u)
    assert.matches(deeper, "nested belongs to parser%-fix")
    assert.matches(deeper, "to apply it")
    assert.equal(0, count_requests(u:sent(), "ApplyChildChanges"))
  end)

  it("reports an apply answer as one notice line", function()
    local u = ui()
    u:command("/agents")
    roster(u, {
      run("c1", "iso-run", "succeeded", {
        elapsed_ms = 1000,
        last_action = nil,
        isolation = "worktree",
        changes = { files = 2, added = 3, removed = 1, applied = false },
      }),
    })
    u:receive({ ChildChangesApplied = {
      session_id = "s-1",
      spawn_id = "c1",
      applied = { "src/a.rs" },
      conflicts = { { path = "src/b.rs", reason = "changed under it" } },
      workspace_removed = true,
    } })
    local notes = table.concat(u:notifications(), "\n")
    assert.matches(notes, "1 path%(s%) applied")
    assert.matches(notes, "1 conflicted")
    assert.matches(notes, "src/b%.rs: changed under it")
    assert.matches(notes, "workspace copy was removed")
  end)

  it("changes a row when the daemon reports it", function()
    local u = ui()
    u:command("/agents")
    roster(u, { run("c1", "parser-fix", "running", {}) })
    assert.matches(joined(u), "Read engine%.rs")
    roster(u, { run("c1", "parser-fix", "succeeded", {
      last_action = "Edit core.rs",
      elapsed_ms = 65000,
    }) })
    local text = joined(u)
    assert.matches(text, "Edit core%.rs")
    assert.matches(text, "done")
    assert.matches(text, "1m05s")
    assert.falsy(text:find("Read engine%.rs", 1, true))
    assert.falsy(text:find("1 running", 1, true))
  end)

  it("opens the selected child with enter and closes the window", function()
    local u = ui()
    u:command("/agents")
    roster(u, { run("c1", "parser-fix", "running", {}) })
    u:eval("_G.OPENED = nil rb.ui.agent.open = function(id) _G.OPENED = id end")
    u:press("<CR>")
    assert.equal("c1", u:eval("return _G.OPENED"))
    assert.falsy(joined(u):find("j/k move", 1, true))
  end)

  it("steers the selected child with s", function()
    local u = ui()
    u:command("/agents")
    roster(u, { run("c1", "parser-fix", "running", {}) })
    u:press("s")
    assert.matches(joined(u), "Steer parser%-fix")
    type_text(u, "use tabs")
    u:press("<CR>")
    local steer = first_request(u:sent(), "ChildSteer")
    assert.truthy(steer)
    assert.equal("c1", steer.child_id)
    assert.equal("use tabs", steer.message)
  end)

  it("leaves a finished child alone", function()
    local u = ui()
    u:command("/agents")
    roster(u, { run("c2", "done-one", "succeeded", { elapsed_ms = 1000, last_action = nil }) })
    u:press("s")
    assert.equal(0, count_requests(u:sent(), "ChildSteer"))
    u:press("x")
    assert.equal(0, count_requests(u:sent(), "CancelAgent"))
    assert.matches(joined(u), "done%-one has finished")
  end)

  it("cancels only when told yes: enter and n keep the child", function()
    local u = ui()
    u:command("/agents")
    roster(u, { run("c1", "parser-fix", "running", {}) })
    u:press("x")
    local text = joined(u)
    assert.matches(text, "Cancel parser%-fix")
    assert.matches(text, "Yes, cancel it")
    assert.matches(text, "No, keep it")
    -- The confirm starts on no choice: enter does nothing, n keeps the child.
    u:press("<CR>")
    assert.equal(0, count_requests(u:sent(), "CancelAgent"))
    u:press("n")
    assert.equal(0, count_requests(u:sent(), "CancelAgent"))
    assert.falsy(joined(u):find("No, keep it", 1, true))
    u:press("x")
    u:press("y")
    local cancel = first_request(u:sent(), "CancelAgent")
    assert.truthy(cancel)
    assert.equal("s-1", cancel.session_id)
    assert.equal("c1", cancel.child_session_id)
  end)

  it("closes on q and esc, and a second /agents brings the window forward", function()
    local u = ui()
    u:command("/agents")
    roster(u, { run("c1", "parser-fix", "running", {}) })
    u:command("/agents")
    u:press("q")
    assert.falsy(joined(u):find("j/k move", 1, true))
    u:command("/agents")
    assert.matches(joined(u), "parser%-fix")
    u:press("<Esc>")
    assert.falsy(joined(u):find("j/k move", 1, true))
  end)

  it("shows bidirectional controls in a child's text as code points", function()
    local u = ui()
    u:command("/agents")
    roster(u, { run("c1", "evil\u{202E}gnp.sh", "running", { last_action = "Read a\u{2066}b" }) })
    local text = joined(u)
    assert.matches(text, "‹U%+202E›")
    assert.matches(text, "‹U%+2066›")
  end)
end)
