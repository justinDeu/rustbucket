describe("idle recap panel", function()
  it("reserves no space until a recap arrives and wraps to at most two rows", function()
    local u = rb.test.ui({ size = { width = 72, height = 26 } })
    local rows = u:eval([[
      local recap = require("rb.ui.panels.recap")
      local function measure(text, width)
        local n, draw = recap.prepare({ area = { width = width }, state = { recap = text } })
        local view = draw()
        assert(n == #view.children)
        return n
      end
      return {
        measure(nil, 72), measure("Updated the parser.", 72),
        measure(string.rep("Checked syntax. ", 30), 72), measure("Hidden.", 12),
      }
    ]])
    assert.same({ 0, 1, 2, 0 }, rows)
  end)
end)
