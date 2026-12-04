-- The diff rows of the tool surface (runtime/doc/surfaces.md, "tool"):
-- every `rb.opt.ui.tool.diff` option, one spec each — the unified default
-- with its sign gutter and number column, the layout switches, the caps —
-- and the split's column math under a wide character and a tab, the
-- fallback below `split_min_width`, a `tool.result` hook over the layout,
-- and the approval card's preview, which draws with the same options.

-- A one-hunk edit preview: a context row around one replaced line, with
-- tabs between each number and its text the way the payload carries them.
local PREVIEW = table.concat({
  "@@edit_file@@",
  "src/notes.txt +2 -1",
  "@ -10,3 +10,3",
  " 10\tkeep me",
  "-11\told line",
  "+11\tnew line",
  " 12\ttail",
}, "\n") .. "\n"

local function msg(id, role, content)
  return { id = id, role = role, content = content, created_at = 1 }
end

local function edit_call(id, preview)
  return {
    type = "tool_use", id = id, name = "edit_file",
    input = { path = "src/notes.txt" }, preview = preview,
  }
end

local function edit_result(id, output)
  return {
    type = "tool_result", tool_use_id = id, tool_name = "edit_file",
    output = output, is_error = false,
  }
end

-- One UI at the width the spec draws at, with the diff options (and the
-- edit card's fold forced open, so the body draws whatever the transcript
-- state says).
local function ui(diff, width)
  local tools = "tools = { edit_file = { fold = \"open\" } }"
  local init
  if diff then
    init = string.format("rb.opt.ui.tool = { diff = %s, %s }", diff, tools)
  else
    init = string.format("rb.opt.ui.tool = { %s }", tools)
  end
  return rb.test.ui({
    size = { width = width or 100, height = 40 },
    files = { ["init.lua"] = init },
  })
end

local function feed(u)
  u:receive({ MessageAdded = { message = msg("a1", "Assistant", { edit_call("a1", PREVIEW) }) } })
  u:receive({ MessageAdded = { message = msg("r1", "Tool", { edit_result("a1", "applied") }) } })
end

local function text(u) return table.concat(u:text(), "\n") end

