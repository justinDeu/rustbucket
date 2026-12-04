-- The bidirectional controls in text the cards did not write: every row a
-- card ships shows them as code points (`rb.ui.visible`), so a name the
-- model or a plugin hands the card cannot read as another one on screen.
-- The spans of the question card are one point of application (`span` in
-- cards/question.lua, `kit.span` in cards/ask/kit.lua), and no screen row
-- holds the raw control.

local RLE = "\u{202E}"
local LRI = "\u{2066}"

local function screen(u)
  return table.concat(u:text(), "\n")
end

-- Whether any row of the screen holds a raw bidirectional control.
local function leaks(u)
  for _, row in ipairs(u:text()) do
    if row:find(RLE, 1, true) or row:find(LRI, 1, true) then
      return true
    end
  end
  return false
end

-- One character per press, so a multi-byte control is one key.
local function typed(u, s)
  for _, code in utf8.codes(s) do
    local ch = utf8.char(code)
    u:press(ch == " " and "<Space>" or ch)
  end
end

-- A form whose field titles, choice labels, option label and title carry
-- the controls, as a plugin or an MCP server may hand them over.
local function form_question(u)
  u:receive({ Question = { question = {
    id = "q-9",
    session_id = "s-1",
    kind = "elicitation",
    title = "Which repo" .. RLE .. " should the server open?",
    body = "",
    options = {
      { id = "accept", label = "Su" .. RLE .. "bmit", submits = true },
      { id = "decline", label = "Decline" },
    },
    default = "decline",
    source = "mcp:github",
    fields = {
      { name = "name", title = "na" .. RLE .. "me", type = "string", required = true },
      { name = "team", title = "Team", type = "choice",
        values = { "core", "docs" }, labels = { "Core", "Do" .. LRI .. "cs" },
        default = "docs" },
    },
  } } })
end

describe("the question card's text", function()
  it("shows the controls of a form's own words as code points", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    form_question(u)
    local text = screen(u)
    assert.matches(text, "Which repo‹U%+202E› should the server open%?", "the title")
    assert.matches(text, "na‹U%+202E›me%*: ▏", "the field's title, focused")
    assert.matches(text, "< Do‹U%+2066›cs >", "the choice's label")
    assert.matches(text, "1%. Su‹U%+202E›bmit", "the option's label")
    assert.falsy(leaks(u), "no row holds the raw control")
  end)

  it("shows the controls of the form's errors and the daemon's refusal", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    form_question(u)
    -- Submit with the required field empty: the error names the field.
    u:press("<Tab>") u:press("<Tab>") -- team, then the Submit option
    u:press("<Enter>")
    assert.matches(screen(u), "na‹U%+202E›me is required")
    assert.falsy(leaks(u))
    -- Fill the field, submit again, and the daemon refuses the answer.
    typed(u, "shop")
    u:press("<Tab>") u:press("<Tab>")
    u:press("<Enter>")
    assert.equal(1, #u:sent(), "the answer went out")
    u:receive({ Error = { message = "answer 0: the value of na" .. RLE .. "me is not allowed" } })
    assert.matches(screen(u), "na‹U%+202E›me is not allowed")
    assert.falsy(leaks(u), "no row holds the raw control")
  end)
end)

-- The model's `ask`: an option label and description, a note, an Other
-- answer and the review tab, all of them model text or user text through
-- the card's own spans.
local function ask(u)
  u:receive({ Question = { question = {
    id = "q-8",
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
          { label = "O" .. RLE .. "Auth", recommended = true,
            description = "the browser" .. RLE .. " signs you in" },
          { label = "API key" },
        },
        allow_other = true },
      { header = "Ship", question = "Release today?", type = "confirm" },
    },
  } } })
end

describe("the ask card's text", function()
  it("shows the controls of an option's label and description", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    ask(u)
    local text = screen(u)
    assert.matches(text, "1%. O‹U%+202E›Auth", "the option's label")
    assert.matches(text, "the browser‹U%+202E› signs you in", "the previewed description")
    assert.falsy(leaks(u), "no row holds the raw control")
  end)

  it("shows the controls of a note, an Other answer and the review", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    ask(u)
    u:press("n") -- the note of Auth
    typed(u, "no" .. RLE .. "te")
    assert.matches(screen(u), "Add a note: no‹U%+202E›te▏")
    u:press("<Enter>") -- closes the note, keeps the text
    u:press("<Down>") u:press("<Down>") -- the Other row
    u:press("<Enter>") -- opens its input
    typed(u, "my" .. RLE .. "own")
    assert.matches(screen(u), "Other…: my‹U%+202E›own▏")
    u:press("<Enter>") -- commits it and answers the item
    u:press("y") -- Ship
    u:press("<Tab>") -- the review tab
    local text = screen(u)
    assert.matches(text, "Auth: Other", "the Other word is the review's answer")
    assert.matches(text, "Add a note: no‹U%+202E›te", "the note rides on the answer")
    assert.falsy(leaks(u), "no row holds the raw control")
  end)
end)
