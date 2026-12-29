-- The UI half: the panel, the segment, the transcript card, a user layout that
-- places the panels and the sync after a rewind.

local function item(content, status, active_form)
  return { content = content, status = status or "pending", active_form = active_form }
end

local LIST = {
  item("Write the parser", "completed"),
  item("Add tests", "in_progress", "Adding tests"),
  item("Update docs"),
}

local function joined(rows)
  return table.concat(rows, "\n")
end

local function with_list(items)
  return { plugins = { todo = { items = items } } }
end

local function ui(opts)
  local spec = { size = { width = 140, height = 40 } }
  for key, value in pairs(opts or {}) do
    spec[key] = value
  end
  return rb.test.ui(spec)
end

-- What a user puts in init.lua to get a side column with the panels.
local SIDE_LAYOUT = [[
  for _, panel in ipairs({ "agents", "sidebar" }) do
    rb.ui.command.register("flip-" .. panel, {
      slash = true, args = {},
      run = function() return { kind = "ui_action", action = "toggle_panel." .. panel } end,
    })
  end
  rb.ui.layout.replace("default", {
    root = { direction = "vertical", children = {
      { direction = "horizontal", grow = 1, children = {
        { panel = "transcript", grow = 1, min_height = 5 },
        { direction = "vertical", width = 38, children = {
          { panel = "todo", height = 12 },
          { panel = "agents", height = 10 },
        } },
      } },
      { panel = "statusline", height = 1 },
      { panel = "input", height = 7 },
    } },
  })
]]

local function side_ui(opts)
  opts = opts or {}
  opts.files = opts.files or { ["init.lua"] = SIDE_LAYOUT }
  return ui(opts)
end

