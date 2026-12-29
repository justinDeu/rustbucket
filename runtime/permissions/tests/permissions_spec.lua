-- The default permission policy: the modes, what they let through and what
-- they stop.

local PLAN = {
  "rule.allow-read-file",
  "rule.allow-preview-excalidraw",
  "rule.allow-grep",
  "rule.allow-glob",
  "rule.ask-path-scope-read",
  "rule.allow-job-output",
  "rule.allow-job-kill",
  "rule.allow-ask",
  "rule.allow-list-models",
  "rule.allow-spawn",
  "rule.allow-spawn-cancel",
  "rule.allow-wait",
  "rule.allow-agent-send",
  "rule.allow-agent-sessions",
  "rule.allow-agent-message-status",
  "rule.allow-agent-transcript",
  "rule.allow-loop-cancel",
  "rule.allow-monitor-cancel",
  "rule.allow-monitor-list",
  "rule.allow-monitor-register",
  "rule.allow-read-only-shell",
  "rule.deny-unknown-shell",
  "rule.allow-plan-file",
  "rule.deny-write-in-plan",
  "rule.ask-exit-plan",
  "rule.allow-mcp-read-only",
  "rule.ask-mcp-requires-user",
  "rule.deny-web-fetch-in-plan",
  "rule.deny-web-search-in-plan",
}

local AUTO = {
  "rule.allow-read-file",
  "rule.allow-preview-excalidraw",
  "rule.allow-grep",
  "rule.allow-glob",
  "rule.allow-use-skill",
  "rule.allow-use-skill-list",
  "rule.allow-ask",
  "rule.auto-allow-write-file",
  "rule.auto-allow-edit-file",
  "rule.allow-job-output",
  "rule.allow-job-kill",
  "rule.allow-list-models",
  "rule.allow-spawn",
  "rule.allow-spawn-cancel",
  "rule.allow-wait",
  "rule.allow-agent-send",
  "rule.allow-agent-sessions",
  "rule.allow-agent-message-status",
  "rule.allow-agent-transcript",
  "rule.allow-loop-cancel",
  "rule.allow-monitor-cancel",
  "rule.allow-monitor-list",
  "rule.allow-monitor-register",
  "rule.allow-read-only-shell",
  "rule.allow-exit-plan",
  "rule.allow-mcp-read-only",
  "rule.auto-allow-read-anywhere",
  "rule.ask-path-scope-write",
  "rule.ask-mcp-requires-user",
}

local function mode(s, name)
  return s:eval("return rb.permissions.get_mode('" .. name .. "'):clone()")
end

