-- The session half: the tool, the record, what the UI half is sent and the
-- notes the model reads.

local function todo(content, status, active_form)
  return { content = content, status = status or "pending", active_form = active_form }
end

local function call(todos, id)
  return { { tool = "todo_write", id = id, input = { todos = todos } } }
end

-- One turn that makes the call and answers.
local function write(s, todos, text)
  return s:turn(text or "plan it", { call(todos), { { text = "done" } } })
end

local function find(tools, name)
  for _, tool in ipairs(tools) do
    if tool.name == name then
      return tool
    end
  end
end

local function reminder_texts(request)
  local out = {}
  for _, message in ipairs(request.messages) do
    for _, block in ipairs(message.content) do
      if block.type == "reminder" or (block.text and block.text:find("<reminder", 1, true)) then
        out[#out + 1] = block.text
      end
    end
  end
  return out
end

describe("the tool", function()
  it("is offered with the description and schema the model reads", function()
    local s = rb.test.session()
    local tool = find(s:tools(), "todo_write")
    assert.truthy(tool, "todo_write is offered")
    assert.equal(
      tool.description,
      "Track a multi-step task. Send the whole list each call. "
        .. "Keep one item in_progress and mark items completed as you finish them."
    )
    local item = tool.input_schema.properties.todos.items
    assert.same(item.required, { "content", "status" })
    assert.same(item.properties.status.enum, { "pending", "in_progress", "completed" })
    assert.equal(item.additionalProperties, false)
    assert.same(tool.input_schema.required, { "todos" })
  end)

  it("answers with one line and stores the list", function()
    local s = rb.test.session()
    local result = write(s, {
      todo("Write the parser", "completed"),
      todo("Add tests", "in_progress", "Adding tests"),
      todo("Update docs"),
      todo("Release"),
      todo("Announce"),
    })
    assert.equal(result.stop_reason, "end_turn")
    assert.equal(result.tool_results[1].is_error, false)
    assert.equal(result.tool_results[1].output, "Todo list updated: 1 of 5 completed, 1 in progress.")
    assert.equal(s:request("sync").items, 5)
  end)

  it("replaces the whole list of the session with each call", function()
    local s = rb.test.session()
    write(s, { todo("one"), todo("two") })
    write(s, { todo("three", "in_progress") })
    local lists = s:emitted("items")
    assert.equal(#lists, 2)
    assert.same(lists[1], { todo("one"), todo("two") })
    assert.same(lists[2], { todo("three", "in_progress") })
  end)

  it("clears the list with an empty one", function()
    local s = rb.test.session()
    write(s, { todo("one") })
    local result = write(s, rb.json.array({}))
    assert.equal(result.tool_results[1].output, "Todo list cleared.")
    -- The daemon is told to forget the list (a null payload, which the
    -- spec's view of the payloads cannot show), and the session holds none.
    assert.equal(s:request("sync").items, 0)
  end)
end)

describe("a list that is refused", function()
  local function refused(todos)
    local s = rb.test.session()
    local result = write(s, todos)
    assert.equal(result.tool_results[1].is_error, true)
    assert.equal(#s:emitted("items"), 0, "nothing was sent")
    return result.tool_results[1].output
  end

  it("holds two in_progress items", function()
    assert.equal(
      refused({ todo("a", "in_progress"), todo("b", "in_progress") }),
      "Todo list not updated: 2 items are in_progress, at most 1 may be."
    )
  end)

  it("holds an item with no content", function()
    assert.equal(refused({ todo("a"), todo("   ") }), "Todo list not updated: item 2 has no content.")
  end)

  it("holds too many items", function()
    local many = {}
    for i = 1, 101 do
      many[i] = todo("item " .. i)
    end
    assert.equal(refused(many), "Todo list not updated: 101 items, at most 100.")
  end)

  it("holds an item that is too long", function()
    assert.equal(
      refused({ todo(string.rep("x", 501)) }),
      "Todo list not updated: item 1 is longer than 500 characters."
    )
  end)

  it("holds a list too large to send to the UI", function()
    local many = {}
    for i = 1, 100 do
      many[i] = todo(string.rep("x", 400) .. i, "pending", string.rep("y", 400))
    end
    assert.equal(refused(many), "Todo list not updated: the list is over 32768 bytes.")
  end)

  it("is refused by the schema for a status nobody knows", function()
    local s = rb.test.session()
    local result = write(s, { todo("a", "blocked") })
    assert.equal(result.tool_results[1].is_error, true)
    assert.matches(result.tool_results[1].output, "Invalid input for todo_write")
  end)
end)

describe("permission", function()
  local function runs_without_asking(mode, files)
    local s = rb.test.session({ mode = mode, files = files })
    local result = s:turn("plan it", { call({ todo("one") }), { { text = "done" } } }, { approve = "none" })
    assert.equal(result.stop_reason, "end_turn", mode .. ": nothing asked")
    assert.equal(result.tool_results[1].is_error, false, mode)
  end

  it("runs in every mode of the permissions plugin", function()
    for _, mode in ipairs({ "regular", "plan", "dangerous" }) do
      runs_without_asking(mode)
    end
  end)

  it("runs in a user mode whose default is ask", function()
    local s = rb.test.session({
      files = {
        [".rustbucket/init.lua"] = [[
          rb.permissions.register_mode("project.dev", {
            label = "dev", description = "asks by default", default = "ask", rules = {},
          })
        ]],
      },
    })
    s:set_mode("project.dev")
    local result = s:turn("plan it", { call({ todo("one") }), { { text = "done" } } }, { approve = "none" })
    assert.equal(result.stop_reason, "end_turn", "nothing asked")
    assert.equal(result.tool_results[1].is_error, false)
  end)

  it("still obeys a rule of the user", function()
    local s = rb.test.session({
      mode = "dangerous",
      files = {
        [".rustbucket/after/init.lua"] = [[
          rb.permissions.get_mode("dangerous"):deny({
            id = "project.no-todos", reason = "no lists today", when = { tool = "todo_write" },
          })
        ]],
      },
    })
    local result = write(s, { todo("one") })
    assert.equal(result.tool_results[1].is_error, true)
    assert.matches(result.tool_results[1].output, "no lists today")
  end)
end)

describe("the options", function()
  it("leaves the tool out with tool = false", function()
    local s = rb.test.session({ opts = { todo = { tool = false } } })
    assert.falsy(find(s:tools(), "todo_write"))
    s:fire("session.start", { source = "resume" })
    assert.equal(#s:emitted("items"), 0)
  end)
end)

describe("a session that comes back", function()
  it("shows its list again on resume, fork and reload but not for a child", function()
    local s = rb.test.session()
    write(s, { todo("one"), todo("two", "in_progress") })
    local before = #s:emitted("items")
    for _, source in ipairs({ "resume", "fork", "reload" }) do
      s:fire("session.start", { source = source })
    end
    local sent = s:emitted("items")
    assert.equal(#sent, before + 3)
    assert.same(sent[#sent], { todo("one"), todo("two", "in_progress") })
    s:fire("session.start", { source = "child" })
    assert.equal(#s:emitted("items"), before + 3)
  end)

  it("sends nothing for a session with no list", function()
    local s = rb.test.session()
    s:fire("session.start", { source = "open" })
    assert.equal(#s:emitted("items"), 0)
  end)

  it("answers a sync request with the list it holds", function()
    local s = rb.test.session()
    write(s, { todo("one") })
    local before = #s:emitted("items")
    assert.same(s:request("sync"), { items = 1 })
    assert.equal(#s:emitted("items"), before + 1)
  end)
end)

-- The note this plugin's handler returned among the answers of every
-- `context.inject` handler the session has.
local function list_note(answers)
  for _, answer in ipairs(answers) do
    if type(answer) == "table" then
      for _, note in ipairs(answer) do
        if note.key == "list" then
          return note
        end
      end
    end
  end
  return nil
end

describe("after a compaction", function()
  it("restates the list as a note that survives the next compaction", function()
    local s = rb.test.session()
    write(s, { todo("Write the parser", "completed"), todo("Add tests", "in_progress"), todo("Ship it") })
    local note = list_note(s:fire("context.inject", { reason = "compact" }))
    assert.same(note, list_note(s:fire("context.inject", { reason = "resume" })))
    assert.equal(note.key, "list")
    assert.equal(note.on_compact, "reinject")
    assert.equal(
      note.text,
      "These are the items of your todo list:\n"
        .. "- [x] Write the parser\n"
        .. "- [ ] Add tests (in progress)\n"
        .. "- [ ] Ship it"
    )
  end)

  it("says nothing when there is no list", function()
    local s = rb.test.session()
    assert.equal(list_note(s:fire("context.inject", { reason = "compact" })), nil)
  end)
end)

describe("the nudge", function()
  local function texts(s)
    local out = {}
    for _, note in ipairs(s:notes()) do
      if note.key:find("nudge", 1, true) then
        out[#out + 1] = note.text
      end
    end
    return out
  end

  it("reminds the model of open items after quiet turns", function()
    local s = rb.test.session({ opts = { todo = { nudge_after_turns = 2 } } })
    write(s, { todo("a", "completed"), todo("b", "in_progress"), todo("c") })
    s:turn("two", { { { text = "ok" } } })
    s:turn("three", { { { text = "ok" } } })
    assert.same(texts(s), {}, "two quiet turns are not yet a nudge")
    s:turn("four", { { { text = "ok" } } })
    assert.same(texts(s), { "The todo list has 2 open items and was last updated 3 turns ago." })
    s:turn("five", { { { text = "ok" } } })
    s:turn("six", { { { text = "ok" } } })
    assert.equal(#texts(s), 1, "the nudge waits another quiet stretch")
    s:turn("seven", { { { text = "ok" } } })
    assert.equal(#texts(s), 2)
  end)

  it("stays quiet while the model keeps the list current", function()
    local s = rb.test.session({ opts = { todo = { nudge_after_turns = 2 } } })
    for i = 1, 5 do
      write(s, { todo("a", "in_progress"), todo("b " .. i) })
    end
    assert.same(texts(s), {})
  end)

  it("stays quiet when nothing is open", function()
    local s = rb.test.session({ opts = { todo = { nudge_after_turns = 1 } } })
    write(s, { todo("a", "completed") })
    for i = 1, 4 do
      s:turn("t" .. i, { { { text = "ok" } } })
    end
    assert.same(texts(s), {})
  end)

  it("is off by default", function()
    local s = rb.test.session()
    write(s, { todo("a") })
    for i = 1, 6 do
      s:turn("t" .. i, { { { text = "ok" } } })
    end
    assert.same(texts(s), {})
  end)
end)

describe("the list module", function()
  local function eval(source)
    return rb.test.session():eval('local list = require("rb.todo.list") ' .. source)
  end

  it("words the nudge in the singular and the plural", function()
    assert.equal(
      eval("return list.nudge(1, 1)"),
      "The todo list has 1 open item and was last updated 1 turn ago."
    )
    assert.equal(
      eval("return list.nudge(3, 4)"),
      "The todo list has 3 open items and was last updated 4 turns ago."
    )
  end)

  it("names what a call changed", function()
    local changes = eval([[
      local old = {
        { content = "a", status = "pending" }, { content = "b", status = "in_progress" },
        { content = "c", status = "completed" }, { content = "gone", status = "pending" },
      }
      local new = {
        { content = "a", status = "in_progress", active_form = "Doing a" },
        { content = "b", status = "completed" },
        { content = "c", status = "pending" },
        { content = "d", status = "pending" },
      }
      return list.changes(old, new)
    ]])
    local ops = {}
    for _, change in ipairs(changes) do
      ops[#ops + 1] = change.op .. ":" .. change.content
    end
    assert.same(ops, { "started:a", "completed:b", "reopened:c", "added:d", "removed:gone" })
  end)

  it("matches items of equal content in order", function()
    local changes = eval([[
      return list.changes(
        { { content = "x", status = "completed" }, { content = "x", status = "pending" } },
        { { content = "x", status = "completed" }, { content = "x", status = "completed" } })
    ]])
    assert.equal(#changes, 1)
    assert.equal(changes[1].op, "completed")
  end)

  it("trims the text and drops an empty active form", function()
    local normal = eval([[
      return list.validate({ { content = "  pad  ", status = "pending", active_form = "   " } })
    ]])
    assert.same(normal, { { content = "pad", status = "pending" } })
  end)

  it("bounds the changes a result carries", function()
    local display = eval([[
      local new = {}
      for i = 1, 80 do new[i] = { content = "t" .. i, status = "pending" } end
      return list.display({}, new)
    ]])
    assert.equal(#display.changes, 50)
    assert.equal(display.more, 30)
    assert.equal(display.total, 80)
  end)
end)

describe("children", function()
  local AGENT = [[
    rb.agents.register("lister", {
      description = "Keeps a todo list.",
      prompt = "Keep a todo list.",
      tools = { "todo_write" },
    })
  ]]

  it("keep their own lists", function()
    local s = rb.test.session({ files = { [".rustbucket/init.lua"] = AGENT } })
    local results = s:children({
      { agent = "lister", task = "alpha", responses = { call({ todo("alpha one") }), { { text = "a done" } } } },
      {
        agent = "lister",
        task = "beta",
        responses = { call({ todo("beta one") }), call({ todo("beta one", "completed"), todo("beta two") }), { { text = "b done" } } },
      },
    })
    assert.equal(results[1].is_error, false)
    assert.equal(#results[1].emitted, 1)
    assert.same(results[1].emitted[1], { todo("alpha one") })
    assert.equal(#results[2].emitted, 2)
    assert.same(results[2].emitted[1], { todo("beta one") })
    assert.equal(results[2].emitted[2][2].content, "beta two")
    assert.equal(#s:emitted("items"), 0, "the parent's list is untouched")
  end)
end)
