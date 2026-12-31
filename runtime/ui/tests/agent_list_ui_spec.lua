-- The child agents under the status line, and the keys that move into them.

-- The second every roster is pinned to. The elapsed column and the window
-- that keeps a finished child count from the wall clock, so each roster pins
-- the clock the rows read (`agent_list.now`) to this one second: the frame
-- the spec reads back then cannot be a second past the one the runs started
-- at.
local NOW = 1735689600

local function run(id, alias, status, extra)
  local row = {
    run_id = id, parent_session_id = "s-1", agent = "explore", focus = alias,
    status = status, background = true, alias = alias,
    model = "anthropic/claude-sonnet-5-5",
    last_action = "Read engine.rs",
  }
  for key, value in pairs(extra or {}) do row[key] = value end
  return row
end

local function ui(init)
  return rb.test.ui({ size = { width = 100, height = 30 }, files = { ["init.lua"] = init or "" } })
end

local function roster(u, runs)
  u:eval(("require('rb.ui.agent_list').now = function() return %d end"):format(NOW))
  u:receive({ RunList = { runs = runs } })
end

local function two(u)
  roster(u, {
    run("c1", "reviewer", "running", {
      started_at = NOW - 63, elapsed_ms = 63000, last_context_tokens = 12400, usage = { input_tokens = 10000, output_tokens = 2400 },
    }),
    run("c2", "explorer", "succeeded", {
      -- No start time: it sorts after the child that has one.
      model = "anthropic/claude-haiku-5-5", elapsed_ms = 130000,
      last_context_tokens = 30100, usage = { input_tokens = 30000, output_tokens = 100 },
    }),
  })
end

local function screen(u) return table.concat(u:text(), "\n") end

local function type_text(u, text)
  for ch in text:gmatch(".") do u:press(ch == " " and "<Space>" or ch) end
end

local function find_row(u, needle)
  for index, row in ipairs(u:text()) do
    if row:find(needle, 1, true) then return index, row end
  end
end

local function opened(u)
  return u:eval("return rb.ui.input.get().text")
end

