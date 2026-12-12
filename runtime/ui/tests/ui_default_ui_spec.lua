-- The default terminal UI as a user meets it: what it draws from the
-- daemon's state, what its commands send, what its keys do.

describe("agent focus labels", function()
  it("guards explicit titles as well as task fallbacks", function()
    local u = rb.test.ui()
    for _, title in ipairs({ "api_key=secret", "https://secret.invalid", "/private/token" }) do
      assert.same("Inspect parser", u:eval(string.format(
        "return require('rb.ui.agent_focus').name(%q, 'Inspect parser')", title)))
      assert.same("Agent task", u:eval(string.format(
        "return require('rb.ui.agent_focus').name(%q, 'api_key=secret')", title)))
    end
    assert.same("Review auth", u:eval([[return require('rb.ui.agent_focus').name(
      'Review auth api_key=secret', 'other')]]))
    assert.same("Review auth", u:eval(string.format(
      "return require('rb.ui.agent_focus').name(%q, 'other')", "Review auth bad\u{202e}name")))
    assert.same("fine", u:eval(string.format(
      "return require('rb.ui.agent_focus').name(%q, 'fine')", "bad\u{202e}name")))
    assert.same("Review authentication flow", u:eval([[return require('rb.ui.agent_focus').name(
      'Review authentication flow', 'other')]]))
    assert.same("Inspect parser", u:eval([[return require('rb.ui.agent_focus').name(
      nil, 'Inspect parser api_key=secret')]]))
    assert.same("Agent task", u:eval([[return require('rb.ui.agent_focus').name(
      nil, 'api_key=secret')]]))
  end)
end)

local function message(role, text, id)
  return {
    id = id or ("m-" .. text),
    role = role,
    created_at = 1,
    content = { { type = "text", text = text } },
  }
end

local function joined(rows)
  return table.concat(rows, "\n")
end

-- The first sent request of a kind, or nil.
local function request(sent, kind)
  for _, one in ipairs(sent) do
    if one[kind] then return one[kind] end
  end
end

describe("the transcript", function()
  it("keeps live reasoning summaries on separate rows as deltas arrive", function()
    for _, width in ipairs({ 80, 160 }) do
      -- Thinking draws as one line by default (thinking_ui_spec.lua); the
      -- open form is where the rows can glue together.
      local u = rb.test.ui({
        size = { width = width, height = 30 },
        files = { ["init.lua"] = "rb.opt.ui.transcript.roles = { thinking = { collapsed = false } }" },
      })
      u:receive({ AssistantThinkingDelta = { text = "**First summary**" } })
      assert.matches(joined(u:text()), "First summary")
      u:receive({ AssistantThinkingDelta = { text = "\n\n**Second summary**" } })
      local first, second
      for index, line in ipairs(u:text()) do
        if line:find("First summary", 1, true) then first = index end
        if line:find("Second summary", 1, true) then second = index end
        assert.falsy(line:find("First summary", 1, true) and line:find("Second summary", 1, true),
          "reasoning summaries must not be glued onto one row")
      end
      assert.truthy(first, "the first streamed summary remains visible")
      assert.truthy(second, "the second streamed summary is visible")
      assert.truthy(first < second, "the second summary follows the first")
    end
  end)

  it("shows what the user and the model said", function()
    local u = rb.test.ui()
    u:receive({ MessageAdded = { message = message("User", "fix the build") } })
    u:receive({ MessageAdded = { message = message("Assistant", "the build is fixed") } })
    local screen = joined(u:text())
    assert.matches(screen, "fix the build")
    assert.matches(screen, "the build is fixed")
  end)

  it("renders against a state table without a daemon", function()
    local u = rb.test.ui()
    local tree = u:render("transcript", {
      transcript = { messages = { message("User", "hello there") } },
    })
    assert.truthy(tree, "the panel returns a tree")
    assert.matches(joined(u:text("transcript", {
      transcript = { messages = { message("User", "hello there") } },
    })), "hello there")
  end)
end)

