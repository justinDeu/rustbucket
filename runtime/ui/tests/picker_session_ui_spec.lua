-- The session picker built-in (`runtime/ui/lua/rb/ui/pickers/session.lua`):
-- order, the word filter, the labels, the refresh, delete behind a confirm
-- that defaults to keeping, export, the failure line, the empty states and
-- the resume, and the contracts around it: the columns option, the column
-- group, the `picker.row` hook and `rb.ui.replace`.

local HERE = "/work/here"
local OTHER = "/work/other/project"
local NOW = os.time()

local function ui(init)
  return rb.test.ui({ size = { width = 120, height = 40 }, files = { ["init.lua"] = init or "" } })
end

local function joined(u)
  return table.concat(u:text(), "\n")
end

-- One session as the daemon summarizes it.
local function session(id, opts)
  opts = opts or {}
  return {
    id = id,
    created_at = (opts.updated or NOW) - 100,
    updated_at = opts.updated or NOW,
    provider_name = "zai",
    model_name = opts.model or "glm-5",
    working_dir = opts.dir or HERE,
    message_count = opts.messages or 4,
    title = opts.title and { text = opts.title, source = "user" } or nil,
    first_prompt = opts.first or ("first prompt of " .. id),
    preview = opts.preview or ("last reply of " .. id),
    clients = 0,
  }
end

local THREE = {
  session("old", { title = "Old here", updated = NOW - 7200 }),
  session("far", { title = "Far away", dir = OTHER, updated = NOW - 60 }),
  session("new", { title = "New here", updated = NOW - 180 }),
}

local function open(u, sessions, current)
  u:eval(([[rb.ui.pickers.open("session", { working_dir = %q, current_session_id = %q })]])
    :format(HERE, current or "s-open"))
  if sessions ~= false then
    u:receive({ SessionList = { sessions = sessions or THREE } })
  end
end

