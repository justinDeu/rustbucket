-- The skill in a session, and the worked examples of
-- skills/configure/SKILL.md that a session runs. Each block below is the
-- skill's text, byte for byte: a Rust test (`crates/rustbucket/src/bundle.rs`)
-- fails when they part.

local PROVIDERS = [==[
-- lua/config/providers.lua
rb.providers.register("anthropic", { auth = rb.auth.env("ANTHROPIC_API_KEY") })
rb.providers.add({
  name = "local",
  kind = "openai-compat",
  base_url = "http://127.0.0.1:8080/v1",
  default_model = "qwen3-coder",
  models = { "qwen3-coder" },
})
rb.opt.models = { provider = "local", default = "local/qwen3-coder" }
]==]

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

local function find(rows, name)
  for _, row in ipairs(rows) do
    if row.name == name then
      return row
    end
  end
end

describe("rustbucket:configure", function()
  it("is a skill of the component and a command with a short name", function()
    local s = rb.test.session()
    local skill = find(s:eval([[return rb.skills.list()]]), "rustbucket:configure")
    assert.truthy(skill, "listed")
    assert.equal(skill.owner, "plugin:rustbucket")
    assert.matches(skill.description, "^Change how Rustbucket looks or behaves")
    local command = find(s:eval([[return rb.commands.list()]]), "rustbucket:configure")
    assert.truthy(command, "a command")
    assert.equal(command.short, "configure")
  end)

  it("is named in the skills note the model gets", function()
    local s = rb.test.session()
    local turn = s:turn("hello", { { { text = "hi" } } })
    assert.matches(rb.json.encode(turn.notes), "rustbucket:configure: Change how Rustbucket")
  end)
end)

describe("the configure skill's session examples", function()
  it("register the providers with no diagnostics", function()
    local s = rb.test.session({ init = PROVIDERS })
    assert.same(s:diagnostics(), {})
    local spec = s:eval([[return rb.providers.get("local")]])
    assert.equal(spec.kind, "openai-compat")
    assert.equal(spec.base_url, "http://127.0.0.1:8080/v1")
  end)

  it("leave the UI calls to the UI and raise nothing here", function()
    local s = rb.test.session({ init = STATUSLINE .. KEYS })
    assert.same(s:diagnostics(), {})
  end)
end)