describe("the diff options of the tool surface", function()
  it("draws the unified layout with signs and line numbers by default", function()
    local u = ui()
    feed(u)
    local screen = text(u)
    assert.matches(screen, "src/notes%.txt  %+2 %-1", "the file header carries the counts")
    assert.matches(screen, "@ %-10,3 %+10,3", "the hunk header")
    assert.matches(screen, "10 keep me", "a context row")
    assert.matches(screen, "%- 11 old line", "a removed row: sign, number, text")
    assert.matches(screen, "%+ 11 new line", "an added row")
    assert.matches(screen, "12 tail", "the closing context row")
    assert.same(u:diagnostics(), {})
  end)

  it("drops the number column when line_numbers is false", function()
    local u = ui("{ line_numbers = false }")
    feed(u)
    local screen = text(u)
    assert.matches(screen, "%- old line", "the sign stands without a number")
    assert.falsy(screen:find(" 11 old line", 1, true), "no number column")
  end)

  it("draws a bar for the sign when gutter is bar", function()
    local u = ui("{ gutter = \"bar\" }")
    feed(u)
    local screen = text(u)
    assert.matches(screen, "▌ 11 old line", "the bar in the removed row's color")
    assert.falsy(screen:find("- 11 old line", 1, true), "no sign")
  end)

  it("draws no marker column when gutter is none", function()
    local u = ui("{ gutter = \"none\" }")
    feed(u)
    local screen = text(u)
    assert.matches(screen, "11 old line", "the number with no marker before it")
    assert.falsy(screen:find("- 11 old line", 1, true), "no sign")
    assert.falsy(screen:find("▌", 1, true), "no bar")
  end)

  it("indents the whole diff with indent", function()
    local u = ui("{ indent = 6 }")
    feed(u)
    local screen = text(u)
    assert.matches(screen, "      src/notes%.txt", "the file header indented")
    assert.matches(screen, "      %- 11 old line", "a row indented")
  end)

  it("caps the rows at max_rows and says what was left out", function()
    local u = ui("{ max_rows = 3 }")
    feed(u)
    local screen = text(u)
    assert.matches(screen, "10 keep me", "the first rows up to the cap")
    assert.matches(screen, "3 more diff rows · za to expand", "the count with the expand hint")
    assert.falsy(screen:find("12 tail", 1, true), "the rows past the cap are gone")
  end)

  it("splits old and new side by side once the width pays for it", function()
    -- split_min_width under the screen's 100 columns: the split draws.
    local u = ui("{ layout = \"split\", split_min_width = 40 }", 100)
    feed(u)
    local rows = u:text()
    local screen = table.concat(rows, "\n")
    assert.matches(screen, "│", "the divider between the sides")
    -- One row holds the old and the new line of a change.
    local paired = false
    for _, row in ipairs(rows) do
      if row:find("old line", 1, true) and row:find("new line", 1, true) then
        paired = true
      end
    end
    assert.truthy(paired, "a change's old and new side on one row:\n" .. screen)
    assert.falsy(screen:find("%- 11 old line\n"), "no unified row for a paired change")
    assert.same(u:diagnostics(), {})
  end)

  it("keeps the split's divider on one column under a wide character and a tab", function()
    local payload = table.concat({
      "@@edit_file@@",
      "src/notes.txt +2 -1",
      " 20\tplain\there",
      "-21\t日本語 side",
      "+21\tlatin side",
    }, "\n") .. "\n"
    local u = ui("{ layout = \"split\", split_min_width = 40 }", 100)
    u:receive({ MessageAdded = { message = msg("a2", "Assistant", { edit_call("a2", payload) }) } })
    -- The split drew: one row pairs the wide old side with the latin new
    -- one, on a real divider. (The drawn screen cannot be measured here:
    -- a backend buffer's diff leaves stale cells in a wide character's
    -- continuation columns, so the columns are read from the rows the
    -- renderer built, on the UI's VM where `rb.ui.text` lives.)
    local screen = text(u)
    assert.matches(screen, "│")
    assert.matches(screen, "latin side")
    local columns = u:eval(string.format([[
      local d = require("rb.ui.renderers.tools.diff")
      local payload = %q
      local files = d.from_preview(payload, nil, function(p) return p end,
        function(t)
          local out = {}
          for line in (t .. "\n"):gmatch("(.-)\n") do out[#out + 1] = line end
          return out
        end)
      local rows = d.rows(files, { diff = { layout = "split", split_min_width = 40 } }, 100)
      local out = {}
      for _, row in ipairs(rows) do
        local before = 0
        for _, span in ipairs(row.spans or {}) do
          if span.text:find("│", 1, true) then
            out[#out + 1] = before
            break
          end
          before = before + rb.ui.text.width(span.text)
        end
      end
      return out
    ]], payload))
    assert.equal(2, #columns, "the split built its rows: one context pair, one change")
    assert.equal(columns[1], columns[2],
      "one divider column in cells: a wide character and a tab cannot drift it")
  end)

  it("falls back to unified below split_min_width", function()
    -- split_min_width over the screen's 100 columns: the split refuses.
    local u = ui("{ layout = \"split\", split_min_width = 140 }", 100)
    feed(u)
    local rows = u:text()
    local screen = table.concat(rows, "\n")
    assert.matches(screen, "%- 11 old line", "the unified layout: sign, number, text")
    for _, row in ipairs(rows) do
      assert.falsy(
        row:find("old line", 1, true) and row:find("new line", 1, true),
        "no row pairs the sides:\n" .. screen
      )
    end
  end)

  it("keeps a tool.result hook working over the layout", function()
    local u = rb.test.ui({
      size = { width = 100, height = 40 },
      files = {
        ["init.lua"] = table.concat({
          "rb.opt.ui.tool = { tools = { edit_file = { fold = \"open\" } } }",
          "rb.ui.hook.set(\"tool.result\", function(vm)",
          "  return { { kind = \"line\", spans = {",
          "    { text = \"RESULT-HOOK \", style = \"ui.tool.summary\" },",
          "    { text = vm.tool, style = \"ui.tool.summary\" },",
          "  } } }",
          "end, { key = \"edit_file\" })",
        }, "\n"),
      },
    })
    feed(u)
    local screen = text(u)
    assert.matches(screen, "RESULT%-HOOK edit_file", "the hook drew the result card")
    assert.matches(screen, "%- 11 old line", "the call's card keeps its diff")
    assert.same(u:diagnostics(), {})
  end)
end)

describe("the approval card's diff preview", function()
  local function ask(u)
    u:receive({ BatchApprovalRequested = { session_id = "s-1", held_allow = {}, items = { {
      approval_id = "ed-1", tool_name = "edit_file",
      args = { path = "src/notes.txt" },
      reason = "Review this action", mode = "regular", matched_rules = { "ask-edit" },
      has_preview = true,
      preview = {
        tool_use_id = "ed-1", args = { path = "src/notes.txt" }, text = PREVIEW,
      },
    } } } })
  end

  it("draws the preview through the diff options", function()
    local u = rb.test.ui({ size = { width = 100, height = 24 } })
    ask(u)
    local screen = text(u)
    assert.matches(screen, "@ %-10,3 %+10,3", "the hunk header")
    assert.matches(screen, "%- 11 old line", "the unified layout: sign, number, text")
    assert.matches(screen, "%+ 11 new line", "the added row")
  end)

  it("honors the diff options the transcript draws with", function()
    local u = rb.test.ui({
      size = { width = 100, height = 24 },
      files = {
        ["init.lua"] = "rb.opt.ui.tool = { diff = { line_numbers = false } }",
      },
    })
    ask(u)
    local screen = text(u)
    assert.matches(screen, "%- old line", "no number column on the card either")
    assert.falsy(screen:find(" 11 old line", 1, true), "the option reached the preview")
  end)
end)

describe("the diff options an option function can answer", function()
  it("clamps indent, max_rows and split_min_width", function()
    local out = rb.test.ui({ size = { width = 80, height = 24 } }):eval([[
      local o = require("rb.ui.renderers.tools.diff").options({
        indent = 1e9, max_rows = 1e12, split_min_width = 1e12,
      })
      local low = require("rb.ui.renderers.tools.diff").options({
        indent = -5, max_rows = -1, split_min_width = 0 / 0,
      })
      return { #o.indent, o.max_rows, o.split_min_width, #low.indent, low.max_rows, low.split_min_width }
    ]])
    assert.same({ 16, 1000, 1000, 0, 1, 140 }, out)
  end)
end)

describe("the approval card's diff preview", function()
  it("parses only what the card can show", function()
    local out = rb.test.ui({ size = { width = 80, height = 24 } }):eval([[
      local diff = require("rb.ui.renderers.tools.diff")
      local lines = { "@@edit_file@@", "big.txt +2900 -0", "@ -0,0 +1,2900" }
      for i = 1, 2900 do
        lines[#lines + 1] = "+" .. i .. "\tline " .. i
      end
      local drawn = diff.approval_preview_rows(table.concat(lines, "\n") .. "\n", 100, 8)
      return { #drawn.rows, drawn.hidden, diff.last_parsed_lines }
    ]])
    assert.equal(8, out[1], "the cap")
    assert.equal(2903 - 2 - 8, out[2], "what was left out")
    assert.equal(14, out[3], "the marker, the header and a few rows more")
  end)
end)
