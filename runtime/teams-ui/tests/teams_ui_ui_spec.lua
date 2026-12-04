-- The team and pipeline panels and the layouts that carry them.

local function joined(rows)
  return table.concat(rows, "\n")
end

describe("run_progress", function()
  it("says so when nothing runs", function()
    local u = rb.test.ui({ size = { width = 40, height = 12 } })
    assert.matches(joined(u:text("run_progress")), "No active runs")
  end)

  it("lists the runs with their agent and label", function()
    local u = rb.test.ui({ size = { width = 40, height = 12 } })
    local text = joined(u:text("run_progress", {
      runs = { by_id = {
        r1 = { agent_id = "explore", status = "running", label = "map the repo" },
        r2 = { agent_id = "planner", status = "done" },
      } },
    }))
    assert.matches(text, "explore")
    assert.matches(text, "map the repo")
    assert.matches(text, "planner")
  end)
end)

describe("team_messages", function()
  it("groups messages under their team", function()
    local u = rb.test.ui({ size = { width = 50, height = 20 } })
    local text = joined(u:text("team_messages", {
      teams = {
        by_id = { t1 = { id = "t1", name = "alpha-team" } },
        messages = { { team_id = "t1", from = "worker", body = "found the bug" } },
      },
    }))
    assert.matches(text, "alpha%-team")
    assert.matches(text, "found the bug")
  end)
end)

describe("the other panels", function()
  it("render against an empty state without an error", function()
    local u = rb.test.ui({ size = { width = 50, height = 12 } })
    for _, panel in ipairs({ "pipeline_progress", "shared_context" }) do
      assert.truthy(u:render(panel), panel)
    end
    assert.same(u:diagnostics(), {})
  end)
end)

describe("the layouts", function()
  it("leaves the team panels out of the shipped layout", function()
    local u = rb.test.ui({ size = { width = 140, height = 40 } })
    assert.falsy(joined(u:text()):find("No active runs", 1, true))
    assert.matches(joined(u:text("run_progress")), "No active runs")
    assert.same(u:diagnostics(), {})
  end)

  it("lets a user layout place the team panels", function()
    local u = rb.test.ui({
      size = { width = 140, height = 40 },
      files = { ["init.lua"] = [[
        rb.ui.layout.replace("default", { root = { direction = "vertical", children = {
          { direction = "horizontal", grow = 1, children = {
            { panel = "transcript", grow = 1, min_height = 5 },
            { direction = "vertical", width = 38, children = {
              { panel = "team_messages", grow = 1, min_height = 6 },
              { panel = "run_progress", height = 7 },
            } },
          } },
          { panel = "statusline", height = 1 },
          { panel = "input", height = 7 },
        } } })
      ]] },
    })
    assert.matches(joined(u:text()), "No active runs")
    assert.same(u:diagnostics(), {})
  end)
end)