describe("a note", function()
  local function note(blocks)
    return { id = "n-1", role = "Note", created_at = 1, content = blocks }
  end

  local function reminder(fields)
    local block = {
      type = "reminder",
      source = "core",
      kind = "job",
      key = "core.job-3",
      text = "A background command has finished.",
    }
    for key, value in pairs(fields or {}) do block[key] = value end
    return block
  end

  it("draws one card per reminder with its kind and its source", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:receive({ MessageAdded = { message = note({
      reminder(),
      reminder({ kind = "todo", source = "plugin:todo", key = "todo.list", text = "two items open" }),
    }) } })
    local screen = joined(u:text())
    assert.matches(screen, "◇ job · core")
    assert.matches(screen, "A background command has finished%.")
    assert.matches(screen, "◇ todo · plugin:todo")
    assert.matches(screen, "two items open")
  end)

  it("names the call it concerns and marks text it does not trust", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:receive({ MessageAdded = { message = note({
      reminder({ attach = "call_7", untrusted = true, lifetime = "cleared" }),
    }) } })
    local screen = joined(u:text())
    assert.matches(screen, "on call_7")
    assert.matches(screen, "untrusted")
    assert.matches(screen, "this turn only")
  end)

  it("shows the start of a long text and counts the rest", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:receive({ MessageAdded = { message = note({
      reminder({ text = "one\ntwo\nthree\nfour\nfive\nsix" }),
    }) } })
    local screen = joined(u:text())
    assert.matches(screen, "four")
    assert.falsy(screen:find("five", 1, true), "only the first four lines show")
    assert.matches(screen, "2 more lines")
  end)

  it("marks a tool result a hook changed with the hooks that did", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:receive({ MessageAdded = { message = {
      id = "a-1",
      role = "Assistant",
      created_at = 1,
      content = { { type = "tool_use", id = "t-1", name = "shell", input = { command = "ls" } } },
    } } })
    u:receive({ MessageAdded = { message = {
      id = "r-1",
      role = "Tool",
      created_at = 2,
      content = { {
        type = "tool_result",
        tool_use_id = "t-1",
        tool_name = "shell",
        output = "a.txt",
        is_error = false,
        modified_by = { "user:tool.result:1", "plugin:redact:1" },
      } },
    } } })
    local screen = joined(u:text())
    assert.matches(screen, "changed by user:tool%.result:1,")
    assert.matches(screen, "plugin:redact:1")
  end)

  it("leaves a result no hook touched unmarked", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    u:receive({ MessageAdded = { message = {
      id = "a-1",
      role = "Assistant",
      created_at = 1,
      content = { { type = "tool_use", id = "t-1", name = "shell", input = { command = "ls" } } },
    } } })
    u:receive({ MessageAdded = { message = {
      id = "r-1",
      role = "Tool",
      created_at = 2,
      content = { {
        type = "tool_result", tool_use_id = "t-1", tool_name = "shell", output = "a.txt", is_error = false,
      } },
    } } })
    local screen = joined(u:text())
    assert.matches(screen, "a%.txt")
    assert.falsy(screen:find("changed by", 1, true))
  end)
end)

describe("the welcome screen", function()
  it("offers provider setup before an unconfigured first request", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    local screen = joined(u:text("transcript", {
      provider = { current = "" }, transcript = { messages = {} },
    }))
    assert.matches(screen, "No provider is active")
    assert.matches(screen, "/providers")
    assert.falsy(screen:find("Ask for a change", 1, true))
  end)

  it("invites work and explains Auto when a provider is selected", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    local screen = joined(u:text("transcript", {
      provider = { current = "test" }, permission = { current_mode = "auto" },
      transcript = { messages = {} },
    }))
    assert.matches(screen, "Ask for a change")
    assert.matches(screen, "Auto mode")
    assert.falsy(screen:find("No provider is active", 1, true))
  end)
end)

