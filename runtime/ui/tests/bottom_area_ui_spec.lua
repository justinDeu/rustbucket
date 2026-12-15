-- The bottom of the default screen: the optional todo checklist, the input
-- box that grows with its text, and the status line under it.

local function ui(opts)
  local spec = { size = { width = 100, height = 40 } }
  for key, value in pairs(opts or {}) do
    spec[key] = value
  end
  return rb.test.ui(spec)
end

-- The index of the first row holding `needle`, or nil.
local function row_of(rows, needle, from)
  for index = from or 1, #rows do
    if rows[index]:find(needle, 1, true) then
      return index
    end
  end
end

-- The rows of the input box on screen: its top and bottom border.
local function box(rows)
  local top = row_of(rows, "╭")
  local bottom = row_of(rows, "╰", top)
  return top, bottom
end

local function lines(n)
  local out = {}
  for i = 1, n do
    out[i] = "line " .. i
  end
  return table.concat(out, "\n")
end

describe("the default layout", function()
  it("stacks the transcript, the input box and the status line", function()
    local u = ui()
    local rows = u:text()
    local top, bottom = box(rows)
    assert.truthy(top and bottom)
    assert.same(bottom - top, 2, "an empty input is one text row between the borders")
    assert.same(bottom + 1, #rows, "the status line is the last row, under the box")
    assert.matches(rows[#rows], "shortcuts")
    assert.truthy(row_of(rows, "rustbucket") < top, "the transcript is above the box")
  end)

  it("puts the checklist between the transcript and the input only while it has items", function()
    local u = ui()
    local without = u:text()
    local bare_top = box(without)
    u:plugin_event("todo", "items", {
      { content = "One", status = "completed" },
      { content = "Two", status = "in_progress", active_form = "Doing two" },
      { content = "Three", status = "pending" },
    })
    local rows = u:text()
    local top, bottom = box(rows)
    local header = row_of(rows, "Tasks 1/3")
    assert.truthy(header and header < top)
    assert.same(top - header, 4, "the header and three items sit right above the box")
    assert.same(bottom + 1, #rows)
    assert.same(top, bare_top, "the box and the status line stay where they were")
    u:plugin_event("todo", "items", nil)
    assert.same(u:text(), without)
  end)

  it("keeps the focus layout to the transcript and the input", function()
    local u = ui({ files = { ["init.lua"] = 'rb.ui.layout.activate("focus")' } })
    local rows = u:text()
    local _, bottom = box(rows)
    assert.same(bottom, #rows, "the box is the last row: no status line")
    assert.falsy(row_of(rows, "shortcuts"))
  end)
end)

describe("the input box", function()
  it("grows with what is typed and stops at ten text rows", function()
    local u = ui()
    local function height()
      local top, bottom = box(u:text())
      return bottom - top - 1
    end
    assert.same(height(), 1)
    u:paste(lines(3))
    assert.same(height(), 3)
    u:paste("\n" .. lines(5))
    assert.same(height(), 8)
    u:paste("\n" .. lines(20))
    assert.same(height(), 10)
    assert.same(select(2, box(u:text())) + 1, 40, "the status line stays on the last row")
  end)

  it("grows when a long line wraps", function()
    local u = ui()
    u:paste(string.rep("word ", 60))
    local top, bottom = box(u:text())
    assert.truthy(bottom - top - 1 >= 3)
  end)

  it("shows a dim placeholder while empty and not afterwards", function()
    local u = ui()
    assert.matches(table.concat(u:text(), "\n"), "Ask for a change, a fix or an explanation")
    local node = rb.json.encode(u:render("input"))
    assert.matches(node, "ui.input.placeholder")
    u:paste("hi")
    assert.falsy(table.concat(u:text(), "\n"):find("Ask for a change", 1, true))
  end)

  it("takes another placeholder from the option", function()
    local u = ui({ files = { ["init.lua"] = 'rb.opt.ui.input = { placeholder = "Say it" }' } })
    assert.matches(table.concat(u:text(), "\n"), "Say it")
  end)

  it("carries no key hints while idle, and the steering keys during a turn", function()
    local u = ui()
    local idle = u:render("input")
    assert.falsy(idle.footer)
    assert.same(idle.style, "ui.input.border+ui.input.border.idle")
    local running = u:render("input", { transcript = { streaming = { tools_executing = true } } })
    assert.same(running.footer, " enter steers · esc stops")
    assert.same(running.style, "ui.input.border+ui.input.border.busy")
    local queued = u:render("input", { transcript = {
      streaming = { tools_executing = true },
      queued_messages = { { text = "later" } },
    } })
    assert.same(queued.footer, " enter steers · esc takes back")
  end)

  it("shows the navigation and selection keys during a forward search", function()
    local u = ui()
    u:press("<C-f>")
    local rows = u:text()
    local top, bottom = box(rows)
    assert.matches(rows[top + 1], "/ search")
    assert.matches(rows[bottom], "n next  N back")
    assert.matches(rows[bottom], "%^O thinking open")
  end)

  it("marks an empty reverse search even in a narrow layout without a status line", function()
    local u = ui({ size = { width = 48, height = 20 },
      files = { ["init.lua"] = 'rb.ui.layout.activate("focus")' } })
    u:press("<C-r>")
    local rows = u:text()
    local top, bottom = box(rows)
    assert.matches(rows[top + 1], "%? reverse search")
    assert.matches(rows[bottom], "n next  N back")
  end)

  it("respects a custom search title and footer in both directions", function()
    local u = ui({ files = { ["init.lua"] = [[
      rb.opt.ui.input = { states = { search = { title = "Find a message", footer = "Select a match" } } }
    ]] } })
    for _, key in ipairs({ "<C-f>", "<C-r>" }) do
      u:press(key)
      local rows = u:text()
      local top, bottom = box(rows)
      assert.matches(rows[top], "Find a message")
      assert.matches(rows[bottom], "Select a match")
      u:press("<Esc>")
    end
  end)

  it("counts repeated hits and makes n and N navigation keys only after Enter", function()
    for _, direction in ipairs({
      { key = "<C-r>", first = "[3/3]", prompt = "?" },
      { key = "<C-f>", first = "[1/3]", prompt = "/" },
    }) do
      local u = ui()
      u:receive({ MessageAdded = { message = {
        id = "a1", role = "Assistant", created_at = 1,
        content = { { type = "text", text = "NN here, nn there and nn again" } },
      } } })
      u:press(direction.key)
      u:press("n")
      u:press("<S-n>")
      local function check(expected, editing)
        local rows = u:text()
        local top, bottom = box(rows)
        local row = rows[editing and top + 1 or top]
        assert.truthy(row:find(expected, 1, true), row)
        assert.truthy(row:find(direction.prompt, 1, true), row)
        assert.matches(rows[bottom], "n next  N back")
        assert.falsy(table.concat(rows):find("after Enter", 1, true))
        assert.falsy(rows[#rows]:find(expected, 1, true), rows[#rows])
      end
      check(direction.first, true)
      assert.truthy(row_of(u:text(), "nN"))
      u:press("<Enter>")
      check(direction.first, false)
      u:press("n")
      check("[2/3]", false)
      u:press("<S-n>")
      check(direction.first, false)
      u:press("i")
      assert.falsy(row_of(u:text(), "n next"))
    end
  end)

  it("includes folded thinking for one search and restores the fold on return to typing", function()
    local u = ui()
    u:receive({ MessageAdded = { message = {
      id = "a1", role = "Assistant", created_at = 1, content = {
        { type = "thinking", text = "Hidden cobalt detail\nLast line" },
        { type = "text", text = "Done" },
      },
    } } })
    u:press("<C-r>")
    u:paste("cobalt")
    assert.truthy(row_of(u:text(), "[no matches]"))
    assert.truthy(row_of(u:text(), "^O thinking open"))
    u:press("<C-o>")
    assert.truthy(row_of(u:text(), "^O thinking all"))
    assert.truthy(row_of(u:text(), "[1/1]"))
    assert.truthy(row_of(u:text(), "Hidden cobalt detail"))
    u:press("<Enter>")
    assert.truthy(row_of(u:text(), "Hidden cobalt detail"))
    u:press("i")
    assert.falsy(row_of(u:text(), "Hidden cobalt detail"))
    u:press("<C-r>")
    u:paste("cobalt")
    assert.truthy(row_of(u:text(), "[no matches]"))
  end)

  it("respects both the configured fold state and the default search scope", function()
    for _, case in ipairs({
      { options = "roles = { thinking = { collapsed = false } }", toggled = "[1/1]" },
      { options = "search_collapsed_thinking = true", toggled = "[no matches]" },
    }) do
      local u = ui({ files = { ["init.lua"] = "rb.opt.ui.transcript = { " .. case.options .. " }" } })
      u:receive({ MessageAdded = { message = {
        id = "m", role = "Assistant", created_at = 1,
        content = { { type = "thinking", text = "cobalt detail" } },
      } } })
      u:press("<C-r>")
      u:paste("cobalt")
      assert.truthy(row_of(u:text(), "[1/1]"))
      u:press("<C-o>")
      assert.truthy(row_of(u:text(), case.toggled))
      u:press("<Esc>")
      u:press("<C-f>")
      u:paste("cobalt")
      assert.truthy(row_of(u:text(), "[1/1]"))
    end
  end)

  it("moves the count to the border when it would cover a long query", function()
    local u = ui({ size = { width = 32, height = 16 } })
    local query = "abcdefghijklmnopqrstuvwxy"
    u:receive({ MessageAdded = { message = {
      id = "a1", role = "Assistant", created_at = 1,
      content = { { type = "text", text = query } },
    } } })
    u:press("<C-r>")
    u:paste(query)
    local rows = u:text()
    local top = box(rows)
    assert.matches(rows[top], "%[1/1%]")
    assert.truthy(rows[top + 1]:find(query, 1, true))
    u:press("<Enter>")
    rows = u:text()
    assert.matches(rows[box(rows)], "%?abc.*%[1/1%]")
  end)

  it("keeps the count and direction keys in a small focus layout after Enter", function()
    local u = ui({ size = { width = 32, height = 16 },
      files = { ["init.lua"] = 'rb.ui.layout.activate("focus")' } })
    u:receive({ MessageAdded = { message = {
      id = "a1", role = "Assistant", created_at = 1,
      content = { { type = "text", text = "one two one" } },
    } } })
    u:press("<C-r>")
    u:paste("one")
    local rows = u:text()
    assert.matches(rows[box(rows) + 1], "%? one.*%[2/2%]")
    assert.truthy(row_of(rows, "n/N"))
    u:press("<Enter>")
    u:press("n")
    rows = u:text()
    assert.matches(rows[box(rows)], "%?one.*%[1/2%]")
    assert.truthy(row_of(rows, "n next  N back"))
  end)
end)

describe("the status line", function()
  local STATE = {
    working_dir = "/home/me/work/rustbucket",
    model = { current = "glm-5.3", reasoning_effort = "high" },
    provider = { current = "zai-coding" },
    permission = { current_mode = "plan" },
  }

  it("names the model and the folder, not the provider, effort or full path", function()
    local u = ui()
    local line = u:statusline(STATE)
    assert.matches(line, "glm%-5%.3 │ rustbucket")
    assert.falsy(line:find("zai-coding", 1, true))
    assert.falsy(line:find("high", 1, true))
    assert.falsy(line:find("/home/me", 1, true))
  end)

  it("keeps the other forms as segments", function()
    local u = ui()
    local function seg(id)
      return u:eval(string.format("return rb.ui.statusline.segment_render(%q, rb.json.decode(%q))",
        id, rb.json.encode(STATE)))
    end
    assert.same(seg("effort").text, "high")
    assert.same(seg("provider").text, "zai-coding")
    assert.same(seg("cwd_path").text, "/home/me/work/rustbucket")
  end)

  it("puts the permission mode at the right edge, colored by mode", function()
    local u = ui()
    local line = u:statusline(STATE)
    assert.matches(line, "plan$")
    assert.matches(line, "%? shortcuts │ plan$")
    for _, mode in ipairs({ "plan", "regular", "auto", "dangerous" }) do
      local seg = u:eval(string.format(
        [[return rb.ui.statusline.segment_render("permission_mode", { permission = { current_mode = %q } })]], mode))
      -- The mode's color rides on the segment's base group, stacked under
      -- the segment's own spans.
      assert.same(seg.style, "ui.statusline.perm." .. mode .. "+ui.statusline.seg.permission_mode")
    end
  end)

  it("hides the shortcut hint while a turn runs", function()
    local u = ui()
    local running = u:statusline({ transcript = { streaming = { tools_executing = true } } })
    assert.falsy(running:find("shortcuts", 1, true))
  end)

  it("separates the sections with a dim separator", function()
    local u = ui()
    local node = u:render("statusline", STATE)
    local found
    for _, span in ipairs(node.spans) do
      if span.text == " │ " then found = span.style end
    end
    assert.same(found, "ui.statusline.sep")
  end)

  it("shows the mode chip and the transient segments only when they have something to say", function()
    local u = ui()
    local quiet = u:statusline(STATE)
    assert.falsy(quiet:find("INSERT", 1, true))
    assert.falsy(quiet:find("jobs", 1, true))
    assert.falsy(quiet:find("offline", 1, true))
    local link = u:statusline({ daemon = { connection = { phase = "gave_up" } } })
    assert.matches(link, "offline")
  end)

  it("lines up under the first typed letter of the input box", function()
    local u = ui()
    local rows = u:text()
    local line = rows[#rows]
    local box_row = rows[row_of(rows, "❯")]
    local function column(text, needle)
      return utf8.len(text:sub(1, text:find(needle, 1, true) - 1))
    end
    assert.same(column(line, "—") or column(line, "%S"), column(box_row, "Ask"))
  end)
end)