describe("the modes", function()
  it("are plan, regular and dangerous, with the defaults the docs state", function()
    -- A session that runs in `dangerous` is an unlocked one.
    local s = rb.test.session({ mode = "dangerous" })
    assert.equal(mode(s, "plan").default, "deny")
    assert.equal(mode(s, "regular").default, "ask")
    assert.equal(mode(s, "dangerous").default, "allow")
  end)

  it("keep dangerous out of a session that was not unlocked", function()
    local s = rb.test.session()
    assert.equal(s:eval("return pcall(rb.permissions.get_mode, 'dangerous')"), false)
    local names = s:eval([[
      local names = {}
      for _, m in ipairs(rb.permissions.list_modes()) do names[#names + 1] = m.name end
      table.sort(names)
      return names
    ]])
    assert.same(names, { "auto", "plan", "regular" })
  end)

  it("mark dangerous launch-only, and a clone keeps that but not the inherited environment", function()
    local s = rb.test.session({ mode = "dangerous" })
    assert.equal(mode(s, "dangerous").launch_only, true)
    assert.equal(mode(s, "regular").launch_only, false)
    -- A clone of `regular` is a mode of its own: its processes get the
    -- strict environment unless it says otherwise.
    assert.falsy(mode(s, "regular").inherit_env)
    assert.falsy(mode(s, "dangerous").inherit_env)
  end)

  it("list the rules of plan exactly", function()
    local s = rb.test.session()
    assert.same(mode(s, "plan").rules, PLAN)
  end)

  it("keeps regular's safe reads and explicit shell checkpoint", function()
    local s = rb.test.session()
    local rules = mode(s, "regular").rules
    local at = {}
    for i, id in ipairs(rules) do at[id] = i end
    assert.truthy(at["rule.allow-read-file"], "reads run without asking")
    assert.truthy(at["rule.ask-shell"], "regular shell calls retain their explicit checkpoint")
    assert.truthy(at["rule.ask-path-scope"], "a path outside the workspace asks")
    assert.truthy(at["rule.allow-list-models"])
    assert.falsy(at["rule.deny-unknown-shell"], "regular denies nothing by default")
  end)

  it("lets a lead read the local model menu without an approval", function()
    for _, name in ipairs({ "regular", "plan", "auto" }) do
      local s = rb.test.session({ mode = name })
      local result = s:turn("list", {
        { { tool = "list_models", input = { query = "no-such-model" } } },
        { { text = "done" } },
      }, { approve = "none" })
      assert.falsy(result.tool_results[1].is_error, name)
      assert.matches(result.tool_results[1].output, '"total":0')
    end
  end)

  it("leave dangerous with one rule: MCP tools that need the user still ask", function()
    local s = rb.test.session({ mode = "dangerous" })
    assert.same(mode(s, "dangerous").rules, { "rule.ask-mcp-requires-user" })
  end)
end)

-- Auto's tier 0: what these rules settle runs without the reviewer. Nobody
-- approves anything in these specs (`approve = "none"`), so a call that
-- still asks ends denied instead.
describe("auto mode's tier 0", function()
  it("lists its rules exactly", function()
    local s = rb.test.session()
    assert.same(mode(s, "auto").rules, AUTO)
  end)

  it("runs a read-only shell command without asking", function()
    local ran
    rb.test.process.fake("ls", function(spec)
      ran = spec.command
      return { stdout = "a.txt\n" }
    end)
    local s = rb.test.session({ mode = "auto" })
    local result = s:turn("list", {
      { { tool = "shell", input = { command = "ls -la" } } },
      { { text = "done" } },
    }, { approve = "none" })
    assert.equal(ran, "ls -la", "the command ran")
    assert.equal(result.stop_reason, "end_turn")
  end)

  it("runs an edit inside the workspace without asking", function()
    local s = rb.test.session({
      mode = "auto",
      files = { ["src/x.rs"] = "fn main() {}\n" },
    })
    local result = s:turn("edit it", {
      { {
        tool = "edit_file",
        input = { path = "src/x.rs", old_string = "fn main() {}", new_string = "fn main() { ok(); }" },
      } },
      { { text = "done" } },
    }, { approve = "none" })
    assert.falsy(result.tool_results[1].is_error, "the edit ran")
    assert.equal(result.stop_reason, "end_turn")
  end)

  it("runs exit_plan, which says it did nothing outside plan mode", function()
    local s = rb.test.session({ mode = "auto" })
    local result = s:turn("finish", {
      { { tool = "exit_plan", input = { plan = "do the thing" } } },
      { { text = "done" } },
    }, { approve = "none" })
    assert.equal(result.stop_reason, "end_turn", "no card asked")
    assert.matches(result.tool_results[1].output, "exit_plan did nothing")
  end)

  it("still asks for a write to package.json", function()
    local s = rb.test.session({
      mode = "auto",
      files = { ["package.json"] = "{ }\n" },
    })
    local result = s:turn("edit it", {
      { {
        tool = "edit_file",
        input = { path = "package.json", old_string = "{ }", new_string = '{ "x": 1 }' },
      } },
      { { text = "done" } },
    }, { approve = "none" })
    assert.equal(result.tool_results[1].is_error, true)
    assert.matches(result.tool_results[1].output, "denied by the user")
    assert.equal(result.stop_reason, "denied")
  end)

  it("still asks for a write outside the workspace", function()
    local s = rb.test.session({ mode = "auto" })
    local result = s:turn("edit it", {
      { {
        tool = "edit_file",
        input = { path = "../outside.rs", old_string = "a", new_string = "b" },
      } },
      { { text = "done" } },
    }, { approve = "none" })
    assert.equal(result.tool_results[1].is_error, true)
    assert.matches(result.tool_results[1].output, "outside the workspace")
    assert.equal(result.stop_reason, "denied")
  end)

  it("reads outside the workspace without asking, unless the deny list covers it", function()
    local s = rb.test.session({ mode = "auto" })
    local result = s:turn("read it", {
      { { tool = "read_file", input = { path = "../outside.txt" } } },
      { { text = "done" } },
    }, { approve = "none" })
    assert.equal(result.stop_reason, "end_turn", "a read anywhere runs with no card")

    local home = os.getenv("HOME") or ""
    if home ~= "" then
      local denied = s:turn("read the key", {
        { { tool = "read_file", input = { path = home .. "/.ssh/id_ed25519" } } },
        { { text = "done" } },
      }, { approve = "none" })
      assert.equal(denied.stop_reason, "denied", "the shipped deny list covers ~/.ssh")
      assert.matches(denied.tool_results[1].output, "outside the workspace")
    end
  end)

  it("still asks for a write to .git/config", function()
    local s = rb.test.session({
      mode = "auto",
      git = true,
    })
    local result = s:turn("edit it", {
      { {
        tool = "edit_file",
        input = { path = ".git/config", old_string = "[core]", new_string = "[core]\n\tfoo = bar" },
      } },
      { { text = "done" } },
    }, { approve = "none" })
    assert.equal(result.tool_results[1].is_error, true)
    assert.matches(result.tool_results[1].output, "denied by the user")
    assert.equal(result.stop_reason, "denied")
  end)
end)

describe("the read-only shell catalog", function()
  it("registers its entries, each tagged read-only and naming a program", function()
    local s = rb.test.session()
    local n = s:eval([[
      local entries = require("rb.permissions.read_only_shell").entries
      local count = 0
      for id, spec in pairs(entries) do
        assert(type(id) == "string" and id ~= "", "an entry has an id")
        assert(spec.match and spec.match.command and spec.match.command.program, id .. " names a program")
        local tagged = {}
        for _, tag in ipairs(spec.tags) do tagged[tag] = true end
        assert(tagged["effect.read_only"], id .. " is tagged effect.read_only")
        count = count + 1
      end
      return count
    ]])
    assert.truthy(n > 50, "the catalog has " .. tostring(n) .. " entries")
  end)

  it("registers every entry with the engine", function()
    local s = rb.test.session()
    local registered = {}
    for _, id in ipairs(s:classifiers()) do registered[id] = true end
    local ids = s:eval([[
      local out = {}
      for id in pairs(require("rb.permissions.read_only_shell").entries) do out[#out + 1] = id end
      table.sort(out)
      return out
    ]])
    assert.truthy(#ids > 50, "the catalog has entries")
    for _, id in ipairs(ids) do
      assert.truthy(registered[id], id .. " is in the engine's classifier list")
    end
  end)

  it("lets plan mode run a read-only command without asking", function()
    local ran
    rb.test.process.fake("ls", function(spec)
      ran = spec.command
      return { stdout = "a.txt\n" }
    end)
    local s = rb.test.session({ mode = "plan" })
    local result = s:turn("list", {
      { { tool = "shell", input = { command = "ls -la" } } },
      { { text = "done" } },
    }, { approve = "none" })
    assert.equal(ran, "ls -la")
    assert.matches(result.tool_results[1].output, "a.txt")
    assert.equal(result.stop_reason, "end_turn", "nothing asked, so nothing was denied")
  end)

  it("denies a command plan mode does not know", function()
    local ran = false
    rb.test.process.fake("curl", function()
      ran = true
      return { stdout = "" }
    end)
    local s = rb.test.session({ mode = "plan" })
    local result = s:turn("fetch", {
      { { tool = "shell", input = { command = "curl example.org" } } },
      { { text = "done" } },
    })
    assert.falsy(ran, "the command never started")
    assert.equal(result.tool_results[1].is_error, true)
  end)

  it("asks in regular mode, and runs the command once approved", function()
    local ran = 0
    rb.test.process.fake("touch", function()
      ran = ran + 1
      return {}
    end)
    local s = rb.test.session({ mode = "regular" })
    local denied = s:turn("make it", {
      { { tool = "shell", input = { command = "touch x" } } },
      { { text = "done" } },
    }, { approve = "none" })
    assert.equal(denied.stop_reason, "denied")
    assert.equal(ran, 0)
    s:turn("make it", {
      { { tool = "shell", input = { command = "touch x" } } },
      { { text = "done" } },
    })
    assert.equal(ran, 1)
  end)
end)

describe("a user's own rule", function()
  it("patches a default mode and wins over the plugin's rules", function()
    rb.test.process.fake("touch", function() return {} end)
    local s = rb.test.session({
      mode = "dangerous",
      files = {
        -- The plugins register the modes after this file runs: the change
        -- is recorded and applies once they have.
        [".rustbucket/init.lua"] = [[
          rb.permissions.get_mode("dangerous"):deny({
            id = "project.deny-touch",
            reason = "no touching",
            when = { command = { program = "touch" } },
          })
        ]],
      },
    })
    local result = s:turn("make it", {
      { { tool = "shell", input = { command = "touch x" } } },
      { { text = "done" } },
    })
    assert.equal(result.tool_results[1].is_error, true)
    assert.matches(result.tool_results[1].output, "no touching")
  end)
end)

-- These need the grants of `shipped-plugins.md` 2: the engine does not
-- enforce `permission_allow` yet, so a plugin without it registers whatever it
-- likes. They become real specs when it does.
describe("tag ownership and disable rules", function()
  pending("a plugin without permission_allow cannot tag a command effect.read_only")
  pending("the same plugin with the grant registers it and the override is listed")
  pending("a plugin without the grant cannot disable rule.deny-unknown-shell")
  pending("disabling an id nobody registered is an error")
  pending("disabling rule.allow-grep needs no grant")
end)
