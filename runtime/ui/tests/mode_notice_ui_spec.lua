-- The notice that a mode cannot run for want of a reviewer: a framed card
-- where the session starts, from the daemon's `ModeUnavailable`, gone once
-- the mode changes or the user sends a line.

local HELLO = { { id = "u1", role = "User", content = { { type = "text", text = "hello" } }, created_at = 1 } }

local function opened(width, messages)
  local u = rb.test.ui({ size = { width = width or 100, height = 30 } })
  u:receive({ SessionOpened = {
    session_id = "s1",
    messages = messages or HELLO,
    permission_mode = "regular",
    usage_total = { input_tokens = 0, output_tokens = 0 },
    last_context_tokens = 0,
    session_cost = 0,
  } })
  return u
end

local function unavailable(u, fallback, missing)
  u:receive({ ModeUnavailable = {
    session_id = "s1", mode = "auto", label = "Auto", fallback = fallback,
    missing = missing or { "provider", "model" },
  } })
end

local function screen(u)
  return table.concat(u:text(), "\n")
end

-- The rows of the frame, top border to bottom border.
local function frame(u)
  local rows, inside = {}, false
  for _, row in ipairs(u:text()) do
    if row:find("╭─ !", 1, true) then inside = true end
    if inside then rows[#rows + 1] = row end
    if inside and row:find("╰", 1, true) then break end
  end
  return rows
end

-- The frame's words on one line, whatever the width wrapped.
local function words(u)
  local out = {}
  for _, row in ipairs(frame(u)) do
    for _, glyph in ipairs({ "│", "╭", "╮", "╰", "╯", "─" }) do
      row = row:gsub(glyph, " ")
    end
    out[#out + 1] = row
  end
  return (table.concat(out, " "):gsub("%s+", " "))
end

describe("rb.ui.mode_notice", function()
  it("frames the fallback, why, and both ways to name the reviewer", function()
    local u = opened()
    unavailable(u, "regular")
    local rows = frame(u)
    assert.matches(rows[1], "╭─ ! Auto mode is off ─", 1, true)
    assert.matches(rows[1], "─ running in Regular ─╮", 1, true)
    assert.matches(rows[#rows], "─ Default mode Regular in /settings stops this ─╯", 1, true)
    for _, row in ipairs(rows) do
      assert.equal(utf8.len(rows[1]), utf8.len(row), row)
    end
    local text = words(u)
    assert.matches(text, "No reviewer model is set: tool calls ask you first.", 1, true)
    assert.matches(text, "/settings Auto review › Model", 1, true)
    assert.matches(text, "init.lua rb.opt.permissions = { modes = { auto = {", 1, true)
    assert.matches(text, 'reviewer = { provider = "…", model = "…" }', 1, true)
    local all = screen(u)
    assert.truthy(all:find("hello", 1, true) < all:find("Auto mode is off", 1, true))
  end)

  it("says a refused switch keeps the mode, and names a missing provider", function()
    local u = opened()
    unavailable(u, nil, { "model" })
    local rows = frame(u)
    assert.matches(rows[1], "! Auto mode needs a reviewer ─", 1, true)
    assert.matches(rows[1], "─ mode unchanged ─╮", 1, true)
    assert.matches(words(u), "No reviewer model is set, so auto mode cannot run.", 1, true)
    assert.equal(nil, screen(u):find("stops this", 1, true))
    unavailable(u, "regular", { "provider" })
    assert.matches(words(u), "The reviewer model has no provider set: tool calls ask you first.", 1, true)
  end)

  it("sits above the welcome screen of a session with no message yet", function()
    local u = opened(60, rb.json.array({}))
    unavailable(u, "regular")
    local all = screen(u)
    assert.truthy(all:find("● rustbucket", 1, true), all)
    assert.truthy(all:find("Auto mode is off", 1, true) < all:find("● rustbucket", 1, true), all)
    assert.truthy(all:find("stops this", 1, true), "the whole card shows on a short screen")
  end)

  it("says why in one line at 60 columns", function()
    local u = opened(60)
    unavailable(u, "regular")
    assert.matches(frame(u)[2], "│ No reviewer model is set: tool calls ask you first.", 1, true)
  end)

  it("stays above the reply that streams", function()
    local u = opened()
    unavailable(u, "regular")
    u:receive({ AssistantMessageStart = rb.json.null })
    u:receive({ AssistantTextDelta = { text = "Reading the helper now." } })
    local all = screen(u)
    assert.truthy(all:find("Auto mode is off", 1, true) < all:find("Reading the helper now.", 1, true), all)
  end)

  it("wraps the Lua line under itself and keeps to a narrow screen", function()
    local u = opened(60)
    unavailable(u, "regular")
    local rows = frame(u)
    assert.truthy(#rows > 0, screen(u))
    local seen = false
    for at, row in ipairs(rows) do
      assert.truthy(utf8.len(row) <= 60, row)
      if row:find("init.lua", 1, true) then
        seen = true
        -- The Lua goes on under itself, broken where it reads.
        assert.matches(rows[at + 1], "│              reviewer = {", 1, true)
        assert.matches(rows[at + 2], '│                provider = "…",', 1, true)
        assert.matches(rows[at + 5], "│            } } }", 1, true)
      end
    end
    assert.truthy(seen, screen(u))
  end)

  it("goes when the mode changes or a line is sent, not when a turn ends", function()
    local u = opened()
    unavailable(u, "regular")
    u:receive({ PermissionModeChanged = { mode = "plan", session_id = "s1" } })
    assert.equal(nil, screen(u):find("mode is off", 1, true))
    unavailable(u, "regular")
    u:receive({ TurnReady = { session_id = "s1" } })
    assert.truthy(screen(u):find("mode is off", 1, true), "a wake turn leaves it")
    -- Typing leaves it up, so /settings can be typed with it in view.
    u:press("h")
    u:press("i")
    assert.truthy(screen(u):find("mode is off", 1, true))
    u:press("<Enter>")
    assert.equal(nil, screen(u):find("mode is off", 1, true))
  end)
end)
