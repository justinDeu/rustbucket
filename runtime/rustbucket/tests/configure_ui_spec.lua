-- The worked examples of skills/configure/SKILL.md, run as the user's
-- config in the UI the user runs. Each block below is the skill's text,
-- byte for byte: a Rust test (`crates/rustbucket/src/bundle.rs`) fails when
-- they part.

local STATUSLINE = [==[
-- lua/config/statusline.lua
rb.opt.ui.statusline = {
  segments = { cost = { prefix = "spent " }, cwd = { hide = true } },
}
if rb.vm.kind == "ui" then
  rb.ui.hook.set("statusline.segment", function(state, ctx)
    local node = ctx.default()
    if not node then return nil end
    node.text = node.text:gsub("^[^/]+/", "") -- drop the provider: "glm-4.7"
    return node
  end, { key = "model" })
end
]==]

local KEYS = [==[
-- lua/config/keys.lua
if rb.vm.kind == "ui" then
  rb.ui.keymap.set("insert", "<C-b>", "toggle_panel.sidebar", { desc = "Toggle the side column" })
  rb.ui.keymap.set("normal", "gh", "/health", { desc = "Open the health report" })
  rb.ui.keymap.unset("insert", "<C-g>")
end
]==]

local function ui()
  return rb.test.ui({
    size = { width = 200, height = 24 },
    files = {
      ["init.lua"] = 'require("config.statusline")\nrequire("config.keys")\n',
      ["lua/config/statusline.lua"] = STATUSLINE,
      ["lua/config/keys.lua"] = KEYS,
    },
  })
end

describe("the configure skill's UI examples", function()
  it("load with no diagnostics", function()
    local u = ui()
    assert.same(u:diagnostics(), {})
  end)

  it("format the status line: a prefix, a hidden segment and a hook", function()
    local u = ui()
    local line = u:statusline({
      ui = { mode = "insert" },
      working_dir = "/home/me/work/the-project",
      model = { current = "zai-coding/glm-4.7" },
      status = { session_cost = 0.84 },
      permission = { current_mode = "regular" },
    })
    assert.matches(line, "spent %$0%.84")
    assert.matches(line, "glm%-4%.7")
    assert.falsy(line:find("zai-coding/", 1, true), line)
    assert.falsy(line:find("the-project", 1, true), line)
  end)

  it("bind and leave keys as the user's", function()
    local u = ui()
    local mine = {}
    for _, slot in ipairs(u:eval([[return rb.ui.keymap.list()]])) do
      if slot.owner == "user" then
        mine[#mine + 1] = slot.mode .. " " .. tostring(slot.action)
      end
    end
    table.sort(mine)
    assert.same(mine, { "insert nil", "insert toggle_panel.sidebar", "normal /health" })
  end)
end)
