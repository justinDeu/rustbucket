-- Auto review as the transcript and the status line show it: the row of a
-- call under review, the line of a decision the reviewer made, the mode chip
-- while the reviewer's circuit is open, and the turn paused on a card.

local function ui() return rb.test.ui({ size = { width = 120, height = 80 } }) end

local function msg(id, role, content) return { id = id, role = role, content = content, created_at = 1 } end
local function call(id, command)
  return { type = "tool_use", id = id, name = "shell", input = { command = command } }
end
local function result(id, output, display)
  local r = {
    type = "tool_result", tool_use_id = id, tool_name = "shell",
    output = output, is_error = false, images = {},
  }
  if display then r.display = display end
  return r
end

local function transcript(u, state)
  return table.concat(u:text("transcript", state), "\n")
end

-- The row of the call whose id is `id`: the line that names its command.
local function row_of(text, command)
  local start = 0
  while true do
    local from, to = text:find("\n", start + 1, true)
    local line = text:sub(start + 1, from and from - 1 or #text)
    if line:find(command, 1, true) then return line end
    if not from or to >= #text then break end
    start = to
  end
  error("no row names " .. command .. "\n" .. text)
end

describe("auto review in the transcript", function()
  it("says reviewing on the row of the call under review, and only that one", function()
    local u = ui()
    local text = transcript(u, { transcript = {
      messages = { msg("m1", "Assistant", { call("a", "cargo test"), call("b", "git push origin main") }) },
      reviewing = { "a" },
    } })
    assert.matches(row_of(text, "cargo test"), "reviewing")
    assert.falsy(row_of(text, "git push origin main"):find("reviewing"))
  end)

  it("drops the mark once the call has its result", function()
    local u = ui()
    local state = { transcript = {
      messages = {
        msg("m1", "Assistant", { call("a", "cargo test") }),
        msg("m2", "Tool", { result("a", "status: 0\nstdout:\nok") }),
      },
      reviewing = { "a" },
    } }
    local text = transcript(u, state)
    assert.falsy(text:find("reviewing"), "the settled call is no longer under review\n" .. text)
  end)

  it("names the spinner's work while the reviewer judges the batch", function()
    local u = ui()
    local state = { transcript = {
      messages = { msg("m1", "Assistant", { call("a", "cargo test") }) },
      reviewing = { "a" },
      streaming = { tools_executing = true, pending_tools = { "a" } },
    } }
    assert.matches(transcript(u, state), "Reviewing%.%.%.")
    state.transcript.reviewing = {}
    assert.matches(transcript(u, state), "Running tools%.%.%.")
    assert.falsy(transcript(u, state):find("Reviewing"))
  end)

  it("labels the call the reviewer allowed with who allowed it", function()
    local u = ui()
    local text = transcript(u, { transcript = { messages = {
      msg("m1", "Assistant", { call("a", "cargo test") }),
      msg("m2", "Tool", { result("a", "status: 0\nstdout:\nok", {
        auto_approval = { reviewer = "review-provider/review-model" },
      }) }),
    } } })
    assert.matches(row_of(text, "cargo test"), "Auto%-classifier approved · review%-provider/review%-model")
  end)
end)

describe("auto review in the status line", function()
  local function status(u, fields)
    local state = { permission = { current_mode = "auto" } }
    for key, value in pairs(fields or {}) do state[key] = value end
    return u:statusline(state)
  end

  it("keeps the mode chip and stays quiet while the reviewer works", function()
    local u = ui()
    local line = status(u, { transcript = {
      streaming = { tools_executing = true, pending_tools = { "a" } },
      reviewing = { "a" },
    } })
    assert.matches(line, "reviewing")
    assert.matches(line, "auto$")
    assert.falsy(line:find("auto review blocked", 1, true))
  end)

  it("says the reviewer is blocked once its circuit opens", function()
    local u = ui()
    local state = { permission = { current_mode = "auto", auto_review_blocked = true } }
    local line = u:statusline(state)
    assert.matches(line, "auto review blocked")
    assert.matches(line, "auto$")
    state.permission.auto_review_blocked = false
    assert.falsy(u:statusline(state):find("auto review blocked", 1, true))
  end)

  it("says paused while a card waits, whatever the daemon last said", function()
    local u = ui()
    local line = status(u, {
      daemon = { status = "running tools…", connection = { phase = "connected" } },
      transcript = { streaming = { tools_executing = true, pending_tools = { "a" } } },
      approval = { batch = { { approval_id = "ap-1", tool_name = "shell" } } },
    })
    assert.matches(line, "paused")
    assert.falsy(line:find("running tools", 1, true))
    assert.falsy(line:find("thinking", 1, true))
  end)
end)