describe("the statusline", function()
  it("shows the mode only when it is not insert", function()
    local u = rb.test.ui({ size = { width = 120, height = 24 } })
    assert.falsy(u:statusline():find("INSERT", 1, true))
    u:press("<C-f>")
    assert.matches(table.concat(u:text(), "\n"), "SEARCH")
  end)

  it("shows the model from the state, and the provider as a segment of its own", function()
    local u = rb.test.ui({ size = { width = 160, height = 24 } })
    local line = u:statusline({
      provider = { current = "zai-coding" },
      model = { current = "glm-4.7" },
    })
    assert.falsy(line:find("zai-coding", 1, true))
    assert.matches(line, "glm%-4%.7")
  end)

  it("says when the config changed and a restart applies it", function()
    local u = rb.test.ui({ size = { width = 160, height = 24 } })
    local stale = u:eval([[
      return rb.ui.statusline.segment_render("config_stale", {
        diagnostics = {
          { kind = "config_stale", severity = "info", message = "config changed: restart to apply UI changes" },
        },
      })
    ]])
    assert.equal(stale.text, "config changed: restart to apply UI changes")
    local clean = u:eval([[
      return rb.ui.statusline.segment_render("config_stale", { diagnostics = {} }) == nil
    ]])
    assert.equal(clean, true)
  end)
end)

