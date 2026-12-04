-- The result a schema child records: the spawn result card shows it as JSON
-- (one line while the card is folded, an indented tree once it is open) and
-- the /agents detail carries its display copy.

local function msg(id, role, content)
  return { id = id, role = role, content = content, created_at = 1 }
end

local function spawn_call(id)
  return {
    type = "tool_use", id = id, name = "spawn",
    input = { title = "Review core", task = "Review core.rs", agent = "reviewer" },
  }
end

local function spawn_result(id, payload)
  return {
    type = "tool_result", tool_use_id = id, tool_name = "spawn",
    output = payload, is_error = false,
  }
end

local function recorded_payload()
  return table.concat({
    '{"spawn_id":"run-a","alias":"review-core","status":"completed","is_error":false,',
    '"elapsed_seconds":3,',
    '"result":{"summary":"clean","findings":[{"path":"src/core.rs","text":"unused import"}]},',
    '"output":"I looked at core.rs."}',
  })
end

local function add(u, m) u:receive({ MessageAdded = { message = m } }) end

describe("a spawn result with a recorded object", function()
  it("renders the result between the status and the prose", function()
    local u = rb.test.ui({ size = { width = 120, height = 60 } })
    add(u, msg("a", "Assistant", { spawn_call("a") }))
    add(u, msg("r", "Tool", { spawn_result("a", recorded_payload()) }))
    local text = table.concat(u:text(), "\n")
    assert.matches(text, "review%-core · completed")
    -- The recorded object is shown, both its keys and its values.
    assert.matches(text, "summary")
    assert.matches(text, "findings")
    assert.matches(text, "unused import")
    assert.matches(text, "I looked at core%.rs%.")
    local result_at = text:find("summary", 1, true)
    local prose_at = text:find("I looked at core.rs.", 1, true)
    assert.truthy(result_at and prose_at and result_at < prose_at, "the result comes before the prose")
  end)

  it("leaves a payload with no result as it was", function()
    local u = rb.test.ui({ size = { width = 120, height = 60 } })
    add(u, msg("a", "Assistant", { spawn_call("a") }))
    add(u, msg("r", "Tool", {
      spawn_result("a", '{"spawn_id":"run-a","alias":"review-core","status":"completed","is_error":false,"elapsed_seconds":1,"output":"plain"}'),
    }))
    local text = table.concat(u:text(), "\n")
    assert.matches(text, "review%-core · completed")
    assert.falsy(text:find("summary", 1, true))
  end)
end)
