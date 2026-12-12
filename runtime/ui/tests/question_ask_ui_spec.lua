-- The model's `ask` card (`rb.ui.cards.ask`): one tab per item plus a
-- review tab, the answer in the ask-core shape, a refusal that keeps the
-- card, and the surface contract around it — the render hook keyed
-- `model`, the option hook keyed by the item's type, a replacement, and
-- Rust's minimal card when the Lua one breaks.

-- The ask the specs share: four items, one of each type, a recommended
-- choice with a preview, and an option that submits. `over` replaces
-- top-level fields (a shorter `items`, another `title`).
local function ask(u, over)
  local question = {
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
        options = {
          { label = "OAuth", recommended = true, description = "Let the browser sign you in.",
            preview = "OAuth device flow.\n\nNo token kept on disk." },
          { label = "API key", description = "The key travels with the checkout." },
        } },
      { header = "Extras", question = "Which parts should the PR carry?", type = "multi",
        options = { { label = "Tests" }, { label = "Docs" } } },
      { header = "Ship", question = "Release today?", type = "confirm" },
      { header = "Branch", question = "What should the branch be called?", type = "text",
        placeholder = "branch name", multiline = true },
    },
  }
  for key, value in pairs(over or {}) do
    question[key] = value
  end
  u:receive({ Question = { question = question } })
end

local function text(u)
  return table.concat(u:text(), "\n")
end

-- The first row that holds `needle`, plain text.
local function row_of(u, needle)
  for _, row in ipairs(u:text()) do
    if row:find(needle, 1, true) then
      return row
    end
  end
  return nil
end

-- The place of the first row that holds `needle`, plain text.
local function index_of(rows, needle)
  for at, row in ipairs(rows) do
    if row:find(needle, 1, true) then
      return at
    end
  end
  return nil
end

local function typed(u, s)
  for ch in s:gmatch(".") do
    u:press(ch == " " and "<Space>" or ch)
  end
end

-- From the first tab to a submitted answer: OAuth, Tests, yes and a branch
-- name, the last Enter submitting the whole list.
local function answered_flow(u)
  u:press("<Enter>") -- Auth: OAuth
  u:press("<Space>") u:press("<Enter>") -- Extras: Tests
  u:press("y") u:press("<Enter>") -- Ship: yes, on to Branch
  typed(u, "nd-ask")
  u:press("<Enter>")
end

