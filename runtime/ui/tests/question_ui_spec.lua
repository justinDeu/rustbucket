-- The question in front as a vm (`rb.ui.question.view`), the answer API a
-- Lua half calls, and the card that ships. The card itself is
-- `rb.ui.cards.question`, a surface: the kinds below its header are drawn
-- there, the `model` kind in `rb.ui.cards.ask` on the same surface
-- (its own specs are in `question_ask_ui_spec.lua`).

local function ask(u)
  u:receive({ Question = { question = {
    id = "q-4",
    session_id = "s-1",
    kind = "model",
    title = "The agent asks for input",
    body = "",
    options = {
      { id = "submit", label = "Submit", submits = true },
      { id = "decline", label = "Decline to answer" },
    },
    default = "decline",
    source = "researcher",
    items = {
      { header = "Auth", question = "Which login should the CLI use?", type = "select",
        options = { { label = "OAuth", recommended = true }, { label = "API key" } } },
      { header = "Extras", question = "Which parts should the PR carry?", type = "multi",
        options = { { label = "Tests" }, { label = "Docs" } } },
      { header = "Ship", question = "Release today?", type = "confirm" },
      { header = "Branch", question = "What should the branch be called?", type = "text",
        placeholder = "branch name" },
    },
  } } })
end

local function text(u) return table.concat(u:text(), "\n") end