-- The rows `rb.ui.todo` fits into a panel of the given inner size, as text.
local function fitted(u, items, width, height)
  return u:eval(string.format([[
    local rows = require("rb.ui.todo").panel_rows(rb.json.decode(%q), %d, %d)
    local out = {}
    for _, row in ipairs(rows) do
      local text = {}
      for _, span in ipairs(row.spans) do text[#text + 1] = span.text end
      out[#out + 1] = table.concat(text)
    end
    return out
  ]], rb.json.encode(items), width, height))
end

describe("the agent roster", function()
  it("shows typed run state below Todo and distinguishes cancelled from failed", function()
    local u = side_ui()
    u:plugin_event("todo", "items", LIST)
    local state = { runs = { by_id = {
      ["child-1"] = { agent_id = "explore", focus = "Inspect parser", status = "running", background = true },
      ["child-2"] = { agent_id = "explore", focus = "Review auth", status = "cancelled" },
    } } }
    local screen = joined(u:text("agents", state))
    assert.matches(screen, "Inspect parser")
    assert.matches(screen, "Review auth")
    assert.falsy(screen:find("child-1", 1, true))
    assert.matches(screen, "cancelled")
    assert.matches(joined(u:text()), "Update docs")
    assert.falsy(joined(u:text()):find("explore", 1, true))
    assert.same(u:diagnostics(), {})
  end)

  it("fits narrow, short panels", function()
    local u = ui()
    local rows = u:eval([[require("rb.ui.agents").rows({ runs = { by_id = {
      a = { agent_id = "explore", status = "failed" },
      b = { agent_id = "review", status = "cancelled" },
    } } }, 1)]])
    assert.same(#rows, 1)
    local focused = u:eval([[require("rb.ui.agents").rows({ runs = { by_id = {
      ["long-private-session-uuid"] = { agent_id = "reviewer", focus = "Inspect parser", status = "running" },
    } } }, 1)]])
    assert.same(#focused, 1)
    assert.same(focused[1].spans[1].text, "▶ Inspect parser")
    assert.falsy(joined(u:text(nil, { runs = { by_id = { a = { agent_id = "explore", status = "failed" } } } })):find("explore", 1, true), "the shipped layout has no agents panel")
  end)
end)

-- The bottom of the screen: the rows from the first one that holds `from`.
local function from_row(rows, from)
  for index, row in ipairs(rows) do
    if row:find(from, 1, true) then
      local out = {}
      for i = index, #rows do
        out[#out + 1] = (rows[i]:gsub("%s+$", ""))
      end
      return out
    end
  end
  return {}
end

describe("the panel", function()
  it("heads the list with the done and total counts and marks each state", function()
    local u = ui()
    u:plugin_event("todo", "items", LIST)
    local rows = from_row(u:text(), "Tasks 1/3")
    assert.same({ rows[1], rows[2], rows[3], rows[4] }, {
      "Tasks 1/3",
      "  ✔ Write the parser",
      "  ◼ Adding tests",
      "  ◻ Update docs",
    })
    local screen = joined(u:text())
    assert.falsy(screen:find("◼ Add tests", 1, true), "the active form stands in for the content")
  end)

  it("sits between the transcript and the input and takes no border", function()
    local u = ui()
    u:plugin_event("todo", "items", LIST)
    local rows = u:text()
    local header, box
    for index, row in ipairs(rows) do
      if row:find("Tasks 1/3", 1, true) then header = index end
      if row:find("╭", 1, true) then box = index end
    end
    assert.truthy(header and box)
    assert.same(box - header, 4, "the header and three items, then the input box")
    assert.falsy(rows[header]:find("│", 1, true))
  end)

  it("styles the header dim, the active item in the accent and a finished item crossed out", function()
    local u = ui()
    u:plugin_event("todo", "items", LIST)
    local nodes = u:eval(([[
      local rows = require("rb.ui.todo").panel_rows(rb.json.decode(%q), 40, 7)
      local out = {}
      for _, row in ipairs(rows) do out[#out + 1] = row.spans end
      return out
    ]]):format(rb.json.encode(LIST)))
    assert.same(nodes[1][1].style, "todo.header")
    assert.same(nodes[2][2].style, "todo.done")
    assert.same(nodes[3][2].style, "todo.active")
    assert.same(nodes[4][2].style, "todo.pending")
  end)

  it("takes no rows while the list is empty, and the layout gives them back", function()
    local u = ui()
    local empty = u:text()
    u:plugin_event("todo", "items", LIST)
    u:plugin_event("todo", "items", nil)
    local again = u:text()
    assert.same(again, empty)
    assert.falsy(joined(again):find("Tasks", 1, true))
  end)

  it("is left out with rb.opt.todo.panel = false", function()
    local u = ui({ opts = { todo = { panel = false } } })
    u:plugin_event("todo", "items", LIST)
    assert.falsy(joined(u:text()):find("Tasks", 1, true))
  end)

  it("wraps a long item under its text", function()
    local u = ui()
    assert.same(fitted(u, { item("Rewrite the whole configuration loader") }, 22, 5), {
      "Tasks 0/1",
      "  ◻ Rewrite the whole",
      "    configuration",
      "    loader",
    })
  end)

  it("fits a list that is short enough as it is", function()
    local u = ui()
    assert.same(fitted(u, LIST, 30, 7), {
      "Tasks 1/3", "  ✔ Write the parser", "  ◼ Adding tests", "  ◻ Update docs",
    })
  end)

  it("folds finished items into one done row when the list does not fit", function()
    local u = ui()
    local items = {}
    for i = 1, 6 do
      items[#items + 1] = item("done " .. i, "completed")
    end
    items[#items + 1] = item("working", "in_progress", "Working")
    items[#items + 1] = item("next")
    assert.same(fitted(u, items, 30, 5), {
      "Tasks 6/8", "  ✔ 6 done", "  ◼ Working", "  ◻ next",
    })
    assert.same(#fitted(u, items, 30, 9), 9, "all rows when they fit")
  end)

  it("cuts the tail with a count when the open items do not fit", function()
    local u = ui()
    local items = {}
    for i = 1, 9 do
      items[#items + 1] = item("step " .. i)
    end
    assert.same(fitted(u, items, 30, 5), {
      "Tasks 0/9", "  ◻ step 1", "  ◻ step 2", "  ◻ step 3", "  … 6 more",
    })
  end)

  it("stops at seven rows in the shipped layout", function()
    local u = ui({ size = { width = 100, height = 40 } })
    local items = {}
    for i = 1, 20 do items[i] = item("step " .. i) end
    u:plugin_event("todo", "items", items)
    local rows = from_row(u:text(), "Tasks 0/20")
    local count = 0
    for _, row in ipairs(rows) do
      if row:find("╭", 1, true) then break end
      count = count + 1
    end
    assert.same(count, 7)
  end)

  it("never draws more rows than it has", function()
    local u = ui()
    local items = {}
    for i = 1, 30 do
      items[#items + 1] = item("a task with a name long enough to wrap in a narrow column " .. i, i % 3 == 0 and "completed" or "pending")
    end
    for height = 1, 12 do
      assert.truthy(#fitted(u, items, 18, height) <= height, "height " .. height)
    end
  end)

  it("draws against a state it was never sent without an error", function()
    local u = ui()
    assert.truthy(u:render("todo"))
    assert.truthy(u:render("todo", { plugins = { todo = { items = "not a list" } } }))
    assert.same(u:diagnostics(), {})
  end)
end)

describe("the statusline segment", function()
  it("is not in the default line, since the checklist shows the count", function()
    local u = ui({ size = { width = 200, height = 24 } })
    assert.falsy(u:statusline(with_list(LIST)):find("todo", 1, true))
  end)

  it("joins the center group with segment = true", function()
    local u = ui({ size = { width = 200, height = 24 }, opts = { todo = { segment = true } } })
    assert.falsy(u:statusline():find("todo", 1, true), "nothing without a list")
    assert.matches(u:statusline(with_list(LIST)), "todo 1/3")
  end)
end)

describe("the shipped layout", function()
  it("has no side column, with or without items", function()
    local u = ui()
    local before = joined(u:text())
    assert.falsy(before:find("No agents.", 1, true))
    u:plugin_event("todo", "items", LIST)
    local screen = joined(u:text())
    assert.matches(screen, "Update docs")
    assert.falsy(screen:find("No agents.", 1, true))
    assert.same(u:diagnostics(), {})
  end)

  it("has no toggle commands for the panels", function()
    local u = ui()
    for _, name in ipairs({ "toggle-todo", "toggle-agents", "toggle-sidebar" }) do
      assert.falsy(u:eval(string.format(
        [[for _, c in ipairs(rb.ui.command.list()) do if c.name == %q then return true end end return false]],
        name
      )), name)
    end
  end)
end)

describe("a user layout with side panels", function()
  it("shows the agent panel below Todo and hides panels by id", function()
    local u = side_ui()
    u:plugin_event("todo", "items", LIST)
    local screen = joined(u:text())
    assert.matches(screen, "Update docs")
    assert.matches(screen, "No agents%.")
    assert.truthy(screen:find("Update docs", 1, true) < screen:find("No agents.", 1, true))
    u:command("/flip-agents")
    assert.falsy(joined(u:text()):find("No agents.", 1, true))
    u:command("/flip-sidebar")
    assert.falsy(joined(u:text()):find("Update docs", 1, true), "the group toggle hides all members")
    u:command("/flip-sidebar")
    assert.matches(joined(u:text()), "No agents%.", "and shows them again")
    assert.matches(joined(u:text()), "Update docs")
    assert.same(u:diagnostics(), {})
  end)

  it("starts with the panels rb.opt.ui.panels.default_hidden names hidden", function()
    local u = side_ui({
      files = { ["init.lua"] = SIDE_LAYOUT .. 'rb.opt.ui.panels = { default_hidden = { "agents" } }' },
    })
    u:plugin_event("todo", "items", LIST)
    local screen = joined(u:text())
    assert.matches(screen, "Update docs")
    assert.falsy(screen:find("No agents.", 1, true))
  end)

  it("leaves /todo working without any side column", function()
    local u = ui()
    u:plugin_event("todo", "items", LIST)
    u:command("/todo")
    assert.matches(joined(u:text()), "Update docs")
    u:press("q")
    assert.same(u:diagnostics(), {})
  end)
end)

describe("/todo view", function()
  it("opens an empty view without a turn or a notice, and closes it", function()
    local u = ui()
    u:command("/todo")
    assert.matches(joined(u:text()), "No todos%.")
    assert.same(u:notifications(), {})
    assert.same(u:sent(), {})
    u:press("q")
    assert.falsy(joined(u:text()):find("No todos.", 1, true))
  end)

  it("shows every item and updates live", function()
    local u = ui({ size = { width = 100, height = 24 } })
    u:plugin_event("todo", "items", LIST)
    u:command("/todo")
    local screen = joined(u:text())
    assert.matches(screen, "◼ Adding tests")
    assert.matches(screen, "◻ Update docs")
    u:plugin_event("todo", "items", { item("Changed task") })
    assert.matches(joined(u:text()), "Changed task")
    u:press("q")
    assert.same(u:diagnostics(), {})
  end)

  it("keeps the end of an item reachable in a narrow window", function()
    -- Three cells of text a row: the suffix wraps as `aEF`, `GHb`.
    local u = ui({ size = { width = 8, height = 20 } })
    u:plugin_event("todo", "items", { item(string.rep("a", 40) .. "EFGH" .. string.rep("b", 8)) })
    u:command("/todo")
    assert.falsy(joined(u:text()):find("GH", 1, true), "the suffix starts below the visible page")
    local seen = ""
    for _ = 1, 20 do
      u:press("j")
      seen = seen .. "\n" .. joined(u:text())
    end
    assert.truthy(seen:find("GHb", 1, true), "wrapped suffix must be visible after scrolling")
  end)

  it("pages through a long list", function()
    local items = {}
    for i = 1, 40 do items[i] = item("Task " .. i) end
    local u = ui({ size = { width = 80, height = 20 } })
    u:plugin_event("todo", "items", items)
    u:command("/todo")
    assert.matches(joined(u:text()), "Task 1")
    assert.falsy(joined(u:text()):find("Task 40", 1, true))
    for _ = 1, 40 do u:press("<PageDown>") end
    assert.matches(joined(u:text()), "Task 40")
  end)
end)

describe("/todos", function()
  it("is gone: /todo is the one command", function()
    local u = ui()
    local names = u:eval([[
      local out = {}
      for _, c in ipairs(rb.ui.command.list()) do out[c.name] = true end
      return out
    ]])
    assert.truthy(names.todo)
    assert.falsy(names.todos)
  end)
end)

describe("the transcript card", function()
  local function call(todos)
    return {
      id = "a-1",
      role = "Assistant",
      created_at = 1,
      content = { { type = "tool_use", id = "t-1", name = "todo_write", input = { todos = todos } } },
    }
  end

  local function result(output, display, is_error)
    return {
      id = "r-1",
      role = "Tool",
      created_at = 2,
      content = { {
        type = "tool_result",
        tool_use_id = "t-1",
        tool_name = "todo_write",
        output = output,
        display = display,
        is_error = is_error or false,
      } },
    }
  end

  it("shows the counts and what the call changed, and no second card for the result", function()
    local u = ui({ size = { width = 100, height = 30 } })
    u:receive({ MessageAdded = { message = call(LIST) } })
    local pending = joined(u:text())
    assert.matches(pending, "Todo")
    assert.matches(pending, "1 of 3 done")
    u:receive({ MessageAdded = { message = result("Todo list updated: 1 of 3 completed, 1 in progress.", {
      total = 3,
      completed = 1,
      in_progress = 1,
      more = 0,
      changes = {
        { op = "added", content = "Update docs" },
        { op = "completed", content = "Write the parser" },
        { op = "started", content = "Add tests", active_form = "Adding tests" },
        { op = "removed", content = "Old chore" },
      },
    }) } })
    local screen = joined(u:text())
    assert.matches(screen, "1 of 3 done")
    assert.matches(screen, "%+ Update docs")
    assert.matches(screen, "✓ Write the parser")
    assert.matches(screen, "▶ Adding tests")
    assert.matches(screen, "%- Old chore")
    assert.falsy(screen:find("Todo list updated", 1, true), "the model's line is not shown")
    assert.falsy(screen:find("todos", 1, true), "the raw input is not shown")
  end)

  it("shows the refusal of a list the daemon half did not take", function()
    local u = ui({ size = { width = 100, height = 30 } })
    u:receive({ MessageAdded = { message = call({ item("a", "in_progress"), item("b", "in_progress") }) } })
    u:receive({ MessageAdded = { message = result(
      "Todo list not updated: 2 items are in_progress, at most 1 may be.", nil, true) } })
    local screen = joined(u:text())
    assert.matches(screen, "Todo list not updated: 2 items are in_progress")
  end)

  it("shows a call whose input was refused before it ran", function()
    local u = ui({ size = { width = 100, height = 30 } })
    u:receive({ MessageAdded = { message = {
      id = "a-1",
      role = "Assistant",
      created_at = 1,
      content = { { type = "tool_use", id = "t-1", name = "todo_write", input = { todos = "no" } } },
    } } })
    u:receive({ MessageAdded = { message = result("Invalid input for todo_write: input.todos: expected array, got string", nil, true) } })
    assert.matches(joined(u:text()), "Invalid input for todo_write")
  end)

  it("says a cleared list was cleared", function()
    local u = ui({ size = { width = 100, height = 30 } })
    u:receive({ MessageAdded = { message = call({}) } })
    assert.matches(joined(u:text()), "cleared")
  end)

  it("caps the changes it lists", function()
    local u = ui({ size = { width = 100, height = 40 } })
    local todos, changes = {}, {}
    for i = 1, 12 do
      todos[i] = item("task " .. i)
      changes[i] = { op = "added", content = "task " .. i }
    end
    u:receive({ MessageAdded = { message = call(todos) } })
    u:receive({ MessageAdded = { message = result("ok", { total = 12, completed = 0, in_progress = 0, more = 0, changes = changes }) } })
    local screen = joined(u:text())
    assert.matches(screen, "task 8")
    assert.falsy(screen:find("task 9", 1, true))
    assert.matches(screen, "… 4 more changes")
  end)

  it("loads without a card hook when the user replaced the tools module", function()
    local u = ui({ files = { ["lua/rb/ui/renderers/tools.lua"] = "return {}" } })
    assert.same(u:diagnostics(), {})
    assert.matches(joined(u:text("todo", with_list(LIST))), "Update docs")
  end)

  it("leaves other tools to the generic card", function()
    local u = ui({ size = { width = 100, height = 30 } })
    u:receive({ MessageAdded = { message = {
      id = "a-1",
      role = "Assistant",
      created_at = 1,
      content = { { type = "tool_use", id = "t-1", name = "shell", input = { command = "ls" } } },
    } } })
    u:receive({ MessageAdded = { message = {
      id = "r-1",
      role = "Tool",
      created_at = 2,
      content = { { type = "tool_result", tool_use_id = "t-1", tool_name = "shell", output = "a.txt", is_error = false } },
    } } })
    assert.matches(joined(u:text()), "a%.txt")
  end)
end)

local REWOUND = {
  session_id = "s-1",
  revision = 3,
  removed_messages = 2,
  messages = {},
  permission_mode = "regular",
  usage_total = { input_tokens = 0, output_tokens = 0 },
  last_context_tokens = 0,
  provider = "anthropic",
  model = "claude-sonnet-4-5",
}

describe("a rewind", function()
  it("asks the daemon half for the list the cut transcript holds", function()
    local u = ui()
    u:receive({ SessionRewound = REWOUND })
    local sent = u:sent()
    local asked
    for _, request in ipairs(sent) do
      if request.PluginRequest and request.PluginRequest.plugin == "todo" then
        asked = request.PluginRequest
      end
    end
    assert.truthy(asked, "a PluginRequest went out")
    assert.equal(asked.plugin, "todo")
    assert.equal(asked.method, "sync")
  end)

  it("skips todo sync when the tool is off", function()
    local u = ui({ opts = { todo = { tool = false } } })
    u:receive({ SessionRewound = REWOUND })
    for _, request in ipairs(u:sent()) do
      assert.falsy(request.PluginRequest and request.PluginRequest.plugin == "todo")
    end
  end)
end)