describe("the agent list", function()
  it("is hidden without children", function()
    local u = ui()
    assert.falsy(find_row(u, "main"))
    local rows = u:text()
    assert.matches(rows[#rows], "shortcuts")
  end)

  it("sits under the status line with main first and one row per child", function()
    local u = ui()
    two(u)
    local rows = u:text()
    local status = find_row(u, "shortcuts")
    assert.same(status + 3, #rows, "main and two children under the status line")
    assert.matches(rows[status + 1], "^  ● main%s+↓ select · enter open$")
    local spinner = rows[status + 2]:gsub("^(    )%S+ ", "%1G ")
    assert.same("    G reviewer  sonnet-5.5 · 12.4k ctx · 1m03s · Read engine.rs", spinner)
    assert.same("    ✔ explorer  haiku-5.5  · 30.1k ctx · 2m10s · done", rows[status + 3])
  end)

  it("aligns the columns", function()
    local u = ui()
    roster(u, {
      run("c1", "a", "running", { started_at = NOW - 5, last_context_tokens = 900 }),
      run("c2", "longer-alias", "running", {
        started_at = NOW - 5, model = "zai/glm-5.3", last_context_tokens = 61000, usage = { input_tokens = 1500000, cache_read_tokens = 1300000 },
      }),
    })
    local _, first = find_row(u, " a  ")
    local _, second = find_row(u, "longer-alias")
    assert.same(first:find("sonnet", 1, true), second:find("glm", 1, true))
    assert.same(first:find("·", 1, true), second:find("·", 1, true))
    assert.matches(second, "61%.0k ctx")
  end)

  it("cuts the last action to the width", function()
    local u = rb.test.ui({ size = { width = 60, height = 30 } })
    roster(u, { run("c1", "reviewer", "running", {
      started_at = NOW - 5, last_action = "Read " .. string.rep("very-long-name/", 10) .. "engine.rs",
    }) })
    local _, row = find_row(u, "reviewer")
    assert.matches(row, "…$")
    assert.truthy(u:eval(string.format("return rb.ui.text.width(%q)", row)) <= 60)
  end)

  it("leaves out the columns no child has a value for", function()
    local u = ui()
    roster(u, { run("c1", "reviewer", "running", { model = "", last_action = "", activity = "thinking" }) })
    local _, row = find_row(u, "reviewer")
    assert.matches(row, "^    %S+ reviewer  0s · thinking$")
  end)

  it("shows an agent that waits for approval with a pause", function()
    local u = ui()
    roster(u, { run("c1", "reviewer", "running", { activity = "awaiting approval", last_action = "Read engine.rs" }) })
    local _, row = find_row(u, "reviewer")
    assert.matches(row, "⏸ reviewer")
    assert.matches(row, "awaiting approval")
    assert.falsy(row:find("Read engine"))
  end)

  it("replaces stale tool labels when writing, retrying or paused", function()
    local u = ui()
    roster(u, {
      run("c1", "one", "running", { activity = "writing" }),
      run("c2", "two", "running", { activity = "waiting to retry" }),
      run("c3", "three", "cancelled", { started_at = NOW - 1, elapsed_ms = 900, activity = "paused" }),
    })
    assert.matches(select(2, find_row(u, " one ")), "Writing a response")
    assert.matches(select(2, find_row(u, " two ")), "waiting to retry")
    assert.matches(select(2, find_row(u, " three ")), "paused")
  end)

  it("marks failed and cancelled children", function()
    local u = ui()
    roster(u, {
      run("c1", "one", "failed", { started_at = NOW - 5, elapsed_ms = 1000 }),
      run("c2", "two", "cancelled", { started_at = NOW - 5, elapsed_ms = 1000 }),
    })
    assert.matches(select(2, find_row(u, "✗ one")), "✗ one")
    assert.matches(select(2, find_row(u, "− two")), "− two")
  end)

  it("draws a finished child whose run took a fraction of a second", function()
    local u = ui()
    roster(u, { run("c1", "quick", "succeeded", { started_at = NOW - 5, elapsed_ms = 1234 }) })
    assert.truthy(find_row(u, "quick"))
  end)

  it("keeps a finished child for a minute only", function()
    local u = ui()
    roster(u, {
      run("c1", "fresh", "succeeded", { started_at = NOW - 30, elapsed_ms = 10000 }),
      run("c2", "stale", "succeeded", { started_at = NOW - 200, elapsed_ms = 10000 }),
    })
    assert.truthy(find_row(u, "fresh"))
    assert.falsy(find_row(u, "stale"))
    roster(u, { run("c2", "stale", "succeeded", { started_at = NOW - 200, elapsed_ms = 10000 }) })
    assert.falsy(find_row(u, "main"), "nothing to list")
  end)

  it("takes at most six rows and says how many it left out", function()
    local u = ui()
    local runs = {}
    for i = 1, 9 do
      runs[i] = run("c" .. i, "agent" .. i, "running", { started_at = NOW - i })
    end
    roster(u, runs)
    local rows = u:text()
    local main = find_row(u, "● main")
    assert.same(main + 5, #rows)
    assert.matches(rows[#rows], "%+5 more")
  end)

  it("uses the alias that @ inserts", function()
    local u = ui()
    two(u)
    u:press("@")
    type_text(u, "revi")
    u:press("<Enter>")
    local alias = opened(u):match("^@(%S+)")
    assert.same("reviewer", alias)
    assert.truthy(find_row(u, alias))
  end)
end)

-- The text of the row that holds the selection, or nil while the list does
-- not have the keyboard.
local function selected(u)
  local node = u:render("agent_list")
  for _, child in ipairs(node.children or {}) do
    local text, hit = "", false
    for _, span in ipairs(child.spans or {}) do
      text = text .. span.text
      hit = hit or span.style == "agents.selected"
    end
    if hit then return (text:gsub("%s+$", "")) end
  end
end

-- The messages sent to a child's own session (`SubmitInput`), as `message`
-- and `child_id`.
local function steers(u)
  local out = {}
  for _, request in ipairs(u:sent()) do
    local submit = request.SubmitInput
    if submit and submit.session_id ~= "s-1" then
      out[#out + 1] = { message = submit.content, child_id = submit.session_id }
    end
  end
  return out
end

local function watches(u)
  local out = {}
  for _, request in ipairs(u:sent()) do
    if request.WatchChild then out[#out + 1] = request.WatchChild end
  end
  return out
end

describe("moving into the agent list", function()
  it("Down on the last input row focuses main", function()
    local u = ui()
    two(u)
    assert.falsy(selected(u))
    u:press("<Down>")
    assert.matches(selected(u), "main")
    -- The hint belongs to the input.
    assert.falsy(find_row(u, "enter open"))
  end)

  it("Down in the middle of the text moves the cursor and not the focus", function()
    local u = ui()
    two(u)
    u:eval("rb.ui.input.set('one\\ntwo', 0)")
    u:press("<Down>")
    assert.falsy(selected(u))
    assert.same({ 1, 2 }, u:eval("local r, n = rb.ui.input.cursor_row(); return { r, n }"))
    u:press("<Down>")
    assert.matches(selected(u), "main")
    -- The text and the cursor stay where they were.
    assert.same("one\ntwo", opened(u))
    assert.same(4, u:eval("return rb.ui.input.get().cursor"))
  end)

  it("recalls newer messages and the draft before selecting main", function()
    local u = ui()
    two(u)
    for _, text in ipairs({ "first", "second" }) do
      u:paste(text)
      u:press("<Enter>")
    end
    u:paste("draft")
    for _, step in ipairs({
      { "<Up>", "second" }, { "<Up>", "first" },
      { "<Down>", "second" }, { "<Down>", "draft" },
    }) do
      u:press(step[1])
      assert.same(step[2], opened(u))
      assert.falsy(selected(u))
    end
    u:press("<Down>")
    assert.matches(selected(u), "● main")
  end)

  it("Down without children keeps its input behavior", function()
    local u = ui()
    u:eval("rb.ui.input.set('one\\ntwo', 0)")
    u:press("<Down>")
    assert.same({ 1, 2 }, u:eval("local r, n = rb.ui.input.cursor_row(); return { r, n }"))
    assert.falsy(selected(u))
  end)

  it("moves with Up and Down, and stays on the ends", function()
    local u = ui()
    two(u)
    u:press("<Down>")
    assert.matches(selected(u), "main")
    u:press("<Down>")
    assert.matches(selected(u), "reviewer")
    u:press("<Down>")
    assert.matches(selected(u), "explorer")
    u:press("<Down>")
    assert.matches(selected(u), "explorer")
    u:press("<Up>")
    assert.matches(selected(u), "reviewer")
    u:press("<Up>")
    assert.matches(selected(u), "● main")
  end)

  it("Up from the top row returns to the input with the cursor intact", function()
    local u = ui()
    two(u)
    u:paste("hello")
    u:press("<Left>")
    u:press("<Down>")
    assert.matches(selected(u), "● main")
    u:press("<Up>")
    assert.falsy(selected(u))
    u:press("X")
    assert.same("hellXo", opened(u))
  end)

  it("Esc returns to the input", function()
    local u = ui()
    two(u)
    u:press("<Down>")
    u:press("<Esc>")
    assert.falsy(selected(u))
    u:press("x")
    assert.same("x", opened(u))
  end)

  it("typing and pasting while the list has the keyboard go to the input", function()
    local u = ui()
    two(u)
    u:press("<Down>")
    assert.matches(selected(u), "main")
    u:paste("paste ")
    -- j and k type like every letter: the list navigates with the arrows.
    type_text(u, "jkl")
    assert.same("paste jkl", opened(u))
    assert.falsy(selected(u), "the keyboard is back in the input")
    -- Down from the input reaches the list again.
    u:press("<Down>")
    assert.matches(selected(u), "main")
  end)

  it("Enter opens the selected running child as a live view", function()
    local u = ui()
    two(u)
    u:press("<Down>")
    u:press("<Down>")
    u:press("<Enter>")
    assert.same(1, #watches(u))
    assert.same("c1", watches(u)[1].child_session_id)
    assert.matches(selected(u), "reviewer")
    -- The input now steers the child.
    u:paste("use tabs")
    u:press("<Enter>")
    assert.same("use tabs", steers(u)[1].message)
  end)

  it("Enter on main returns from a child's view", function()
    local u = ui()
    two(u)
    u:press("<Down>")
    u:press("<Down>")
    u:press("<Enter>")
    assert.truthy(u:eval("return rb.ui.agent.list()[1].id"))
    u:press("<Up>")
    assert.matches(selected(u), "○ main")
    u:press("<Enter>")
    assert.matches(selected(u), "● main")
  end)

  it("keeps the selection on the same child when the roster changes", function()
    local u = ui()
    two(u)
    u:press("<Down>")
    u:press("<Down>")
    u:press("<Down>")
    assert.matches(selected(u), "explorer")
    roster(u, {
      run("c0", "newcomer", "running", { started_at = NOW - 200 }),
      run("c1", "reviewer", "running", { started_at = NOW - 63 }),
      run("c2", "explorer", "succeeded", { started_at = NOW - 130, elapsed_ms = 130000 }),
    })
    assert.matches(selected(u), "explorer")
  end)
end)

describe("a child's view", function()
  local function open_reviewer(u)
    two(u)
    u:press("<Down>")
    u:press("<Down>")
    u:press("<Enter>")
  end

  it("marks the viewed child in the list, which stays under the input", function()
    local u = ui()
    open_reviewer(u)
    local _, marked = find_row(u, "▸")
    assert.matches(marked, "reviewer")
    assert.matches(select(2, find_row(u, "pause")), "Ctrl%+Enter send now")
    assert.matches(select(2, find_row(u, "○ main")), "○ main")
    -- The observe state stacks its own border and prompt groups; the alias
    -- look itself is the theme's link of those groups.
    assert.matches(rb.json.encode(u:render("input")), "ui%.input%.border%+ui%.input%.border%.observe")
    assert.matches(rb.json.encode(u:render("input")), "ui%.input%.prompt%+ui%.input%.prompt%.observe")
  end)

  it("opens siblings in sequence and returns to the viewed row after editing", function()
    local u = ui()
    open_reviewer(u)
    assert.matches(selected(u), "reviewer")
    u:press("<Down>")
    assert.matches(selected(u), "explorer")
    u:press("<Enter>")
    assert.matches(selected(u), "explorer")
    assert.same("c2", watches(u)[2].child_session_id)
    u:press("<Esc>")
    assert.falsy(selected(u))
    u:press("<Down>")
    assert.matches(selected(u), "explorer")
  end)

  it("keeps a child's history and recalled draft separate from main", function()
    local u = ui()
    u:paste("parent message")
    u:press("<Enter>")
    u:paste("parent draft")
    open_reviewer(u)
    u:press("<Esc>")
    u:press("<Up>")
    assert.same("", opened(u))
    u:paste("child message")
    u:press("<Enter>")
    u:paste("child draft")
    u:press("<Up>")
    assert.same("child message", opened(u))
    u:press("<Down>")
    assert.same("child draft", opened(u))
    u:press("<Up>")
    u:press("<Esc>")
    assert.same("parent draft", opened(u))
    u:press("<Up>")
    assert.same("parent message", opened(u))
    u:press("<Down>")
    assert.same("parent draft", opened(u))
  end)

  it("typing from the list in a child's view steers the child", function()
    local u = ui()
    open_reviewer(u)
    u:press("<Down>")
    assert.matches(selected(u), "explorer")
    type_text(u, "hold on")
    assert.same("hold on", opened(u))
    assert.falsy(selected(u), "the keyboard is back in the input")
    u:press("<Enter>")
    assert.same("hold on", steers(u)[1].message)
  end)

  it("Esc first returns to the child input and then to main", function()
    local u = ui()
    open_reviewer(u)
    u:press("<Down>")
    u:press("<Esc>")
    assert.falsy(selected(u))
    assert.matches(select(2, find_row(u, "○ main")), "○ main")
    u:press("<Esc>")
    assert.matches(select(2, find_row(u, "main")), "● main")
  end)

  it("keeps a viewed child listed after its window", function()
    local u = ui()
    open_reviewer(u)
    roster(u, { run("c1", "reviewer", "succeeded", { started_at = NOW - 400, elapsed_ms = 1000 }) })
    assert.truthy(find_row(u, "reviewer"))
  end)

  it("names the pending agent view while its first page is in flight", function()
    local u = ui()
    roster(u, { run("c1", "reviewer", "running", { started_at = NOW }) })
    u:press("<Down>")
    u:press("<Down>")
    u:press("<Enter>")
    assert.truthy(find_row(u, "Loading agent conversation"))
  end)

  it("shows the child's model in the status line", function()
    local u = ui()
    roster(u, { run("c1", "reviewer", "running", { started_at = NOW, model = "zai/glm-5.3" }) })
    u:press("<Down>")
    u:press("<Down>")
    u:press("<Enter>")
    local _, status = find_row(u, "shortcuts")
    assert.matches(status, "glm%-5%.3")
    u:press("<Esc>")
    u:press("<Esc>")
    _, status = find_row(u, "shortcuts")
    assert.falsy(status:find("glm", 1, true))
  end)
end)

describe("the tree below a child's view", function()
  local function nested(u)
    roster(u, {
      run("c1", "reviewer", "running", { started_at = NOW - 63 }),
      run("g1", "digger", "running", { started_at = NOW - 10, parent_session_id = "c1", depth = 1 }),
    })
  end

  it("lists a child's children only while its view is open, and enters them", function()
    local u = ui()
    nested(u)
    assert.falsy(find_row(u, "digger"), "main lists its own children")
    u:press("<Down>")
    u:press("<Down>")
    u:press("<Enter>")
    assert.same("c1", watches(u)[1].child_session_id)
    local _, row = find_row(u, "digger")
    assert.truthy(row, "the child's children are listed under it")
    -- Down to the grandchild and in: the same steps lead down the tree.
    u:press("<Down>")
    assert.matches(selected(u), "digger")
    u:press("<Enter>")
    assert.same("g1", watches(u)[#watches(u)].child_session_id)
    local _, marked = find_row(u, "▸")
    assert.matches(marked, "digger")
    -- A message goes to the grandchild's own session.
    u:paste("dig deeper")
    u:press("<Enter>")
    assert.same("g1", steers(u)[1].child_id)
  end)

  it("opens main directly from a grandchild and restores the draft", function()
    local u = ui()
    nested(u)
    u:paste("parent draft")
    u:eval("rb.ui.agent.open('g1')")
    u:press("<Down>")
    assert.matches(selected(u), "digger")
    u:press("<Up>")
    u:press("<Up>")
    assert.matches(selected(u), "○ main")
    u:press("<Enter>")
    assert.same("parent draft", opened(u))
    assert.matches(select(2, find_row(u, "main")), "● main")
  end)

  it("Esc in a grandchild prompt returns to main directly", function()
    local u = ui()
    nested(u)
    u:eval("rb.ui.agent.open('g1')")
    u:press("<Esc>")
    assert.matches(select(2, find_row(u, "main")), "● main")
  end)
end)
