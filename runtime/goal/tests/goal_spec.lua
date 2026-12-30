local function call(s, tool, input)
  return s:turn("go", { { { tool = tool, input = input } }, { { text = "ok" } } }).tool_results[1]
end

local function reminders(s)
  local notes = {}
  for _, note in ipairs(s:notes()) do
    if note.key:find("active", 1, true) then notes[#notes + 1] = note.text end
  end
  return notes
end

describe("session goals", function()
  it("keeps paragraphs, bullets and nested indentation through submit and resume", function()
    local s = rb.test.session()
    local goal = "Release checks\n\n- Build\n  - Run tests\n\t- Report  results"
    assert.truthy(s:command("goal " .. goal .. "\n").turn)
    assert.equal(goal, s:request("sync").goal.text)
    s:command("goal pause")
    s:command("goal resume")
    assert.equal(goal, s:request("sync").goal.text)
    s:command("goal update Plan\r\n- Verify")
    assert.equal("Plan\n- Verify", s:request("sync").goal.text)
    for _, bad in ipairs({ "bad\27[1m", "bad\0text", ("x"):rep(3501) }) do
      s:command("goal set " .. bad)
      assert.equal("Plan\n- Verify", s:request("sync").goal.text)
    end
  end)

  it("keeps the goal active across answers and lets the owner resume after a blocker", function()
    local s = rb.test.session({ opts = { goal = { mode = "idle", remind_every = 1 } } })
    assert.falsy(s:command("goal set Verify the release").turn)
    local answer = { { text = "More work remains" } }
    local turn = s:turn("begin", { answer })
    assert.equal(turn.continuations, 0)
    assert.equal(#reminders(s), 1)
    assert.equal(s:request("sync").goal.status, "active")
    s:command("goal pause")
    assert.equal(s:turn("status", { answer }).continuations, 0)
    assert.truthy(s:command("goal resume").turn)
    local blocker = call(s, "goal_block", { reason = "Need a release date" })
    assert.matches(blocker.output, "Paused because Need a release date")
    assert.matches(s:command("goal").replies[1], "Paused because Need a release date")
    assert.truthy(s:command("goal resume").turn)
    assert.falsy(s:request("sync").goal.reason)
    s:command("goal clear")
    assert.equal(s:turn("finish", { answer }).continuations, 0)
  end)

  it("shortens long objectives on goal turns and restores them after compaction", function()
    local s = rb.test.session()
    local goal = ("良"):rep(400) .. " finish"
    s:command("goal set " .. goal)
    local function step(reason)
      s:fire("context.inject", { reason = reason })
      s:turn("continue", { { { text = "ok" } } })
    end
    step("goal")
    assert.matches(reminders(s)[1], ("良"):rep(320) .. "…")
    assert.matches(reminders(s)[1], "goal_get")
    step("compact")
    assert.matches(reminders(s)[2], goal)
  end)

  it("keeps one goal and periodically restates the latest wording", function()
    local s = rb.test.session({ opts = { goal = { mode = "periodic", remind_every = 2 } } })
    assert.matches(s:command("goal").replies[1], "No goal")
    s:command("goal set First task")
    s:command("goal update Test the parser")
    local function step() s:turn("continue", { { { text = "ok" } } }) end
    step()
    assert.matches(reminders(s)[1], "Test the parser")
    step()
    assert.equal(1, #reminders(s))
    step()
    assert.equal(2, #reminders(s))
    s:command("goal pause")
    step()
    assert.equal(2, #reminders(s))
    s:command("goal resume")
    step()
    assert.equal(3, #reminders(s))
    s:command("goal clear")
    step()
    assert.equal(3, #reminders(s))
    assert.matches(s:command("goal").replies[1], "No goal")
  end)

  it("keeps long objectives intact and shortens only repeat reminders", function()
    local s = rb.test.session({ opts = { goal = { mode = "periodic", remind_every = 1 } } })
    local goal = ("良"):rep(400) .. " finish"
    s:command("goal set " .. goal)
    local result = call(s, "goal_get", {})
    assert.matches(result.output, goal)
    assert.matches(reminders(s)[1], goal)
    assert.matches(reminders(s)[2], ("良"):rep(320) .. "…")
    assert.matches(reminders(s)[2], "goal_get")
  end)

  it("can turn off periodic reminders while keeping the latest status", function()
    local s = rb.test.session({ opts = { goal = { mode = "periodic", remind_every = 0 } } })
    s:command("goal set A")
    s:command("goal pause")
    s:command("goal resume")
    for _ = 1, 3 do s:turn("continue", { { { text = "ok" } } }) end
    assert.equal(1, #reminders(s))
    for _, note in ipairs(s:notes()) do assert.falsy(note.text:find("is paused")) end
    s:command("goal update B")
    s:turn("continue", { { { text = "ok" } } })
    assert.matches(reminders(s)[2], "Active session goal: B")
  end)

  it("requires evidence and stops reminding after completion", function()
    local s = rb.test.session({ opts = { goal = { mode = "periodic", remind_every = 1 } } })
    s:command("goal set Check CI")
    assert.truthy(call(s, "goal_complete", { reason = " " }).is_error)
    assert.falsy(call(s, "goal_complete", { reason = "All tests passed" }).is_error)
    local goal = s:request("sync").goal
    assert.equal("completed", goal.status)
    assert.equal("All tests passed", goal.reason)
    local count = #reminders(s)
    assert.truthy(call(s, "goal_complete", { reason = "again" }).is_error)
    assert.equal(count, #reminders(s))
  end)

  it("keeps the existing goal when nobody can approve the model's proposal", function()
    local s = rb.test.session()
    s:command("goal set Existing")
    assert.truthy(call(s, "goal_set", { text = "Proposed" }).is_error)
    assert.equal("Existing", s:request("sync").goal.text)
  end)
end)
