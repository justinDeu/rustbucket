-- The welcome screen on a terminal with no room for it. A terminal can start
-- at a few cells and get its real size later, and a panel that raised an
-- error once stays an error.

describe("the welcome screen", function()
  it("shows again once a terminal that was too narrow has grown", function()
    for _, width in ipairs({ 1, 2, 3, 4 }) do
      local u = rb.test.ui({ size = { width = width, height = 20 } })
      u:receive({ SessionOpened = {
        session_id = "s1",
        messages = {},
        permission_mode = "regular",
        usage_total = { input_tokens = 0, output_tokens = 0 },
        last_context_tokens = 0,
        session_cost = 0,
      } })
      u:text()
      u:resize(80, 24)
      local shown = table.concat(u:text(), "\n")
      assert.falsy(shown:find("renderer error", 1, true))
      assert.truthy(shown:find("Ask for a change", 1, true))
    end
  end)
end)
