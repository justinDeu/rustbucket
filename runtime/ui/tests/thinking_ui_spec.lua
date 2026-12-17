-- Thinking blocks: one dim line by default, in the transcript and while they
-- stream, `rb.opt.ui.transcript.roles.thinking.collapsed`, and <C-o>, which
-- flips them all in place (runtime/doc/ui.md, "Thinking").

local LONG = "Weighing the two ways to split the parser module so that the lexer stays"
  .. " independent of the grammar tables"

local function ui(init, width)
  return rb.test.ui({
    size = { width = width or 70, height = 40 },
    files = { ["init.lua"] = init or "" },
  })
end

local function add(u, id, role, content)
  u:receive({ MessageAdded = { message = { id = id, role = role, content = content, created_at = 1 } } })
end

-- One finished turn: a thinking block of three lines, then the answer.
local function finished(u)
  add(u, "u1", "User", { { type = "text", text = "split the parser" } })
  add(u, "a1", "Assistant", {
    { type = "thinking", text = "First line of the reasoning.\n" .. LONG .. "\nLast reasoning line." },
    { type = "text", text = "Done, the parser is split." },
  })
end

local function text(u) return table.concat(u:text(), "\n") end

-- The screen's rows that hold `needle`.
local function rows_with(u, needle)
  local out = {}
  for _, row in ipairs(u:text()) do
    if row:find(needle, 1, true) then out[#out + 1] = row end
  end
  return out
end

describe("collapsed thinking", function()
  it("draws one line: the label and the latest thinking text", function()
    local u = ui()
    finished(u)
    local screen = text(u)
    assert.matches(screen, "Thinking  Last reasoning line%.")
    assert.falsy(screen:find("First line of the reasoning"))
    assert.matches(screen, "Done, the parser is split%.")
  end)

  it("cuts the preview to the width with an ellipsis", function()
    local u = ui(nil, 50)
    add(u, "a1", "Assistant", { { type = "thinking", text = LONG } })
    local rows = rows_with(u, "Thinking")
    assert.equal(1, #rows)
    assert.matches(rows[1], "Thinking  Weighing the two ways[^\n]*…")
    assert.falsy(rows[1]:find("grammar tables"))
  end)

  it("cuts between whole emoji and keeps a custom line count", function()
    local u = ui()
    local spans = u:eval([[
      local node = rb.ui.renderer.render("content.thinking", { text = "one\n❤️❤️❤️❤️\n" }, {
        fold = { foldable = true, open = false }, thinking = { folded = "%d" }, width = 10,
      })
      return node.children[1].spans
    ]])
    assert.equal("2", spans[2].text)
    assert.equal("  ❤️…", spans[3].text)
  end)

  it("follows the stream and keeps the line once the message commits", function()
    local u = ui()
    add(u, "u1", "User", { { type = "text", text = "go" } })
    u:receive("AssistantMessageStart")
    u:eval("tick = 0; rb.ui.monotonic_ms = function() return tick end")
    u:receive({ AssistantThinkingDelta = { text = "Reading the lexer.\nSecond" } })
    local streaming = text(u)
    assert.matches(streaming, "Thinking  R")
    assert.falsy(streaming:find("Reading"))
    u:receive({ AssistantThinkingDelta = { text = " thoughts arrive here" } })
    u:eval("tick = 32")
    assert.matches(text(u), "Thinking  Re")
    assert.falsy(text(u):find("Second"))
    -- Neither the first live answer nor its commit expands the excerpt.
    u:receive({ AssistantTextDelta = { text = "Answer." } })
    assert.matches(text(u), "Thinking  Re")
    assert.falsy(text(u):find("Second"))
    u:receive({ AssistantMessageFinished = { message = {
      id = "a1", role = "Assistant", created_at = 1,
      content = {
        { type = "thinking", text = "Reading the lexer.\nSecond thoughts arrive here" },
        { type = "text", text = "Answer." },
      },
    } } })
    assert.matches(text(u), "Thinking  Re")
    assert.falsy(text(u):find("Second"))
    u:press("<C-o>")
    assert.matches(text(u), "Second thoughts arrive here")
  end)

  it("holds, erases and types the next page one grapheme at a time", function()
    local u = ui()
    local steps = u:eval([[
      local preview = require("rb.ui.thinking_preview")
      local s, out = {}, {}
      local original = rb.ui.monotonic_ms
      for _, t in ipairs({ 0, 15, 16, 1115, 1116, 1124, 1140 }) do
        rb.ui.monotonic_ms = function() return t end
        out[#out + 1] = preview.frame(s, "❤️a\nNext", 16)
      end
      rb.ui.monotonic_ms = original
      return out
    ]])
    assert.same({ "❤️", "❤️", "❤️a", "❤️a", "❤️", "", "N" }, steps)
  end)

  it("reflows queued text after a resize or a shorter stream", function()
    local u = ui()
    local steps = u:eval([[
      local preview = require("rb.ui.thinking_preview")
      local s = {}
      preview.frame(s, "abcdef", 3)
      preview.frame(s, "abcdef", 20)
      local reflowed = table.concat(s.chars)
      preview.frame(s, "new", 20)
      return { reflowed, table.concat(s.chars), preview.frame(s, "", 20) }
    ]])
    assert.same({ "abcdef", "new", "" }, steps)
  end)

  it("wraps at words, prefers sentences and never resumes inside an identifier", function()
    local u = ui()
    local result = u:eval([[
      local p, out = require("rb.ui.thinking_preview"), {}
      for _, text in ipairs({ "Alpha beta gamma delta", "One two five six", "Done. Next sentence here",
        "extraordinaryidentifier next", "界界界 test sample" }) do
        local s = {}
        p.frame(s, text, 15)
        out[#out + 1] = { table.concat(s.chars), text:sub(s.next) }
      end
      return out
    ]])
    assert.same({
      { "Alpha beta…", "gamma delta" }, { "One two…", "five six" }, { "Done.", "Next sentence here" },
      { "extraordina…", "next" }, { "界界界 test…", "sample" },
    }, result)
  end)

  it("keeps the visible prefix when a streamed word moves the break back", function()
    local u = ui()
    local result = u:eval([[
      local p, s, now = require("rb.ui.thinking_preview"), {}, 0
      local original = rb.ui.monotonic_ms
      rb.ui.monotonic_ms = function() return now end
      local input = "Hi. more text"
      for i = 1, #input - 1 do
        now = now + 20
        p.frame(s, input:sub(1, i), 15)
      end
      local before = s.visible
      now = now + 20
      local after = p.frame(s, input, 15)
      rb.ui.monotonic_ms = original
      return { before, after, input:sub(s.next) }
    ]])
    assert.equal(result[1], result[2])
    assert.equal("more text", result[3])
  end)

  it("never assigns a second reasoning item to the first committed card", function()
    local u = ui()
    assert.truthy(u:eval([[
      local p = require("rb.ui.thinking_preview")
      local ctx = { vm = { index = 4 } }
      p.bind(ctx, {}, 1, true)
      p.frame(ctx.preview, "First", 25)
      local s = ctx.preview
      s.start, s.page_head, s.visible = 8, "Second", "Sec"
      ctx.vm.message_id = "a1"
      p.bind(ctx, { text = "First" }, 1, false)
      return ctx.excerpt == nil
    ]]))
  end)

  it("does not dump a burst after waiting for a provider", function()
    local u = ui()
    local result = u:eval([[
      local original = rb.ui.monotonic_ms
      local p, s, now, out = require("rb.ui.thinking_preview"), {}, 0, {}
      rb.ui.monotonic_ms = function() return now end
      out[1] = p.frame(s, "A", 33)
      now = 5000
      out[2] = p.frame(s, "A whole sentence.", 33)
      out[3] = p.frame(s, "A whole sentence.", 33)
      now = 5016
      out[4] = p.frame(s, "A whole sentence.", 33)
      rb.ui.monotonic_ms = original
      return out
    ]])
    assert.same({ "A", "A ", "A ", "A w" }, result)
  end)

  it("opens in full with collapsed = false", function()
    local u = ui("rb.opt.ui.transcript.roles = { thinking = { collapsed = false } }")
    finished(u)
    local screen = text(u)
    assert.matches(screen, "First line of the reasoning%.")
    assert.matches(screen, "Last reasoning line%.")
  end)

  it("takes the label from roles.thinking.folded", function()
    local u = ui("rb.opt.ui.transcript.roles = { thinking = { folded = 'Reasoning' } }")
    finished(u)
    assert.matches(text(u), "Reasoning  Last reasoning line%.")
  end)
end)

describe("the thinking toggle", function()
  it("shows and folds every block in place, keeping the mode and the input", function()
    local u = ui()
    finished(u)
    u:paste("half a reply")
    u:press("<C-o>")
    local open = text(u)
    assert.matches(open, "First line of the reasoning%.")
    assert.matches(open, "grammar tables")
    assert.matches(open, "half a reply")
    assert.equal("insert", u:frame().state.mode)

    u:press("<C-o>")
    local folded = text(u)
    assert.falsy(folded:find("First line of the reasoning"))
    assert.matches(folded, "Thinking  Last reasoning line%.")
    assert.matches(folded, "half a reply")
    assert.equal("insert", u:frame().state.mode)
  end)

  it("opens thinking that streams in after the toggle", function()
    local u = ui()
    add(u, "u1", "User", { { type = "text", text = "go" } })
    u:press("<C-o>")
    u:receive("AssistantMessageStart")
    u:receive({ AssistantThinkingDelta = { text = "Alpha line\nBeta line" } })
    assert.matches(text(u), "Alpha line")
    assert.matches(text(u), "Beta line")
    -- Folding again reaches the block that is streaming.
    u:press("<C-o>")
    assert.matches(text(u), "Thinking  A")
    assert.falsy(text(u):find("Beta line"))
  end)

  it("opens the next committed block while on, and keeps folding while off", function()
    local u = ui()
    finished(u)
    u:press("<C-o>")
    add(u, "a2", "Assistant", {
      { type = "thinking", text = "Second turn reasoning one.\nSecond turn reasoning two." },
      { type = "text", text = "Second answer." },
    })
    assert.matches(text(u), "Second turn reasoning one%.")
    u:press("<C-o>")
    assert.falsy(text(u):find("Second turn reasoning one"))
  end)

  it("flips the option's default", function()
    local u = ui("rb.opt.ui.transcript.roles = { thinking = { collapsed = false } }")
    finished(u)
    assert.matches(text(u), "First line of the reasoning%.")
    u:press("<C-o>")
    assert.falsy(text(u):find("First line of the reasoning"))
    assert.matches(text(u), "Thinking  Last reasoning line%.")
  end)

  it("works from normal mode and leaves the mode alone", function()
    local u = ui()
    finished(u)
    u:press("<Esc>")
    assert.equal("normal", u:frame().state.mode)
    u:press("<C-o>")
    assert.equal("normal", u:frame().state.mode)
    assert.matches(text(u), "First line of the reasoning%.")
  end)

  it("lets one block override the toggle until the next flip", function()
    local u = ui()
    finished(u)
    u:press("<Esc>")
    u:press("gg")
    u:press("j")
    u:press("za")
    assert.matches(text(u), "First line of the reasoning%.")
    u:press("<C-o>")
    -- The flip drops the block's own fold: everything follows it, open.
    assert.matches(text(u), "First line of the reasoning%.")
    u:press("za")
    assert.falsy(text(u):find("First line of the reasoning"))
    u:press("<C-o>")
    assert.falsy(text(u):find("First line of the reasoning"))
  end)
end)