describe("the ask card", function()
  it("shows the ask, a tab per item, and Esc declines", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    local screen = text(u)
    assert.matches(screen, "╭Ask", "the card is titled Ask")
    assert.matches(screen, "The agent asks for input")
    assert.matches(screen, "researcher", "who asks is on the card")
    assert.matches(screen, "Auth · Extras · Ship · Branch · Review",
      "one tab per item, the review tab last")
    u:press("<Tab>") -- off the Auth tab: answered, so it takes the done mark
    assert.matches(text(u), "Auth ✓ · Extras · Ship · Branch · Review")
    u:press("<BackTab>") -- back to Auth for the rest of the test
    assert.matches(text(u), "Which login should the CLI use%?")
    assert.matches(screen, "Which login should the CLI use%?")
    assert.matches(screen, "› ◉ 1%. OAuth ★", "the recommended choice is in focus and marked")
    assert.matches(screen, "○ 2%. API key")
    assert.matches(screen, "Other…", "an item that takes one has an Other row")
    assert.matches(screen, "Enter submits · n Add a note · Esc declines")
    u:press("<Esc>")
    local sent = u:sent()
    assert.equal(1, #sent)
    assert.equal("q-4", sent[1].Answer.id)
    assert.equal("decline", sent[1].Answer.choice)
    assert.equal(nil, sent[1].Answer.values, "a decline carries no values")
  end)

  it("answers each item from the keys and submits one answers list", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    u:press("2") -- Auth: the API key
    u:press("<Tab>") -- Extras
    u:press("<Space>") -- Tests
    u:press("<Down>")
    u:press("<Space>") -- Docs
    u:press("<Tab>") -- Ship
    u:press("y")
    u:press("<Tab>") -- Branch
    typed(u, "nd-ask")
    u:press("<Enter>") -- the last item submits every answer
    local sent = u:sent()
    assert.equal(1, #sent)
    assert.equal("submit", sent[1].Answer.choice)
    assert.same({
      { answer = "API key" },
      { answer = { "Tests", "Docs" } },
      { answer = true },
      { answer = "nd-ask" },
    }, sent[1].Answer.values.answers)
    assert.matches(text(u), "Answer sent")
  end)

  it("keeps the card when Enter meets an item with no answer", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    u:press("<Tab>") u:press("<Tab>") u:press("<Tab>") u:press("<Tab>") -- Review
    local screen = text(u)
    assert.matches(screen, "Auth: OAuth", "the review shows every answer as it stands")
    assert.matches(screen, "Extras: —", "a dash while an item has no answer")
    assert.matches(screen, "Ship: —")
    assert.matches(screen, "Branch: —")
    u:press("<Enter>") -- the review submits, and Extras has nothing checked
    assert.equal(0, #u:sent())
    screen = text(u)
    assert.matches(screen, "Extras: check at least one")
    assert.matches(screen, "Which parts should the PR carry%?",
      "the item the submit stopped on takes the focus")
  end)

  it("a select answers by digit, by focus and by Enter", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    u:press("2")
    local screen = text(u)
    assert.matches(screen, "○ 1%. OAuth", "the recommended row lost the focus")
    assert.matches(screen, "› ◉ 2%. API key")
    assert.matches(screen, "The key travels with the checkout%.",
      "the focused option's description previews below the list")
    u:press("<Up>") -- back to OAuth: the answer follows the focus
    assert.matches(text(u), "› ◉ 1%. OAuth")
    u:press("<Enter>") -- accept OAuth and move on
    assert.matches(text(u), "Which parts should the PR carry%?")
  end)

  it("a multi needs one checked, and Space toggles", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    u:press("<Tab>") -- Extras, nothing checked
    u:press("<Enter>")
    assert.equal(0, #u:sent())
    assert.matches(text(u), "Extras: check at least one")
    u:press("<Space>") -- Tests
    local screen = text(u)
    assert.matches(screen, "› ☑ 1%. Tests")
    assert.falsy(screen:find("Extras: check at least one", 1, true),
      "the reason clears on the next key")
    u:press("<Enter>") -- accept and move on
    assert.matches(text(u), "Release today%?")
  end)

  it("a confirm answers y and n, and a stray Enter keeps the card", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    u:press("<Tab>") u:press("<Tab>") -- Ship
    assert.matches(text(u), "y ━○ yes   n ━○ no", "both sides start off")
    u:press("<Enter>") -- nothing set
    assert.equal(0, #u:sent())
    assert.matches(text(u), "Ship: answer y or n")
    u:press("n")
    assert.matches(text(u), "n ●━ no")
    assert.falsy(text(u):find("Ship: answer y or n", 1, true))
    u:press("<Space>") -- flips to yes
    assert.matches(text(u), "y ●━ yes")
    u:press("<Enter>") -- accept and move on
    assert.matches(text(u), "branch name", "the next item's placeholder shows")
  end)

  it("a text item keeps what Esc leaves, and a character takes it back", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    u:press("<Tab>") u:press("<Tab>") u:press("<Tab>") -- Branch, the input holds the keys
    typed(u, "nd/ui-q3")
    assert.matches(text(u), "nd/ui%-q3▏")
    u:press("<Esc>") -- leaves the input only
    assert.equal(0, #u:sent(), "Esc in the input declines nothing")
    local screen = text(u)
    assert.falsy(screen:find("▏", 1, true), "the cursor is gone")
    assert.matches(screen, "nd/ui%-q3", "the text stays")
    u:press("x") -- a character takes the input back
    assert.matches(text(u), "nd/ui%-q3x▏")
    u:press("<Esc>") -- out of the input now
    u:press("<Esc>") -- the card declines
    assert.equal(1, #u:sent())
    assert.equal("decline", u:sent()[1].Answer.choice)
  end)

  it("a multiline text item takes Shift-Enter as a new line", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    u:press("<Enter>") -- Auth: OAuth
    u:press("<Space>") u:press("<Enter>") -- Extras: Tests
    u:press("y") u:press("<Enter>") -- Ship: yes, on to Branch
    typed(u, "nd/ask")
    u:press("<S-Enter>")
    typed(u, "card")
    local screen = text(u)
    assert.matches(screen, "nd/ask")
    assert.matches(screen, "card▏", "the cursor sits on the new line")
    u:press("<Enter>")
    local sent = u:sent()
    assert.equal(1, #sent)
    assert.equal("nd/ask\ncard", sent[1].Answer.values.answers[4].answer)
  end)

  it("the Other row answers with its own text, on a select and a multi", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    u:press("<Down>") u:press("<Down>") -- the Other row of Auth
    assert.matches(text(u), "› ◉ Other…")
    u:press("<Enter>") -- opens the input, no text yet
    assert.matches(text(u), "Other…: ▏")
    typed(u, "Token auth")
    assert.matches(text(u), "Other…: Token auth▏")
    u:press("<Enter>") -- commits and answers the item
    assert.matches(text(u), "Which parts should the PR carry%?")
    -- The same on the multi, where the Other row is a checked row.
    u:press("<Down>") u:press("<Down>") -- the Other row of Extras
    u:press("<Space>") -- checks it and opens the input
    typed(u, "Bench notes")
    u:press("<Enter>")
    assert.matches(text(u), "☑ Other…: Bench notes")
    u:press("<Up>") u:press("<Up>") -- back to the Tests row
    u:press("<Space>") -- Tests too
    u:press("<Enter>") -- accept Extras, and finish the ask
    u:press("y") u:press("<Enter>")
    typed(u, "nd-ask")
    u:press("<Enter>")
    local answers = u:sent()[1].Answer.values.answers
    assert.same({ answer = "Other", other = "Token auth" }, answers[1])
    assert.same({ answer = { "Tests", "Other" }, other = "Bench notes" }, answers[2])
  end)

  it("the Other row without its text is not an answer", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    u:press("<Down>") u:press("<Down>") -- Auth's Other row
    u:press("<Enter>") -- opens the input
    u:press("<Enter>") -- commits it empty: back to the list, still no answer
    assert.equal(0, #u:sent())
    u:press("<Tab>") u:press("<Tab>") u:press("<Tab>") u:press("<Tab>") -- Review
    u:press("<Enter>") -- the submit names what is missing
    assert.matches(text(u), "Auth: the Other choice needs its text")
  end)

  it("a note rides on any answer", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    u:press("n") -- the note of Auth
    assert.matches(text(u), "Add a note: ▏")
    typed(u, "least privilege")
    assert.matches(text(u), "Add a note: least privilege▏")
    u:press("<Enter>") -- closes the note, keeps the text
    assert.matches(text(u), "Add a note: least privilege")
    u:press("<Enter>") -- accept OAuth and move on
    u:press("<Space>") u:press("<Enter>") -- Extras: Tests
    u:press("y") u:press("<Enter>") -- Ship: yes, on to Branch
    typed(u, "nd-ask")
    u:press("<Enter>")
    local answers = u:sent()[1].Answer.values.answers
    assert.same({ answer = "OAuth", note = "least privilege" }, answers[1])
  end)

  it("the recommended option is marked and stands in focus", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    assert.matches(text(u), "› ◉ 1%. OAuth ★")
    -- The review tab takes it as Auth's answer without a key touched.
    u:press("<Tab>") u:press("<Tab>") u:press("<Tab>") u:press("<Tab>")
    assert.matches(text(u), "Auth: OAuth")
  end)

  it("a preview draws beside the list on a wide screen, below on a narrow one", function()
    local wide = rb.test.ui({ size = { width = 100, height = 30 } })
    ask(wide)
    local row = row_of(wide, "Which login should the CLI use")
    assert.truthy(row and row:find("OAuth device flow", 1, true),
      "the preview's first row is the question's row")
    wide:press("<Down>") -- the API key has a description, no preview
    assert.truthy(row_of(wide, "The key travels"),
      "a description without a preview previews as one")
    local narrow = rb.test.ui({ size = { width = 80, height = 40 } })
    ask(narrow)
    local rows = narrow:text()
    local question_at = index_of(rows, "Which login should the CLI use")
    local preview_at = index_of(rows, "OAuth device flow")
    assert.truthy(question_at and preview_at and preview_at > question_at,
      "the preview draws below the list")
  end)

  it("a preview is capped at max_rows and scrolls", function()
    local lines = {}
    for at = 1, 30 do
      lines[#lines + 1] = string.format("line %02d", at)
    end
    local u = rb.test.ui({ size = { width = 110, height = 40 } })
    ask(u, { items = {
      { header = "Auth", question = "Which login should the CLI use?", type = "select",
        options = {
          { label = "OAuth", recommended = true,
            preview = table.concat(lines, "\n\n") },
          { label = "API key" },
        } },
    } })
    assert.matches(text(u), "PgUp/PgDn 20/59", "capped at 20 of the 59 rows")
    u:press("<PageDown>")
    local screen = text(u)
    assert.matches(screen, "PgUp/PgDn 25/59")
    assert.falsy(screen:find("line 01", 1, true), "the top scrolled away")
    assert.truthy(screen:find("line 13", 1, true))
  end)

  it("the review tab shows every answer and submits", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    u:press("<Enter>") -- Auth: OAuth
    u:press("<Space>") u:press("<Enter>") -- Extras: Tests
    u:press("y") u:press("<Enter>") -- Ship: yes, on to Branch
    typed(u, "nd-ask")
    u:press("<Tab>") -- Review, without submitting from Branch
    local screen = text(u)
    assert.matches(screen, "Auth: OAuth")
    assert.matches(screen, "Extras: Tests")
    assert.matches(screen, "Ship: yes")
    assert.matches(screen, "Branch: nd%-ask")
    u:press("<Enter>")
    local sent = u:sent()
    assert.equal(1, #sent)
    assert.equal("submit", sent[1].Answer.choice)
    assert.equal(4, #sent[1].Answer.values.answers)
  end)

  it("an ask of one item has no review tab and submits from the item", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u, { items = {
      { header = "Solo", question = "One thing only?", type = "confirm" },
    } })
    local screen = text(u)
    assert.falsy(screen:find("Review", 1, true))
    assert.matches(screen, "Solo")
    u:press("y")
    u:press("<Enter>") -- the only item submits at once
    local sent = u:sent()
    assert.equal(1, #sent)
    assert.same({ { answer = true } }, sent[1].Answer.values.answers)
  end)

  it("a refused answer keeps the card on the item it named", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    answered_flow(u)
    assert.equal(1, #u:sent())
    u:receive({ Error = { message = "answer 1 (Extras): the daemon changed the choices" } })
    local screen = text(u)
    assert.matches(screen, "answer 1 %(Extras%): the daemon changed the choices")
    assert.matches(screen, "Which parts should the PR carry%?",
      "the item the refusal named is in focus")
    u:press("<Enter>") -- Extras still has Tests checked: the card takes keys
    assert.equal(1, #u:sent(), "still one answer out, the card is up")
    assert.matches(text(u), "Release today%?")
  end)

  it("tabs.show_done turns the done marks off", function()
    local u = rb.test.ui({
      size = { width = 90, height = 30 },
      files = {
        ["init.lua"] = [[
          rb.opt.ui.question = { tabs = { show_done = false } }
        ]],
      },
    })
    ask(u)
    u:press("<Enter>") -- Auth answered, on to Extras
    local bar = row_of(u, "Extras")
    assert.truthy(bar, "the tab bar row")
    assert.truthy(bar:find("Auth", 1, true) and not bar:find("✓", 1, true),
      "the answered tab carries no mark: " .. tostring(bar))
  end)
end)

describe("the ask card as a surface", function()
  it("every option the card reads changes the draw", function()
    -- The glyphs, the words and the border.
    local styled = rb.test.ui({
      size = { width = 90, height = 30 },
      files = {
        ["init.lua"] = [[
          rb.opt.ui.question = {
            border = "double",
            glyphs = { radio_on = "(x)", radio_off = "( )", check_on = "[x]",
                       check_off = "[ ]", switch_on = "ON", switch_off = "off",
                       recommended = "(recommended)" },
            text = { other = "Something else", note = "Why?",
                     decline = "Esc skips", submit = "Enter sends" },
          }
        ]],
      },
    })
    ask(styled)
    local screen = text(styled)
    assert.matches(screen, "╔Ask", "the border option")
    assert.matches(screen, "› %(x%) 1%. OAuth %(recommended%)")
    assert.matches(screen, "%( %) 2%. API key")
    assert.matches(screen, "Something else", "the Other row's word")
    assert.matches(screen, "Enter sends · n Why%? · Esc skips")
    styled:press("<Tab>")
    assert.matches(text(styled), "› %[ %] 1%. Tests", "the checkbox glyphs")
    styled:press("<Space>")
    assert.matches(text(styled), "› %[x%] 1%. Tests")
    styled:press("<Tab>")
    assert.matches(text(styled), "y off yes", "the switch glyphs, off")
    styled:press("y")
    assert.matches(text(styled), "y ON yes", "the switch glyphs, on")
    -- The width the card draws at.
    local narrow = rb.test.ui({
      size = { width = 90, height = 30 },
      files = {
        ["init.lua"] = [[
          rb.opt.ui.question = { width = { min = 50, max = 60 } }
        ]],
      },
    })
    ask(narrow)
    local border_row = row_of(narrow, "╭Ask")
    assert.truthy(border_row, "the card's border row")
    assert.equal(60, utf8.len(border_row:match("╭.*$")),
      "the border row is the card's width, whatever it floats over")
    -- The preview's place: forced below on a wide screen, or raised past it.
    local below = rb.test.ui({
      size = { width = 110, height = 40 },
      files = {
        ["init.lua"] = [[
          rb.opt.ui.question = { preview = { side = "below" } }
        ]],
      },
    })
    ask(below)
    local rows = below:text()
    assert.truthy(
      (index_of(rows, "Which login should the CLI use") or 99)
        < (index_of(rows, "OAuth device flow") or -1),
      "side = below keeps the preview under the list")
    local far = rb.test.ui({
      size = { width = 110, height = 40 },
      files = {
        ["init.lua"] = [[
          rb.opt.ui.question = { preview = { min_width = 200 } }
        ]],
      },
    })
    ask(far)
    rows = far:text()
    assert.truthy(
      (index_of(rows, "Which login should the CLI use") or 99)
        < (index_of(rows, "OAuth device flow") or -1),
      "a min_width past the screen keeps the preview under the list")
  end)

  it("a question.render hook keyed model decorates the card through ctx.default", function()
    local u = rb.test.ui({
      size = { width = 90, height = 30 },
      files = {
        ["init.lua"] = [[
          rb.ui.hook.set("question.render", function(vm, ctx)
            local node = ctx.default()
            node.footer = "hooked(" .. node.footer .. ")"
            return node
          end, { key = "model" })
        ]],
      },
    })
    ask(u)
    assert.matches(text(u), "hooked%(Enter submits · n Add a note · Esc declines%)")
    -- Another kind's key does not decorate the ask: the hook narrows by kind.
    local other = rb.test.ui({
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
    ask(other)
    assert.falsy(text(other):find("hooked%("))
  end)

  it("a question.option hook keyed by the item's type restyles one row", function()
    local u = rb.test.ui({
      size = { width = 90, height = 30 },
      files = {
        ["init.lua"] = [[
          seen = {}
          rb.ui.hook.set("question.option", function(vm, ctx)
            seen[#seen + 1] = {
              item = vm.item, number = vm.number, label = vm.label,
              selected = vm.selected, other = vm.other, text = vm.text,
              kind = vm.kind, type = vm.type, recommended = vm.recommended,
            }
            local node = ctx.default()
            if vm.number == 2 then
              node.spans[#node.spans + 1] = { text = " ← the safe one" }
            end
            return node
          end, { key = "select" })
        ]],
      },
    })
    ask(u)
    local screen = text(u)
    assert.matches(screen, "2%. API key ← the safe one")
    assert.falsy(screen:find("OAuth ←", 1, true))
    assert.falsy(screen:find("Other… ←", 1, true))
    -- The vm the hook sees: ask options have no ids, so it says which item
    -- and which row it is.
    assert.same({
      { item = 1, number = 1, label = "OAuth", selected = true, other = nil,
        text = nil, kind = "model", type = "select", recommended = true },
      { item = 1, number = 2, label = "API key", selected = false, other = nil,
        text = nil, kind = "model", type = "select", recommended = false },
      { item = 1, number = 3, label = "Other…", selected = false, other = true,
        text = "", kind = "model", type = "select" },
    }, u:eval("return seen"))
    -- The multi's rows are another key, left to the card the module ships.
    u:press("<Tab>")
    assert.falsy(text(u):find("Tests ←", 1, true))
  end)

  it("a hook that fails falls back to the card the module ships", function()
    local u = rb.test.ui({
      size = { width = 90, height = 30 },
      files = {
        ["init.lua"] = [[
          rb.ui.hook.set("question.render", function(vm, ctx)
            error("the hook broke")
          end, { key = "model" })
        ]],
      },
    })
    ask(u)
    local screen = text(u)
    assert.matches(screen, "╭Ask")
    assert.matches(screen, "1%. OAuth")
    assert.matches(screen, "Enter submits · n Add a note · Esc declines")
  end)

  it("a replacement takes the model card over and the keys still answer", function()
    local u = rb.test.ui({
      size = { width = 90, height = 30 },
      files = {
        ["init.lua"] = [[
          rb.ui.replace("question", {
            show = function(vm, ctx)
              if vm.title == nil then
                return nil
              end
              return {
                kind = "card", title = "asked:" .. vm.kind,
                children = {
                  { kind = "line", spans = { { text = vm.title } } },
                  { kind = "line", spans = { { text = "tab " .. vm.ui.tab } } },
                },
              }
            end,
            update = function(vm)
              if vm.title == nil then
                return nil
              end
              return {
                kind = "card", title = "asked:" .. vm.kind,
                children = {
                  { kind = "line", spans = { { text = vm.title } } },
                  { kind = "line", spans = { { text = "tab " .. vm.ui.tab } } },
                },
              }
            end,
          })
        ]],
      },
    })
    ask(u)
    local screen = text(u)
    assert.matches(screen, "asked:model")
    assert.matches(screen, "The agent asks for input")
    assert.matches(screen, "tab 1")
    u:press("<Tab>")
    assert.matches(text(u), "tab 2", "the replacement hears the update")
    u:press("<Esc>")
    local sent = u:sent()
    assert.equal(1, #sent)
    assert.equal("decline", sent[1].Answer.choice, "the keys still answer under a replacement")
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
    ask(u)
    local screen = text(u)
    assert.matches(screen, "Auth: Which login should the CLI use%?",
      "the minimal card says what the ask wants first")
    assert.truthy(screen:find("1-9 choose · Esc declines", 1, true),
      "the minimal card's hints")
    assert.falsy(screen:find("Enter submits", 1, true), "the Lua card is out of the way")
    u:press("<Esc>")
    local sent = u:sent()
    assert.equal(1, #sent)
    assert.equal("decline", sent[1].Answer.choice, "the minimal card's Esc declines")
  end)
end)

-- The card's box on the screen: the rows of its top and bottom border and
-- its width in cells, nil when it does not draw.
local function card_box(u)
  local rows = u:text()
  local top = index_of(rows, "╭Ask")
  if top == nil then
    return nil
  end
  local bottom
  for at = top + 1, #rows do
    if rows[at]:find("╰", 1, true) then
      bottom = at
      break
    end
  end
  return {
    top = top,
    bottom = bottom,
    height = bottom and (bottom - top + 1),
    width = utf8.len(rows[top]:match("╭.*$")),
  }
end

-- The rows inside the card's box, border columns and padding cut off.
local function card_rows(u)
  local box = card_box(u)
  local out = {}
  for at = box.top + 1, box.bottom - 1 do
    out[#out + 1] = u:text()[at]
  end
  return out
end

-- The keys from the first tab to the Branch tab's input, which holds them.
local function to_branch(u)
  u:press("<Enter>") -- Auth: OAuth
  u:press("<Space>") u:press("<Enter>") -- Extras: Tests
  u:press("y") u:press("<Enter>") -- Ship: yes, on to Branch
end

local LONG = "the branch should carry the ticket number first, then a short dash "
  .. "separated summary of the change, and never more than sixty characters"

describe("the ask card's size", function()
  it("draws most of a 120x40 terminal's width and a third of its height", function()
    local u = rb.test.ui({ size = { width = 120, height = 40 } })
    ask(u)
    local box = card_box(u)
    assert.equal(108, box.width, "90 percent of the width, under the 110 cap")
    assert.truthy(box.height >= 20, "at least half the height, got " .. box.height)
    assert.truthy(box.height <= 40)
  end)

  it("stops at the readable width on a wide terminal", function()
    local u = rb.test.ui({ size = { width = 200, height = 50 } })
    ask(u)
    assert.equal(110, card_box(u).width)
  end)

  it("pads the content off the border and spaces its parts", function()
    local u = rb.test.ui({ size = { width = 120, height = 40 } })
    ask(u)
    local rows = u:text()
    local box = card_box(u)
    assert.matches(rows[box.top + 1], "^%s*│%s+│$", "a blank row under the top border")
    assert.matches(row_of(u, "The agent asks for input"), "│  The agent",
      "two columns between the border and the text")
    local question_at = index_of(rows, "Which login should the CLI use")
    local first_option = index_of(rows, "› ◉ 1. OAuth")
    assert.equal(2, first_option - question_at, "a blank row between question and options")
    local note_at = index_of(rows, "n Add a note")
    local last_option = index_of(rows, "○ Other…")
    assert.equal(2, note_at - last_option, "and between the options and the note")
  end)

  it("fits a 60x20 terminal whole", function()
    local u = rb.test.ui({ size = { width = 60, height = 20 } })
    ask(u)
    local box = card_box(u)
    assert.truthy(box.bottom, "the bottom border draws")
    assert.truthy(box.width <= 58 and box.width >= 50, "width " .. box.width)
    assert.truthy(box.height <= 20)
    assert.truthy(box.height >= 12, "the floor of 12 rows, got " .. box.height)
    assert.matches(text(u), "Esc declines", "the footer is on screen")
    assert.matches(text(u), "Which login should the CLI use%?")
  end)

  it("takes its size, padding and spacing from the options", function()
    local u = rb.test.ui({
      size = { width = 120, height = 40 },
      files = {
        ["init.lua"] = [[
          rb.opt.ui.question = {
            width = { min = 20, max = 70, ratio = 50 },
            height = { min = 1, ratio = 0 },
            padding = { x = 0, y = 0 },
            spacing = 0,
          }
        ]],
      },
    })
    ask(u)
    local rows = u:text()
    local box = card_box(u)
    assert.equal(60, box.width, "half the width")
    assert.truthy(box.height < 14, "no floor, no padding, no spacing: got " .. box.height)
    assert.matches(row_of(u, "The agent asks for input"), "│The agent", "no padding")
    local question_at = index_of(rows, "Which login should the CLI use")
    assert.equal(1, index_of(rows, "› ◉ 1. OAuth") - question_at, "no blank row")
  end)
end)

describe("the ask card's inputs wrap", function()
  it("wraps a long text answer inside the box with the cursor in view", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    to_branch(u)
    typed(u, LONG)
    local box = card_box(u)
    local joined = {}
    local cursor_row
    for _, row in ipairs(card_rows(u)) do
      local inner = row:match("│  │ (.-) +│  │$")
      if inner and inner ~= "" then
        joined[#joined + 1] = inner
        if inner:find("▏", 1, true) then
          cursor_row = inner
        end
      end
    end
    assert.truthy(#joined >= 2, "the answer spreads over rows, got " .. #joined)
    assert.truthy(cursor_row, "the cursor is on a row inside the box")
    assert.equal(joined[#joined], cursor_row, "on the last one")
    assert.equal(LONG .. "▏", table.concat(joined, " "),
      "every typed character shows, in order")
    for _, row in ipairs(u:text()) do
      if row:find("▏", 1, true) then
        assert.truthy(utf8.len(row) <= 90)
      end
    end
    assert.truthy(box.bottom)
    u:press("<Enter>")
    assert.equal(LONG, u:sent()[1].Answer.values.answers[4].answer, "the answer is whole")
  end)

  it("starts the box at its minimum and grows it with the text", function()
    local u = rb.test.ui({ size = { width = 90, height = 40 } })
    ask(u)
    to_branch(u)
    local function box_rows()
      local n = 0
      local inside = false
      for _, row in ipairs(u:text()) do
        if row:find("│  ╭", 1, true) then
          inside = true
        elseif row:find("│  ╰", 1, true) then
          inside = false
        elseif inside then
          n = n + 1
        end
      end
      return n
    end
    assert.equal(3, box_rows(), "three rows to start with")
    typed(u, LONG)
    local grown = box_rows()
    assert.truthy(grown >= 3)
    for _ = 1, 3 do
      u:press("<S-Enter>")
      typed(u, "more")
    end
    assert.truthy(box_rows() > grown, "more lines, a taller box")
  end)

  it("scrolls to the cursor past the cap", function()
    local u = rb.test.ui({
      size = { width = 90, height = 30 },
      files = { ["init.lua"] = [[ rb.opt.ui.question = { input = { max_rows = 2 } } ]] },
    })
    ask(u)
    to_branch(u)
    typed(u, "first " .. LONG .. " last")
    local screen = text(u)
    assert.matches(screen, "last▏", "the cursor and the end of the text show")
    assert.falsy(screen:find("first", 1, true), "the start has scrolled off")
    local shown = 0
    for _, row in ipairs(u:text()) do
      if row:find("│  │ ", 1, true) then
        shown = shown + 1
      end
    end
    assert.equal(2, shown, "two rows, the cap")
    u:press("<Enter>")
    assert.equal("first " .. LONG .. " last", u:sent()[1].Answer.values.answers[4].answer)
  end)

  it("breaks a word wider than the box", function()
    local u = rb.test.ui({ size = { width = 60, height = 30 } })
    ask(u)
    to_branch(u)
    local word = string.rep("x", 100)
    typed(u, word)
    assert.matches(text(u), "x▏")
    local count = 0
    for _, row in ipairs(card_rows(u)) do
      local inner = row:match("│  │ (.-) +│  │$")
      if inner then
        count = count + select(2, inner:gsub("x", ""))
      end
    end
    assert.equal(100, count, "every x shows, in rows that stay inside the box")
  end)

  it("wraps the Other row's text under its label", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    u:press("<Down>") u:press("<Down>") u:press("<Enter>") -- the Other input
    typed(u, LONG)
    local rows = card_rows(u)
    local first = index_of(rows, "◉ Other…: the branch")
    assert.truthy(first, "the label leads the first row")
    local last = index_of(rows, "▏")
    assert.truthy(last and last > first, "the text runs on to a later row, the cursor on it")
    assert.matches(rows[last], "│%s+%S.*▏%s+│$", "the later rows hang under the label")
    u:press("<Enter>") -- accept: Auth answered with the Other text
    u:press("<Space>") u:press("<Enter>")
    u:press("y") u:press("<Enter>")
    typed(u, "b")
    u:press("<Enter>")
    assert.equal(LONG, u:sent()[1].Answer.values.answers[1].other)
  end)

  it("wraps a note", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    u:press("n")
    typed(u, LONG)
    local rows = card_rows(u)
    local first = index_of(rows, "Add a note: the branch")
    assert.truthy(first)
    local last = index_of(rows, "▏")
    assert.truthy(last and last > first, "the note runs on to a later row")
  end)

  it("wraps a long answer on the review tab", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    ask(u)
    to_branch(u)
    typed(u, LONG)
    u:press("<Tab>") -- the Review tab
    local joined = {}
    for _, row in ipairs(card_rows(u)) do
      local part = row:match("Branch: (.-) +│$") or (#joined > 0 and row:match("│%s+(%S.-) +│$"))
      if part and #joined >= 0 and not row:find("Enter submits", 1, true) then
        joined[#joined + 1] = part
      end
    end
    assert.truthy(#joined >= 2, "the answer takes several rows, got " .. #joined)
    assert.equal(LONG, table.concat(joined, " "))
  end)

  it("wraps a long option label under itself, the star on its last row", function()
    local u = rb.test.ui({ size = { width = 72, height = 30 } })
    local label = "A SQLite database in the data directory, shared by every worktree of the repository"
    ask(u, { items = {
      { header = "Storage", question = "Where?", type = "select",
        options = {
          { label = label, recommended = true },
          { label = "Plain files" },
        } },
    } })
    local rows = card_rows(u)
    local first = index_of(rows, "› ◉ 1. A SQLite database")
    assert.truthy(first)
    local joined = {}
    for at = first, first + 3 do
      local part = rows[at]:match("^%s*│%s*(.-)%s*│$"):gsub("^› ◉ 1%. ", "")
      joined[#joined + 1] = part
    end
    local flat = table.concat(joined, " ")
    assert.matches(flat, "shared by every worktree of the repository ★",
      "every word of the label shows, the star after the last")
    assert.matches(rows[first + 1], "│%s%s%s%s%s%s%s%s%s%S", "the next row hangs under the label")
    assert.truthy(index_of(rows, "2. Plain files"))
  end)
end)