describe("rb.ui.question", function()
  it("view returns the vm of the question in front, or nil", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    assert.equal(nil, u:eval("return rb.ui.question.view()"))
    ask(u)
    local vm = u:eval("return rb.ui.question.view()")
    assert.equal(1, vm.v)
    assert.equal("q-4", vm.id)
    assert.equal("model", vm.kind)
    assert.equal("The agent asks for input", vm.title)
    assert.equal("researcher", vm.source)
    assert.equal("decline", vm.default)
    assert.equal("submit", vm.options[1].id)
    assert.equal(true, vm.options[1].submits)
    assert.equal(false, vm.options[2].submits)
    assert.equal(0, #vm.fields)
    assert.equal(4, #vm.items)
    assert.equal("Auth", vm.items[1].header)
    assert.equal("select", vm.items[1].type)
    assert.equal("OAuth", vm.items[1].options[1].label)
    assert.equal(true, vm.items[1].options[1].recommended)
    assert.equal("text", vm.items[4].type)
    assert.equal("branch name", vm.items[4].placeholder)
    assert.equal(nil, vm.ui, "the card's own state belongs to whoever draws it")
  end)

  it("a Lua answer of every item kind reaches the wire", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    local ok = u:eval([[
      return rb.ui.question.answer("q-4", {
        choice = "submit",
        values = { answers = {
          { answer = "OAuth" },
          { answer = { "Tests", "Docs" } },
          { answer = true },
          { answer = "nd-ask" },
        } },
      })
    ]])
    assert.equal(true, ok)
    local sent = u:sent()
    assert.equal(1, #sent)
    assert.equal("q-4", sent[1].Answer.id)
    assert.equal("submit", sent[1].Answer.choice)
    assert.same({ "OAuth" }, { sent[1].Answer.values.answers[1].answer })
    assert.same({ "Tests", "Docs" }, sent[1].Answer.values.answers[2].answer)
    assert.equal(true, sent[1].Answer.values.answers[3].answer)
    assert.equal("nd-ask", sent[1].Answer.values.answers[4].answer)
  end)

  it("an answer a call cannot send is refused without sending", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    -- The answer call returns `nil, err`, so each half is read on its own.
    assert.equal(nil, u:eval([[
      local ok = rb.ui.question.answer("q-4", { choice = "nope" }); return ok
    ]]))
    assert.matches(u:eval([[
      local _, err = rb.ui.question.answer("q-4", { choice = "nope" }); return err
    ]]), "no option 'nope'")
    assert.equal(nil, u:eval([[
      local ok = rb.ui.question.answer("q-9", { choice = "submit" }); return ok
    ]]))
    assert.matches(u:eval([[
      local _, err = rb.ui.question.answer("q-9", { choice = "submit" }); return err
    ]]), "no question")
    assert.equal(0, #u:sent(), "nothing a call refused was sent")
  end)

  it("decline sends the question's default", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    assert.equal(true, u:eval([[ return rb.ui.question.decline("q-4") ]]))
    local sent = u:sent()
    assert.equal(1, #sent)
    assert.equal("decline", sent[1].Answer.choice)
    assert.equal(nil, sent[1].Answer.values)
  end)
end)

-- Each kind the Lua card ships, as the daemon sends it.
local function trust_question(u)
  u:receive({ Question = { question = {
    id = "q-1",
    session_id = "s-1",
    kind = "trust",
    title = "Trust the workspace /work/shop?",
    body = "This workspace has project code. It did not load:\n  .rustbucket/init.lua",
    options = {
      { id = "trust", label = "Trust and load it" },
      { id = "skip", label = "Not now" },
    },
    default = "skip",
  } } })
end

local function grant_question(u)
  u:receive({ Question = { question = {
    id = "q-2",
    session_id = "s-1",
    kind = "grant",
    title = "Give the plugin git the grant `process.run`?",
    body = "The plugin declared the grant in its spec.",
    options = {
      { id = "allow", label = "Allow it" },
      { id = "deny", label = "Deny" },
    },
    default = "deny",
    source = "git",
  } } })
end

local function plugin_question(u)
  u:receive({ Question = { question = {
    id = "q-3",
    session_id = "s-1",
    kind = "plugin",
    title = "The export plugin found three runs. Which should it open?",
    body = "",
    options = {
      { id = "newest", label = "The newest run" },
      { id = "pick", label = "Let me pick from a list" },
      { id = "stop", label = "Do not export" },
    },
    default = "newest",
    source = "export",
  } } })
end

-- A form of each field kind, with an option that submits the values.
local function form_question(u)
  u:receive({ Question = { question = {
    id = "q-5",
    session_id = "s-1",
    kind = "elicitation",
    title = "Which repository should the server open?",
    body = "The server `github` asks for the repository to watch.",
    options = {
      { id = "accept", label = "Submit", submits = true },
      { id = "decline", label = "Decline" },
    },
    default = "decline",
    source = "mcp:github",
    fields = {
      { name = "name", title = "Repository", type = "string", required = true },
      { name = "limit", title = "Limit", type = "integer" },
      { name = "private", title = "Private", type = "boolean" },
      { name = "team", title = "Team", type = "choice",
        values = { "core", "docs" }, labels = { "Core", "Docs" },
        default = "core" },
    },
  } } })
end

local function answered(u, choice)
  local sent = u:sent()
  assert.equal(1, #sent, "one answer went out")
  assert.equal(choice, sent[1].Answer.choice)
  return sent[1]
end

describe("the question card", function()
  it("draws the trust question and a digit answers it", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    trust_question(u)
    local screen = text(u)
    assert.matches(screen, "╭Trust")
    assert.matches(screen, "Trust the workspace /work/shop%?")
    assert.matches(screen, "This workspace has project code%.")
    assert.matches(screen, "  1%. Trust and load it")
    assert.matches(screen, "2%. Not now ★", "the default answer carries the star")
    assert.matches(screen, "Enter submits · Esc declines")
    u:press("1")
    answered(u, "trust")
    assert.matches(text(u), "Answer sent", "the footer says it went out")
  end)

  it("draws the grant question with who asks, and Esc declines", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    grant_question(u)
    local screen = text(u)
    assert.matches(screen, "╭Plugin grant")
    assert.matches(screen, "git", "who asks is on the card")
    assert.matches(screen, "1%. Allow it")
    u:press("<Esc>")
    assert.equal(nil, answered(u, "deny").Answer.values)
  end)

  it("draws a plugin question of more than two options and picks by digit", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    plugin_question(u)
    local screen = text(u)
    assert.matches(screen, "╭Question")
    assert.matches(screen, "3%. Do not export")
    u:press("3")
    answered(u, "stop")
  end)

  it("draws a form of every field kind and sends it filled", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    form_question(u)
    local screen = text(u)
    assert.matches(screen, "╭MCP server")
    assert.matches(screen, "mcp:github")
    assert.matches(screen, "Repository%*: ▏", "the focus starts on the form")
    assert.matches(screen, "☐", "the boolean starts off")
    assert.matches(screen, "< Core >", "the choice shows its default")
    for ch in ("shop"):gmatch(".") do u:press(ch) end
    u:press("<Tab>") -- limit
    for ch in ("30"):gmatch(".") do u:press(ch) end
    u:press("<Tab>") -- private
    u:press("<Space>") -- on
    u:press("<Tab>") -- team, already Core
    u:press("<Right>") -- Docs
    u:press("<Tab>") -- Submit
    u:press("<Enter>")
    local sent = answered(u, "accept")
    assert.same(
      { name = "shop", limit = 30, private = true, team = "docs" },
      sent.Answer.values)
  end)

  it("keeps a form whose fields are not right, naming each problem", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    form_question(u)
    u:press("<Tab>") u:press("<Tab>") u:press("<Tab>") u:press("<Tab>")
    u:press("<Enter>") -- Submit with the repository empty
    assert.equal(0, #u:sent())
    assert.matches(text(u), "Repository is required")
    assert.matches(text(u), "Repository%*: ▏", "the missing field takes the focus back")
    for ch in ("shop"):gmatch(".") do u:press(ch) end
    u:press("<Tab>") -- limit
    for ch in ("abc"):gmatch(".") do u:press(ch) end
    u:press("<Tab>") u:press("<Tab>") u:press("<Tab>") -- private, team, Submit
    u:press("<Enter>")
    assert.equal(0, #u:sent())
    assert.matches(text(u), "Limit takes a whole number")
    for _ = 1, 3 do u:press("<Backspace>") end
    for ch in ("25"):gmatch(".") do u:press(ch) end
    u:press("<Tab>") u:press("<Tab>") u:press("<Tab>")
    u:press("<Enter>")
    assert.same(
      { name = "shop", limit = 25, private = false, team = "core" },
      answered(u, "accept").Answer.values)
  end)

  it("declines a form through Esc with no values", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    form_question(u)
    u:press("<Esc>")
    assert.equal(nil, answered(u, "decline").Answer.values)
  end)
end)

describe("the question card as a surface", function()
  it("a question.render hook decorates the card through ctx.default", function()
    local u = rb.test.ui({
      size = { width = 90, height = 30 },
      files = {
        ["init.lua"] = [[
          rb.ui.hook.set("question.render", function(vm, ctx)
            local node = ctx.default()
            node.footer = "hooked(" .. node.footer .. ")"
            return node
          end, { key = "trust" })
        ]],
      },
    })
    trust_question(u)
    assert.matches(text(u), "hooked%(Enter submits · Esc declines%)")
    -- Another kind is not decorated: the hook narrows by kind.
    u:receive({ QuestionClosed = { id = "q-1", session_id = "s-1", choice = "skip" } })
    grant_question(u)
    assert.falsy(text(u):find("hooked%("))
  end)

  it("a question.option hook decorates one option row through ctx.default", function()
    local u = rb.test.ui({
      size = { width = 90, height = 30 },
      files = {
        ["init.lua"] = [[
          rb.ui.hook.set("question.option", function(vm, ctx)
            local node = ctx.default()
            if vm.id == "skip" then
              node.spans[#node.spans + 1] = { text = " ← the safe one" }
            end
            return node
          end)
        ]],
      },
    })
    trust_question(u)
    assert.matches(text(u), "2%. Not now ★ ← the safe one")
    assert.falsy(text(u):find("Trust and load it ←", 1, true))
  end)

  it("a hook that fails falls back to the card the module ships", function()
    local u = rb.test.ui({
      size = { width = 90, height = 30 },
      files = {
        ["init.lua"] = [[
          rb.ui.hook.set("question.render", function(vm, ctx)
            error("the hook broke")
          end)
        ]],
      },
    })
    trust_question(u)
    local screen = text(u)
    assert.matches(screen, "╭Trust")
    assert.matches(screen, "1%. Trust and load it")
    assert.matches(screen, "Enter submits · Esc declines")
    u:press("1")
    answered(u, "trust")
  end)

  it("a replacement takes the card over and the keys still answer", function()
    local u = rb.test.ui({
      size = { width = 90, height = 30 },
      files = {
        ["init.lua"] = [[
          rb.ui.replace("question", {
            show = function(vm, ctx)
              return {
                kind = "card",
                title = "asked:" .. vm.kind,
                children = {
                  { kind = "line", spans = { { text = vm.title } } },
                  { kind = "line", spans = { { text = "1. " .. vm.options[1].label } } },
                },
              }
            end,
          })
        ]],
      },
    })
    trust_question(u)
    local screen = text(u)
    assert.matches(screen, "asked:trust")
    assert.matches(screen, "Trust the workspace /work/shop%?")
    assert.matches(screen, "1%. Trust and load it")
    u:press("1")
    answered(u, "trust")
  end)

  it("a card that errors hands the keys to Rust's minimal card", function()
    local u = rb.test.ui({
      size = { width = 90, height = 30 },
      files = {
        ["init.lua"] = [[
          local card = require("rb.ui.cards.question")
          card.render = function(vm, ctx) error("the card broke") end
        ]],
      },
    })
    trust_question(u)
    local screen = text(u)
    assert.matches(screen, "Trust the workspace", "the minimal card still titles it")
    assert.matches(screen, "1-9 choose · Esc declines", "the minimal card's hints")
    assert.falsy(screen:find("Enter submits", 1, true), "the Lua card is out of the way")
    u:press("1")
    answered(u, "trust")
  end)

  it("tells a replacement what changed and when the question closed", function()
    local u = rb.test.ui({
      size = { width = 90, height = 30 },
      files = {
        ["init.lua"] = [[
          seen = {}
          rb.ui.replace("question", {
            show = function(vm) seen[#seen + 1] = "show:" .. vm.id end,
            update = function(vm) seen[#seen + 1] = "update:" .. vm.id end,
            hide = function(id) seen[#seen + 1] = "hide:" .. id end,
          })
        ]],
      },
    })
    trust_question(u)
    u:press("<Down>")
    u:receive({ QuestionClosed = { id = "q-1", session_id = "s-1", choice = "skip" } })
    -- The replacement's `show` is the first frame of every hook of the
    -- surface, so a frame reports the card (the question's id) and then each
    -- option row (the option's id); `update` comes from the key that moved
    -- the focus, and `hide` once, when the question closed.
    assert.same(
      {
        "show:q-1", "show:trust", "show:skip",
        "update:q-1",
        "show:q-1", "show:trust", "show:skip",
        "hide:q-1",
      },
      u:eval("return seen"))
  end)
end)
