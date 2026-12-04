-- The motion time budget. Wall-clock, so it is not in the default spec run
-- (`tests/`): the `a_motion_stays_under_a_millisecond` test in
-- crates/rustbucket/tests/e2e/plugin_specs.rs runs it with `--ignored`, on an
-- otherwise idle machine.

local function ui(opts)
  local spec = { size = { width = 100, height = 30 } }
  for key, value in pairs(opts or {}) do
    spec[key] = value
  end
  return rb.test.ui(spec)
end

describe("the timing check", function()
  it("keeps a motion over a 10k-character input under a millisecond", function()
    local u = ui()
    local per = u:eval([[
      local edit = require("vim.edit")
      local parts = {}
      for i = 1, 1000 do
        parts[i] = "word" .. i .. " "
      end
      local text = table.concat(parts)
      local cases = {
        function() return edit.run_motion(text, 0, "w", 50) end,
        function() return edit.run_motion(text, 0, "W", 50) end,
        function() return edit.run_motion(text, 0, "e", 50) end,
        function() return edit.run_motion(text, 0, "E", 50) end,
        function() return edit.run_motion(text, 0, "b", 50) end,
        function() return edit.run_motion(text, 0, "B", 50) end,
        function() return edit.run_motion(text, 0, "$", 1) end,
        function() return edit.run_motion(text, 0, "^", 1) end,
        function() return edit.m_vertical(text, 0, 30, 1, 0) end,
        function() return edit.m_find(text, 0, "x", 5, false, false) end,
        function() return edit.op_range(text, 0, "w", 10, "d") end,
      }
      local t0 = os.clock()
      for _ = 1, 20 do
        for _, case in ipairs(cases) do
          case()
        end
      end
      return (os.clock() - t0) / (20 * #cases)
    ]])
    assert.truthy(
      per and per < 0.001,
      string.format("a motion took %.3f ms over 10k characters", (per or 1) * 1000)
    )
  end)
end)
