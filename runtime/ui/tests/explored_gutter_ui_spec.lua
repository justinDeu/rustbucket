-- The Explored group's gutter through the real painter: every child hangs off
-- the shared heading with the same connector, wrapped continuations included.

local function group_messages()
  return {
    {
      id = "a",
      role = "Assistant",
      created_at = 1,
      content = {
        { type = "tool_use", id = "r", name = "read_file", input = { path = "src/main.rs" } },
        { type = "tool_use", id = "g", name = "grep", input = { pattern = "needle" } },
        { type = "tool_use", id = "l", name = "glob", input = { pattern = "*.rs" } },
      },
    },
    {
      id = "results",
      role = "User",
      created_at = 2,
      content = {
        { type = "tool_result", tool_use_id = "r", tool_name = "read_file",
          output = "1\tfn main() {}\n2\tlet wrapped = 1;" },
        { type = "tool_result", tool_use_id = "g", tool_name = "grep", is_error = true,
          output = "grep: no such file or directory to search in" },
        { type = "tool_result", tool_use_id = "l", tool_name = "glob", output = "listing" },
      },
    },
  }
end

local function attach(u, messages)
  u:receive({
    AttachAccepted = {
      session_id = "s-1",
      is_input_owner = true,
      transcript = messages,
    },
  })
end

-- The transcript rows of the group's children: from the first child's header
-- (the heading's own wrapped continuations, if any, come before it) to the
-- last child's last row.
local function child_rows(rows)
  local first, last
  for i, row in ipairs(rows) do
    if row:find("└ Read", 1, true) then first = first or i end
    if row:find("List", 1, true) then last = i end
  end
  assert.truthy(first and last, "the group's children are on screen")
  local out = {}
  for i = first, last do out[#out + 1] = rows[i] end
  return out
end

describe("the Explored group", function()
  it("gives every child the connector of the first child", function()
    local u = rb.test.ui({ size = { width = 60, height = 30 } })
    attach(u, group_messages())
    local rows = child_rows(u:text())
    local joined = table.concat(rows, "\n")
    for _, verb in ipairs({ "Read src/main%.rs", "Search needle · error", "List %*%.rs" }) do
      assert.matches(joined, "└ " .. verb)
    end
  end)

  it("keeps the gutter on wrapped children at a narrow width", function()
    local u = rb.test.ui({ size = { width = 24, height = 30 } })
    attach(u, group_messages())
    local rows = child_rows(u:text())
    local seen_wrapped = false
    for _, row in ipairs(rows) do
      -- One reserved cursor gutter, then either the connector or the matching
      -- indent: never flush left of the tree column, and the connector only
      -- on a child's first row.
      local guttered = row:match("^ └ ") or row:match("^   └ ") or row:match("^     ")
        or row:match("^       ") or row:match("^         ")
      assert.truthy(guttered, "row without the group gutter: [" .. row .. "]")
      if row:match("^     error$") then seen_wrapped = true end
      assert.falsy(row:match("^ └ error$"), "a wrapped continuation carries the connector")
    end
    assert.truthy(seen_wrapped, "a child wrapped at this width")
  end)
end)