local function requests(u, name)
  local found = {}
  for _, request in ipairs(u:sent()) do
    if type(request) == "table" and request[name] ~= nil then
      found[#found + 1] = request[name]
    elseif request == name then
      found[#found + 1] = true
    end
  end
  return found
end

-- The row a text first appears on, counted from 1, or nil.
local function row_of(u, needle)
  for y, row in ipairs(u:text()) do
    if row:find(needle, 1, true) then
      return y
    end
  end
  return nil
end

local function press_all(u, keys)
  for _, key in ipairs(keys) do
    u:press(key)
  end
end

describe("the session picker", function()
  it("lists the current project first, each group newest first", function()
    local u = ui()
    open(u)
    local new, old, far = row_of(u, "New here"), row_of(u, "Old here"), row_of(u, "Far away")
    assert.truthy(new and old and far, "every session shows:\n" .. joined(u))
    assert.truthy(new < old, "the newer session of this project comes first")
    assert.truthy(old < far, "the other project's session comes after, though it is newer")
    assert.truthy(joined(u):find("Sessions", 1, true), "the picker is titled")
  end)

  it("opens by asking for the sessions of every project", function()
    local u = ui()
    open(u, false)
    local asked = requests(u, "ListSessions")
    assert.equal(1, #asked, "one ListSessions went out")
    assert.truthy(asked[1].directory == nil, "no directory narrows the list")
    assert.truthy(asked[1].text == nil)
  end)

  it("filters by every word, in any order, over title, prompt, reply and folder", function()
    local u = ui()
    open(u, {
      session("a", { title = "Fix the parser", preview = "tests pass now" }),
      session("b", { title = "Write docs", preview = "the parser guide is done" }),
      session("c", { title = "Untitled chat", first = "ask about lexers", dir = OTHER }),
    })
    u:paste("parser fix")
    local text = joined(u)
    assert.truthy(text:find("Fix the parser", 1, true), "both words match, in any order:\n" .. text)
    assert.falsy(text:find("Write docs", 1, true), "one word is not enough")
    -- Backspace the query away and ask by a word of the reply.
    for _ = 1, 10 do
      u:press("<BS>")
    end
    u:paste("guide")
    text = joined(u)
    assert.truthy(text:find("Write docs", 1, true), "the last reply is searched")
    assert.falsy(text:find("Fix the parser", 1, true))
    for _ = 1, 5 do
      u:press("<BS>")
    end
    -- Letters in order are not words: "fxp" is not a substring of anything.
    u:paste("fxp")
    assert.falsy(joined(u):find("Fix the parser", 1, true), "matching is by substring, not by letters")
    for _ = 1, 3 do
      u:press("<BS>")
    end
    -- The folder and the id are searched too.
    u:paste("other")
    text = joined(u)
    assert.truthy(text:find("ask about lexers", 1, true), "the folder is searched:\n" .. text)
    assert.falsy(text:find("Fix the parser", 1, true))
  end)

  it("reaches the first prompt of a session that has a title", function()
    local u = ui()
    open(u, { session("t", { title = "Named", first = "refactor the scheduler" }) })
    u:paste("scheduler")
    assert.truthy(joined(u):find("Named", 1, true), "the first prompt is searched:\n" .. joined(u))
  end)

  it("labels an untitled session by its first prompt", function()
    local u = ui()
    open(u, { session("u", { first = "why is the build slow" }) })
    assert.truthy(joined(u):find("why is the build slow", 1, true), joined(u))
  end)

  it("keeps the filter across a refreshed list", function()
    local u = ui()
    open(u)
    u:paste("far")
    u:receive({ SessionList = { sessions = THREE } })
    local text = joined(u)
    assert.truthy(text:find("Far away", 1, true), "the filtered session still shows:\n" .. text)
    assert.falsy(text:find("New here", 1, true), "the filter still applies")
  end)

  it("draws the title, the age, the message count and the other project's folder", function()
    local u = ui()
    open(u, {
      session("here", { title = "Here", messages = 12, updated = NOW - 3 * 60 }),
      session("there", { title = "There", dir = OTHER, messages = 3, updated = NOW - 5 * 86400 }),
    })
    local here, there = row_of(u, "Here"), row_of(u, "There")
    local rows = u:text()
    assert.truthy(rows[here]:find("3m", 1, true), "the age shows:\n" .. rows[here])
    assert.truthy(rows[here]:find("12 msgs", 1, true), "the message count shows")
    assert.falsy(rows[here]:find(HERE, 1, true), "the current project's folder is not repeated")
    assert.truthy(rows[there]:find("5d", 1, true))
    assert.truthy(rows[there]:find("3 msgs", 1, true))
    assert.truthy(rows[there]:find("project", 1, true), "the other project's folder shows:\n" .. rows[there])
  end)

  it("draws the last reply, the first prompt and the id in the preview", function()
    local u = ui()
    open(u, { session("s-77", { title = "Named", preview = "all done here", first = "do the thing" }) })
    local text = joined(u)
    assert.truthy(text:find("all done here", 1, true), "the reply shows:\n" .. text)
    assert.truthy(text:find("do the thing", 1, true), "the first prompt shows")
    assert.truthy(text:find("s-77", 1, true), "the id shows")
  end)

  it("keeps the selection on screen in a long list", function()
    local u = ui()
    local many = {}
    for i = 1, 60 do
      many[i] = session("s" .. i, { title = ("Session number %02d"):format(i), updated = NOW - i * 60 })
    end
    open(u, many)
    for _ = 1, 40 do
      u:press("<Down>")
    end
    assert.truthy(row_of(u, "Session number 41"), "the highlighted session is on screen:\n" .. joined(u))
    assert.falsy(row_of(u, "Session number 01"), "the top has scrolled away")
  end)

  it("takes a paste into the query, not the input", function()
    local u = ui()
    open(u)
    u:paste("far")
    local text = joined(u)
    assert.truthy(text:find("Far away", 1, true), text)
    assert.falsy(text:find("New here", 1, true))
    u:press("<Esc>")
    assert.equal("", u:eval("return rb.ui.input.get().text"), "the input never saw the paste")
    assert.equal(0, #requests(u, "OpenSession"), "the newline of a paste resumes nothing")
  end)

  it("opens from /sessions and its alias /resume", function()
    local u = ui()
    u:command("/sessions")
    u:receive({ SessionList = { sessions = THREE } })
    assert.truthy(joined(u):find("New here", 1, true), "/sessions opened it")
    u:press("<Esc>")
    u:command("/resume")
    u:receive({ SessionList = { sessions = THREE } })
    assert.truthy(joined(u):find("New here", 1, true), "/resume opened it too")
  end)

  it("resumes the highlighted session on Enter", function()
    local u = ui()
    open(u)
    u:press("<Down>")
    u:press("<CR>")
    local opened = requests(u, "OpenSession")
    assert.equal(1, #opened, "one OpenSession went out")
    assert.equal("old", opened[1].resume, "the second row is the older session of this project")
    assert.falsy(joined(u):find("Sessions", 1, true), "the picker closed first")
  end)

  it("closes on Esc and sends nothing", function()
    local u = ui()
    open(u)
    u:press("<Esc>")
    assert.equal(0, #requests(u, "OpenSession"))
    assert.equal(0, #requests(u, "DeleteSession"))
    assert.falsy(joined(u):find("Sessions", 1, true))
  end)
end)

describe("the session picker's empty states", function()
  it("says loading before the daemon answers", function()
    local u = ui()
    open(u, false)
    assert.truthy(joined(u):find("loading...", 1, true), joined(u))
  end)

  it("says there is nothing to resume on an empty answer", function()
    local u = ui()
    open(u, {})
    assert.truthy(joined(u):find("Nothing to resume", 1, true), joined(u))
    assert.falsy(joined(u):find("loading...", 1, true))
  end)

  it("sends nothing for Ctrl-d or Ctrl-e with nothing listed", function()
    local u = ui()
    open(u, {})
    press_all(u, { "<C-d>", "<C-e>" })
    assert.equal(0, #requests(u, "DeleteSession"))
    assert.equal(0, #requests(u, "ExportSession"))
  end)

  it("leaves a message, not a blank, after the last session is deleted", function()
    local u = ui()
    open(u, { session("only", { title = "The only one" }) })
    press_all(u, { "<C-d>", "y" })
    u:receive({ SessionDeleted = { session_id = "only" } })
    local text = joined(u)
    assert.falsy(text:find("The only one", 1, true), "the row is gone")
    assert.truthy(text:find("Session deleted.", 1, true), "the picker says so:\n" .. text)
  end)

  it("takes the words from rb.opt.ui.picker.text.session", function()
    local u = ui([[
      rb.opt.ui.picker = { text = { session = { loading = "WAITING", empty = "NOTHING" } } }
    ]])
    open(u, false)
    assert.truthy(joined(u):find("WAITING", 1, true), joined(u))
    u:receive({ SessionList = { sessions = {} } })
    assert.truthy(joined(u):find("NOTHING", 1, true), joined(u))
  end)
end)

describe("deleting a session", function()
  it("asks first, and sends DeleteSession only after a yes", function()
    local u = ui()
    open(u)
    u:press("<C-d>")
    local text = joined(u)
    assert.truthy(text:find('Delete "New here"?', 1, true), "the prompt names the session:\n" .. text)
    assert.equal(0, #requests(u, "DeleteSession"), "nothing was sent before the answer")
    u:press("y")
    local sent = requests(u, "DeleteSession")
    assert.equal(1, #sent, "the yes sent one request")
    assert.equal("new", sent[1].session_id, "for the highlighted session")
  end)

  it("keeps the session on no, on Esc and on a bare Enter", function()
    local u = ui()
    open(u)
    u:press("<C-d>")
    u:press("<CR>")
    assert.equal(0, #requests(u, "DeleteSession"), "Enter does nothing until a choice is picked")
    u:press("n")
    assert.equal(0, #requests(u, "DeleteSession"))
    assert.truthy(joined(u):find("New here", 1, true), "the session is still listed")
    u:press("<C-d>")
    u:press("<Esc>")
    assert.equal(0, #requests(u, "DeleteSession"), "Esc keeps it")
    assert.truthy(joined(u):find("Sessions", 1, true), "the picker is still open")
  end)

  it("never deletes the open session, and says why", function()
    local u = ui()
    open(u, THREE, "new")
    u:press("<C-d>")
    assert.equal(0, #requests(u, "DeleteSession"))
    assert.falsy(joined(u):find('Delete "New here"?', 1, true), "no prompt was shown")
    assert.truthy(joined(u):find("That session is open", 1, true), joined(u))
    -- Not even if the answer arrives later: a confirm opened on another
    -- row stays another row's.
    u:press("<Down>")
    u:press("<C-d>")
    u:press("y")
    assert.equal("old", requests(u, "DeleteSession")[1].session_id)
  end)

  it("takes a deleted session out of the list", function()
    local u = ui()
    open(u)
    u:receive({ SessionDeleted = { session_id = "new" } })
    local text = joined(u)
    assert.falsy(text:find("New here", 1, true), "the row is gone:\n" .. text)
    assert.truthy(text:find("Old here", 1, true), "the others stay")
    assert.truthy(text:find("Session deleted.", 1, true), "the picker says so")
  end)

  it("says why a delete failed in the picker, and not in the transcript", function()
    local u = ui()
    open(u)
    press_all(u, { "<C-d>", "y" })
    u:receive({ Error = { message = "turn is running" } })
    local text = joined(u)
    assert.truthy(text:find("Delete failed: turn is running", 1, true), text)
    u:press("<Esc>")
    assert.falsy(joined(u):find("turn is running", 1, true), "the transcript never got it")
  end)

  it("leaves an error with no request out to the transcript", function()
    local u = ui()
    open(u)
    u:receive({ Error = { message = "something unrelated" } })
    u:press("<Esc>")
    assert.truthy(joined(u):find("something unrelated", 1, true), joined(u))
  end)
end)

describe("exporting a session", function()
  it("sends ExportSession as Markdown for the highlighted session", function()
    local u = ui()
    open(u)
    u:press("<Down>")
    u:press("<C-e>")
    local sent = requests(u, "ExportSession")
    assert.equal(1, #sent)
    assert.equal("old", sent[1].session_id)
    assert.equal("markdown", sent[1].format)
    assert.truthy(joined(u):find("Exporting...", 1, true), joined(u))
  end)

  it("says where the file went, in the picker", function()
    local u = ui()
    open(u)
    u:press("<C-e>")
    u:receive({ SessionExported = { session_id = "new", path = "/tmp/exports/new.md" } })
    assert.truthy(joined(u):find("Exported to /tmp/exports/new.md", 1, true), joined(u))
    u:press("<Esc>")
    assert.falsy(joined(u):find("Session exported", 1, true), "the transcript got no notice")
  end)

  it("says why an export failed, in the picker and not in the transcript", function()
    local u = ui()
    open(u)
    u:press("<C-e>")
    u:receive({ Error = { message = "disk full" } })
    assert.truthy(joined(u):find("Export failed: disk full", 1, true), joined(u))
    u:press("<Esc>")
    assert.falsy(joined(u):find("disk full", 1, true), "the transcript never got it")
  end)

  it("exports the open session too", function()
    local u = ui()
    open(u, THREE, "new")
    u:press("<C-e>")
    assert.equal("new", requests(u, "ExportSession")[1].session_id)
  end)
end)

describe("the session picker's columns", function()
  it("take their order from rb.opt.ui.picker.columns.session", function()
    local u = ui([[
      rb.opt.ui.picker = { columns = { session = { "messages", "title" } } }
    ]])
    open(u, { session("a", { title = "Named", messages = 9 }) })
    local row = u:text()[row_of(u, "Named")]
    assert.truthy(row:find("9 msgs", 1, true) < row:find("Named", 1, true),
      "the message count sits left of the title:\n" .. row)
    assert.falsy(row:find("now", 1, true), "a dropped column is not drawn")
  end)

  it("style a column from ui.picker.col.<name>", function()
    local u = ui([[
      rb.opt.ui.picker = { columns = { session = { "title", "messages" } } }
      rb.ui.hl.set("ui.picker.col.messages", { fg = "#123456" })
    ]])
    open(u, { session("a", { title = "Named", messages = 9 }) })
    local f = u:frame()
    local found = false
    for y = 0, f.height - 1 do
      local row = {}
      for x = 0, f.width - 1 do
        row[#row + 1] = f.cells[y * f.width + x + 1].symbol
      end
      if table.concat(row):find("9 msgs", 1, true) then
        for x = 0, f.width - 1 do
          if f.cells[y * f.width + x + 1].fg == "Rgb(18, 52, 86)" then
            found = true
          end
        end
      end
    end
    assert.truthy(found, "the messages column drew in the group's color")
  end)

  it("a picker.row hook keyed to session rewrites a row, ctx.default keeps the rest", function()
    local u = ui([[
      rb.ui.hook.set("picker.row", function(vm, ctx)
        if vm.value.id == "new" then
          return { { text = "HOOKED " .. vm.value.messages .. "!" }, ctx.default()[2] }
        end
      end, { key = "session" })
    ]])
    open(u)
    local text = joined(u)
    assert.truthy(text:find("HOOKED 4!", 1, true), "the hook's cell shows:\n" .. text)
    assert.truthy(text:find("Old here", 1, true), "an untouched row keeps its columns")
  end)

  it("keep the built-in columns when the hook raises", function()
    local u = ui([[
      rb.ui.hook.set("picker.row", function() error("no rows today") end, { key = "session" })
    ]])
    open(u)
    assert.truthy(joined(u):find("New here", 1, true), "the built-in columns drew:\n" .. joined(u))
  end)

  it("take the title and the hints from the options", function()
    local u = ui([[
      rb.opt.ui.picker = { titles = { session = "Saved chats" }, hints = { session = false } }
    ]])
    open(u)
    local text = joined(u)
    assert.truthy(text:find("Saved chats", 1, true), text)
    assert.falsy(text:find("ctrl+d", 1, true), "the footer is off")
  end)

  it("accept a function-valued option", function()
    local u = ui([[
      rb.opt.ui.picker = { titles = function(vm) return vm.id == "session" and "From a function" or nil end }
    ]])
    open(u)
    assert.truthy(joined(u):find("From a function", 1, true), joined(u))
  end)

  it("name the keys in the footer", function()
    local u = ui()
    open(u)
    local text = joined(u)
    assert.truthy(text:find("ctrl+d delete", 1, true), text)
    assert.truthy(text:find("ctrl+e export", 1, true))
    assert.truthy(text:find("enter resume", 1, true))
  end)

  it("draw text that came from a session through rb.ui.visible", function()
    local u = ui()
    open(u, { session("a", { title = "evil\u{202E}gnp.sh" }) })
    local text = joined(u)
    assert.truthy(text:find("U+202E", 1, true), "the bidi control shows as a code point:\n" .. text)
  end)
end)

describe("the session picker's surface", function()
  it("runs a replacement in place of the built-in, and restore brings it back", function()
    local u = ui([[
      rb.ui.replace("picker.session", function(opts)
        SEEN_CURRENT = opts.current_session_id
        rb.ui.picker.open({
          id = "instead",
          title = "REPLACED",
          items = { { label = "one" } },
          on_select = function() end,
        })
        return true
      end)
    ]])
    u:eval([[rb.ui.pickers.open("session")]])
    assert.truthy(joined(u):find("REPLACED", 1, true), "the replacement drew")
    assert.equal("s-1", u:eval("return SEEN_CURRENT"), "the opts carry the open session")
    assert.equal(0, #requests(u, "ListSessions"), "the replacement asked the daemon for nothing")
    u:press("<Esc>")

    u:eval([[rb.ui.restore("picker.session")]])
    u:eval([[rb.ui.pickers.open("session")]])
    local text = joined(u)
    assert.falsy(text:find("REPLACED", 1, true), "the replacement is gone:\n" .. text)
    assert.truthy(text:find("Sessions", 1, true), "the shipped picker is back")
    assert.equal(1, #requests(u, "ListSessions"), "the built-in asked for its sessions")
  end)

  it("falls back to the built-in when a replacement raises", function()
    local u = ui([[
      rb.ui.replace("picker.session", function() error("no sessions today") end)
    ]])
    u:eval([[rb.ui.pickers.open("session")]])
    local text = joined(u)
    assert.truthy(text:find("Sessions", 1, true), "the built-in opened:\n" .. text)
    assert.equal(1, #requests(u, "ListSessions"))
    -- The failure is one notice. It is read from the message layer's
    -- history, whose records hold the whole text: where the toast on
    -- screen breaks its lines depends on the width the terminal and the
    -- scratch path leave it, so the screen is not the place to read words.
    local notices = {}
    for _, rec in ipairs(u:eval("return rb.ui.msg.history()")) do
      if rec.text:find("no sessions today", 1, true) then
        notices[#notices + 1] = rec.text
      end
    end
    assert.equal(1, #notices, "the failure is one notice")
    assert.truthy(notices[1]:find("Built-in shown", 1, true), notices[1])
  end)
end)
