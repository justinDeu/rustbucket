describe("the goal panel", function()
  it("follows the current session and exposes its state for custom layouts", function()
    local u = rb.test.ui()
    u:plugin_event("goal", "current", { text = "Review the parser", status = "active" })
    assert.matches(table.concat(u:text(), "\n"), "Review the parser")
    u:plugin_event("goal", "current", { text = "Check CI", status = "completed", reason = "Green" })
    assert.matches(table.concat(u:text(), "\n"), "✓ Goal")
    assert.equal("Green", u:eval([[rb.ui.plugin_state("goal", "current").reason]]))
    assert.same({}, u:diagnostics())
  end)

  it("keeps the accent on the gutter and the last visible line in the body color", function()
    local u = rb.test.ui({ size = { width = 72, height = 24 } })
    u:plugin_event("goal", "current", { text = "Release\n- Build\n- Check\n- Ship", status = "active" })
    local rows = u:render("goal").children
    assert.equal(3, #rows)
    assert.matches(rows[1].spans[1].text, "Goal")
    assert.equal("ui.accent", rows[1].spans[1].style)
    assert.equal("- Check", rows[3].spans[2].text)
    assert.equal("body", rows[3].spans[2].style)
    assert.matches(rows[3].spans[3].text, "/goal")
    assert.same({}, u:diagnostics())
  end)

  it("can put the goal only in the status line", function()
    local u = rb.test.ui({ opts = { goal = { panel = false, segment = true } } })
    u:plugin_event("goal", "current", { text = "Green build", status = "paused" })
    assert.matches(table.concat(u:text(), "\n"), "Paused goal · Green build")
  end)
end)

describe("a proposed goal", function()
  it("keeps the cursor visible and lets the owner edit the middle of a long proposal", function()
    local u = rb.test.ui({ size = { width = 72, height = 24 } })
    local prefix = ("Check the tests. "):rep(8)
    u:receive({ Question = { question = {
      id = "proposal", session_id = "s-1", kind = "plugin",
      title = "Set a goal?", body = "Edit the proposal.",
      fields = { { name = "text", type = "string", title = "Goal", required = true,
        default = prefix .. "☃!" } },
      options = { { id = "accept", label = "Accept", submits = true }, { id = "deny", label = "Keep" } },
      default = "deny",
    } } })
    assert.matches(table.concat(u:text(), "\n"), "☃!")
    u:press("<Left>")
    u:press("<Backspace>")
    u:press("x")
    u:press("<Enter>")
    u:press("<Enter>")
    assert.equal(prefix .. "x!", u:sent()[1].Answer.values.text)
    assert.same({}, u:diagnostics())
  end)
end)
