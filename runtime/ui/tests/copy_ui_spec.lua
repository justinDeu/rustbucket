-- /copy: the last reply and its code blocks. The specs stub the clipboard and
-- read what it was asked to copy, and the screen for what the window shows
-- and what the notices say.

local SIZE = { size = { width = 100, height = 30 } }

local function ui()
  return rb.test.ui(SIZE)
end

local function screen(u)
  return table.concat(u:text(), "\n")
end

-- Record what the clipboard was asked to copy; it always works.
local function stub_clipboard(u)
  u:eval("copied = nil\nrb.ui.clipboard.copy = function(t) copied = t return true end")
end

-- Whether no copy picker is open (a notice still draws its toast window).
local function no_picker(u)
  for _, win in ipairs(u:eval("return rb.ui.win.list()")) do
    if win.name == "copy" then
      return false
    end
  end
  return true
end

-- Add the last assistant message, its text blocks joined by newlines.
local function reply(u, text)
  u:receive({ MessageAdded = { message = {
    id = "a",
    role = "Assistant",
    created_at = 1,
    content = { { type = "text", text = text } },
  } } })
end

-- One prose reply with a 3-line rust block and a 1-line python block: 15
-- lines in all.
local REPLY = "Here is the plan:\n"
  .. "\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n"
  .. "\nAnd a script:\n\n```python\nprint(\"hi\")\n```\n"
  .. "\nThat is all."
local RUST = "fn main() {\n    println!(\"hi\");\n}"
local PYTHON = "print(\"hi\")"

describe("/copy", function()
  it("lists the whole reply and each block in order, with languages and line counts", function()
    local u = ui()
    stub_clipboard(u)
    reply(u, REPLY)
    u:command("/copy")
    local text = screen(u)
    assert.matches(text, "Whole reply.*15 lines")
    assert.matches(text, "1%. rust%s+fn main%(%) %{")
    assert.matches(text, "2%. python%s+print%(\"hi\"%)")
    assert.matches(text, "fn main%(%) %{.*3 lines")
    assert.matches(text, "print%(\"hi\"%).*1 line")
    assert.truthy(text:find("1%. rust", 1) < text:find("2%. python", 1), "blocks are in order")
    assert.truthy(text:find("That is all", 1, true), "the preview shows the whole reply")
  end)

  it("previews the selected item, and enter copies it exactly and closes", function()
    local u = ui()
    stub_clipboard(u)
    reply(u, REPLY)
    u:command("/copy")
    u:press("j")
    local text = screen(u)
    assert.falsy(text:find("That is all", 1, true), "the preview shows the block, not the reply")
    assert.truthy(text:find("println!", 1, true), "the preview shows the block's code")
    u:press("<Enter>")
    assert.equal(u:eval("return copied"), RUST)
    assert.matches(screen(u), "Copied rust block 1 %(3 lines%)")
    assert.falsy(screen(u):find("Whole reply", 1, true), "the window closed")
  end)

  it("copies the whole reply when it is the selection", function()
    local u = ui()
    stub_clipboard(u)
    reply(u, REPLY)
    u:command("/copy")
    u:press("<Enter>")
    assert.equal(u:eval("return copied"), REPLY)
    assert.matches(screen(u), "Copied reply %(15 lines%)")
  end)

  it("copies the n-th block directly, with no window", function()
    local u = ui()
    stub_clipboard(u)
    reply(u, REPLY)
    u:command("/copy 2")
    assert.equal(u:eval("return copied"), PYTHON)
    assert.matches(screen(u), "Copied python block 2 %(1 line%)")
    assert.truthy(no_picker(u), "no picker window")
    assert.falsy(screen(u):find("Whole reply", 1, true), "no picker on the screen")
  end)

  it("says so when there is no reply yet", function()
    local u = ui()
    u:command("/copy")
    assert.matches(screen(u), "No reply to copy yet")
    assert.truthy(no_picker(u), "no picker window")
    u:command("/copy 1")
    assert.matches(screen(u), "No reply to copy yet")
    assert.truthy(no_picker(u), "no picker window")
  end)

  it("answers a number that is no block and a word that is no number", function()
    local u = ui()
    stub_clipboard(u)
    reply(u, REPLY)
    u:command("/copy 3")
    assert.matches(screen(u), "No block 3 %(the reply has 2%)")
    u:command("/copy soon")
    assert.matches(screen(u), "Not a block number: soon")
  end)

  it("says so when the reply has no code blocks", function()
    local u = ui()
    stub_clipboard(u)
    reply(u, "Just words, no fences.")
    u:command("/copy 1")
    assert.matches(screen(u), "The last reply has no code blocks")
    assert.equal(u:eval("return copied"), nil)
    u:command("/copy")
    assert.truthy(screen(u):find("Whole reply", 1, true), "the picker still offers the reply")
    assert.falsy(screen(u):find("%d%. %a", 1), "no block rows")
  end)

  it("warns when no way to copy worked", function()
    local u = ui()
    u:eval("rb.ui.clipboard.copy = function() return false end")
    reply(u, REPLY)
    u:command("/copy 2")
    assert.matches(screen(u), "copy failed")
  end)
end)

describe("rb.ui.copy", function()
  it("walks fences as the <C-y> path in Rust does", function()
    local u = ui()
    assert.same(u:eval([==[return require("rb.ui.copy").blocks(
      "before\n```rust\nfn a()\n```\nmiddle\n```\nplain\n```\nafter\n```bash\necho hi")]==]), {
      { lang = "rust", code = "fn a()" },
      { lang = "", code = "plain" },
      { lang = "bash", code = "echo hi" },
    })
    -- An empty block, an indented fence and one no line closes.
    assert.same(u:eval([==[return require("rb.ui.copy").blocks("```\n```\n  ```lua\nlocal x\n")]==]), {
      { lang = "", code = "" },
      { lang = "lua", code = "local x" },
    })
  end)

  it("takes the newest reply, joins its text blocks and does not fall back", function()
    local u = ui()
    assert.equal(u:eval([==[return require("rb.ui.copy").reply({ transcript = { messages = {
      { role = "User", content = { { type = "text", text = "hi" } } },
      { role = "Assistant", content = { { type = "text", text = "old" } } },
      { role = "Assistant", content = {
        { type = "thinking", thinking = "hm" },
        { type = "text", text = "first" },
        { type = "text", text = "second" },
      } },
    } } })]==]), "first\nsecond")
    assert.equal(u:eval([==[return require("rb.ui.copy").reply({ transcript = { messages = {
      { role = "Assistant", content = { { type = "text", text = "old" } } },
      { role = "Assistant", content = { { type = "tool_use", id = "t", name = "shell" } } },
    } } })]==]), nil)
  end)
end)
