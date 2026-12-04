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
    assert.truthy(row_of(wide, "The key travels with the checkout"),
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