describe("commands", function()
  it("sends the whole title of /rename as one request", function()
    local u = rb.test.ui()
    u:command("/rename Release prep for v2")
    local sent = u:sent()
    assert.equal(#sent, 1)
    assert.equal(sent[1].RenameSession.title, "Release prep for v2")
    assert.equal(sent[1].RenameSession.session_id, "s-1")
  end)

  it("sends the mode /mode names", function()
    local u = rb.test.ui()
    u:command("/mode plan")
    local set = request(u:sent(), "SetPermissionMode")
    assert.truthy(set, "a SetPermissionMode went out")
    assert.equal(set.mode, "plan")
    assert.equal(set.session_id, "s-1")
  end)

  it("opens help locally and sends nothing", function()
    local u = rb.test.ui()
    u:command("/help")
    assert.equal(#u:sent(), 0)
    assert.matches(joined(u:text()), "[Hh]elp")
  end)

  it("answers prose after a command that takes no arguments with its usage and sends nothing", function()
    local u = rb.test.ui()
    u:command("/help me please")
    assert.equal(#u:sent(), 0)
    local text = joined(u:text())
    assert.matches(text, "/help takes no arguments")
    assert.matches(text, "usage: /help")
  end)

  it("sends an absolute path followed by prose as a message", function()
    local u = rb.test.ui()
    u:command("/foo/bar/baz is a file that you should read")
    local sent = u:sent()
    assert.equal(#sent, 1)
    assert.equal(sent[1].SubmitInput.content, "/foo/bar/baz is a file that you should read")
  end)
end)

describe("/usage", function()
  local function report(u, providers, index, epoch)
    local sent = u:sent()
    local id = sent[index or #sent].ListProviderUsage.request_id
    u:receive({ ProviderUsageList = { session_id = "s-1", request_id = id, epoch = epoch or 0, providers = providers } })
  end

  it("shows a tab per provider with a gauge per window, including an unsupported one", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    u:command("/usage")
    assert.truthy(request(u:sent(), "ListProviderUsage"))
    report(u, {
      alpha = { state = "available", detail = {
        five_hour = { percent_left = 42, limit_window_seconds = 10800 },
        weekly = { percent_left = 80 },
      } },
      beta = { state = "unsupported" },
    })
    local screen = joined(u:text())
    assert.matches(screen, "usage")
    assert.matches(screen, "alpha")
    assert.matches(screen, "beta")
    assert.matches(screen, "primary%s+━")
    assert.matches(screen, "3h window")
    assert.matches(screen, "42%% remaining")
    assert.matches(screen, "weekly%s+━")
    assert.matches(screen, "80%% remaining")
    u:press("l")
    screen = joined(u:text())
    assert.matches(screen, "Usage not supported")
    assert.falsy(screen:find("42% remaining", 1, true))
    u:press("l")
    assert.matches(joined(u:text()), "42%% remaining")
    u:press("<S-Tab>")
    assert.matches(joined(u:text()), "Usage not supported")
    u:press("1")
    assert.matches(joined(u:text()), "42%% remaining")
  end)

  it("keeps the tab while refreshing and marks the old report stale", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    u:command("/usage")
    report(u, { alpha = { state = "absent" }, beta = { state = "error", detail = "timeout" } })
    u:press("l")
    assert.matches(joined(u:text()), "Error: timeout")
    u:press("r")
    assert.equal(#u:sent(), 2)
    local screen = joined(u:text())
    assert.matches(screen, "Loading provider usage")
    assert.matches(screen, "stale")
    assert.matches(screen, "Error: timeout")
    report(u, { alpha = { state = "absent" }, beta = { state = "unsupported" } }, 2)
    screen = joined(u:text())
    assert.matches(screen, "Usage not supported")
    assert.falsy(screen:find("Loading provider usage", 1, true))
    u:press("r")
    assert.equal(#u:sent(), 3)
    report(u, { beta = { state = "absent" } }, 2)
    screen = joined(u:text())
    assert.matches(screen, "Loading provider usage")
    assert.matches(screen, "Usage not supported")
    report(u, { beta = { state = "absent" } }, 3)
    assert.falsy(joined(u:text()):find("Loading provider usage", 1, true))
  end)

  it("invalidates an observed registration or sign-in and rejects its old reply", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    u:command("/usage")
    report(u, { alpha = { state = "absent" } })
    u:press("r")
    u:receive({ ProviderUsageInvalidated = { epoch = 1 } })
    report(u, { alpha = { state = "available", detail = {} } }, 2, 0)
    local screen = joined(u:text())
    assert.matches(screen, "Loading provider usage")
    assert.falsy(screen:find("not reported", 1, true))
    u:press("r")
    report(u, { alpha = { state = "unsupported" } }, 3, 1)
    screen = joined(u:text())
    assert.matches(screen, "Usage not supported")
    assert.falsy(screen:find("Loading provider usage", 1, true))
  end)

  it("says what a provider did not send instead of inventing it", function()
    local u = rb.test.ui({ size = { width = 60, height = 30 } })
    u:command("/usage")
    report(u, { alpha = { state = "available", detail = {
      five_hour = { reset_at_ms = 1893456000000 }, weekly = {},
    } } })
    local screen = joined(u:text())
    assert.matches(screen, "percentage unknown")
    assert.matches(screen, "2030%-01%-01")
    assert.matches(screen, "UTC")
    assert.matches(screen, "reset unknown")
    assert.falsy(screen:find("0% remaining", 1, true))
  end)

  it("opens once and closes on q", function()
    local u = rb.test.ui({ size = { width = 90, height = 30 } })
    u:command("/usage")
    u:command("/usage")
    assert.equal(u:eval("return #rb.ui.win.list()"), 1)
    u:press("q")
    assert.equal(u:eval("return #rb.ui.win.list()"), 0)
  end)
end)

describe("typing", function()
  it("sends a message with Enter", function()
    local u = rb.test.ui()
    u:press("hello")
    u:press("<Enter>")
    local sent = u:sent()
    assert.equal(#sent, 1)
    assert.equal(sent[1].SubmitInput.content, "hello")
    assert.equal(sent[1].SubmitInput.session_id, "s-1")
  end)

  it("opens the command palette with Ctrl-P", function()
    local u = rb.test.ui()
    u:press("<C-p>")
    assert.matches(joined(u:text()), "Commands")
  end)
end)

describe("an approval", function()
  local function ask(u)
    u:receive({
      BatchApprovalRequested = {
        session_id = "s-1",
        items = { {
          approval_id = "ap-1",
          tool_name = "shell",
          args = { command = "rm -rf build" },
          reason = "needs approval",
          mode = "regular",
          matched_rules = { "rule.ask-shell" },
        } },
        held_allow = {},
      },
    })
  end

  it("shows the command and waits for the user", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    ask(u)
    assert.matches(joined(u:text()), "rm %-rf build")
    assert.equal(#u:sent(), 0, "nothing is answered for the user")
  end)

  it("sends the approval when the user presses y", function()
    local u = rb.test.ui()
    ask(u)
    u:press("y")
    local answer = request(u:sent(), "BatchApprovalResponse")
    assert.truthy(answer, "the answer went out")
    assert.equal(answer.session_id, "s-1")
    assert.equal(answer.decisions["ap-1"].approved, true)
    assert.equal(answer.decisions["ap-1"].scope, "once")
  end)

  it("sends the approval for the session when the user presses s", function()
    local u = rb.test.ui()
    ask(u)
    u:press("s")
    local answer = request(u:sent(), "BatchApprovalResponse")
    assert.equal(answer.decisions["ap-1"].approved, true)
    assert.equal(answer.decisions["ap-1"].scope, "session")
  end)

  it("sends a denial when the user presses n", function()
    local u = rb.test.ui()
    ask(u)
    u:press("n")
    local answer = request(u:sent(), "BatchApprovalResponse")
    assert.equal(answer.decisions["ap-1"].approved, false)
  end)
end)

describe("the UI's own diagnostics", function()
  it("load clean", function()
    local u = rb.test.ui()
    assert.same(u:diagnostics(), {})
  end)
end)

-- These need what other items bring: `u:refused()` and the client authority
-- of plugins 6.7, `/plugins`, `/prompt` and `/health`.
describe("what the design adds", function()
  pending("a plugin without ui_control cannot run an approval action: u:refused lists it and nothing is sent")
  pending("/plugins lists the plugin set and /prompt the prompt report")
end)

describe("a tool with its own card", function()
  local function tool_pair(name, output, id)
    id = id or "t-1"
    return {
      { MessageAdded = { message = {
        id = "a-" .. id,
        role = "Assistant",
        created_at = 1,
        content = { { type = "tool_use", id = id, name = name, input = { word = "hi" } } },
      } } },
      { MessageAdded = { message = {
        id = "r-" .. id,
        role = "Tool",
        created_at = 2,
        content = { { type = "tool_result", tool_use_id = id, tool_name = name, output = output, is_error = false } },
      } } },
    }
  end

  local function ui_with(card)
    return rb.test.ui({
      size = { width = 100, height = 30 },
      files = { ["init.lua"] = 'rb.ui.hook.set("tool.call", ' .. card .. ', { key = "greet" })' },
    })
  end

  it("draws the card the hook made, with the result, and no second card for the result", function()
    local u = ui_with([[function(vm)
      return { kind = "text", text = "greeting " .. vm.input.word .. " got " .. tostring(vm.result and vm.result.text) }
    end]])
    for _, event in ipairs(tool_pair("greet", "RESULT-LINE")) do u:receive(event) end
    local screen = joined(u:text())
    assert.matches(screen, "greeting hi got RESULT%-LINE")
    assert.falsy(screen:find("● ", 1, true), "no generic header")
  end)

  it("falls back to the generic cards when the function raises", function()
    local u = ui_with("function() error('boom') end")
    for _, event in ipairs(tool_pair("greet", "RESULT-LINE")) do u:receive(event) end
    local screen = joined(u:text())
    assert.matches(screen, "RESULT%-LINE")
    assert.matches(screen, "Greet")
  end)

  it("falls back when the function returns nothing, and does not disable the generic card for other tools", function()
    local u = ui_with("function() return nil end")
    for _, event in ipairs(tool_pair("greet", "FIRST")) do u:receive(event) end
    for _, event in ipairs(tool_pair("shell", "SECOND", "t-2")) do u:receive(event) end
    local screen = joined(u:text())
    assert.matches(screen, "FIRST")
    assert.matches(screen, "SECOND")
  end)
end)
