-- The default agents, team templates and pipelines.

local AGENTS = {
  "executor", "explore", "fork", "general", "planner", "quick_task", "reviewer", "verifier", "writer",
}
local TEMPLATES = { "implementation", "research-plan", "review-only", "solo" }
local PIPELINES = { "explore-plan", "implementation-review", "parallel-review" }

local AGENT_NAMES = "(function() local n = {} for _, a in ipairs(rb.agents.list()) do n[#n + 1] = a.name end return n end)()"

local function names(s, expr)
  local out = s:eval("local n = " .. expr .. " table.sort(n) return n")
  return out
end

describe("the catalog", function()
  it("holds the bundled agents", function()
    local s = rb.test.session()
    assert.same(names(s, AGENT_NAMES), AGENTS)
  end)

  it("holds the team templates and the pipelines", function()
    local s = rb.test.session()
    assert.same(names(s, "rb.team_template.names()"), TEMPLATES)
    assert.same(names(s, "rb.pipeline.names()"), PIPELINES)
  end)

  it("validates as a graph: every name exists and no pipeline waits in a circle", function()
    local s = rb.test.session()
    assert.equal(s:validate_agents(), nil)
  end)

  it("fails that validation when a user's template names an agent nobody defined", function()
    local s = rb.test.session({
      files = {
        [".rustbucket/init.lua"] = [[
          rb.team_template.register("ghosts", {
            members = { { agent = "no_such_agent" } },
            policy = { concurrency = 1, failure = "fail_fast", shared_context = true },
          })
        ]],
      },
    })
    assert.matches(s:validate_agents(), "unknown agent no_such_agent")
  end)

  it("gives every agent tools that exist in the built-in set", function()
    local s = rb.test.session()
    local offered = {}
    for _, tool in ipairs(s:tools()) do offered[tool.name] = true end
    for _, name in ipairs(AGENTS) do
      if name ~= "fork" then
        local agent = s:eval("return rb.agents.get('" .. name .. "')")
        if name == "general" or name == "executor" or name == "quick_task" then
          assert.equal(agent.tools, "*", name)
        else
          local skills = false
          for _, tool in ipairs(agent.tools) do
            assert.truthy(offered[tool], name .. " names " .. tool .. ", which no session offers")
            if tool == "use_skill" then skills = true end
          end
          assert.truthy(skills, name)
        end
      end
    end
  end)

  it("registers the fork with its parent's shape and nothing of its own", function()
    local s = rb.test.session()
    local agent = s:eval("return rb.agents.get('fork')")
    assert.equal(agent.context, "fork")
    assert.equal(agent.prompt, "")
    assert.same(agent.tools, {})
    assert.same(agent.model, {})
  end)

  it("inherits the parent mode and veto for all task roles", function()
    local s = rb.test.session()
    for _, name in ipairs({ "general", "explore", "planner", "reviewer", "executor", "verifier", "writer", "quick_task" }) do
      local agent = s:eval("return rb.agents.get('" .. name .. "')")
      assert.equal(agent.permission.mode, nil, name)
      assert.equal(agent.permission.combine_with_parent, "veto", name)
      assert.equal(agent.permission.approvals, "bubble", name)
    end
  end)

  it("names only agents that exist in its team templates and pipelines", function()
    local s = rb.test.session()
    local missing = s:eval([[
      local known = {}
      for _, agent in ipairs(rb.agents.list()) do known[agent.name] = true end
      local missing = {}
      for _, name in ipairs(rb.team_template.names()) do
        for _, member in ipairs(rb.team_template.get(name).members or {}) do
          if not known[member.agent] then missing[#missing + 1] = name .. ":" .. member.agent end
        end
      end
      return missing
    ]])
    assert.same(missing, {})
  end)
end)

describe("spawning", function()
  it("runs an agent from the catalog as a child with its own prompt", function()
    local s = rb.test.session()
    local results = s:children({
      { agent = "explore", task = "find the config", responses = { { { text = "src/config.rs" } } } },
    })
    assert.equal(results[1].output, "src/config.rs")
    local system = results[1].requests[1].system
    local text = {}
    for _, block in ipairs(system) do text[#text + 1] = block.text end
    assert.matches(table.concat(text, "\n"), "You map the codebase")
  end)

  it("gives general workers skills, web fetch and editing tools", function()
    local s = rb.test.session()
    for _, name in ipairs({ "general", "executor", "quick_task" }) do
      local results = s:children({
        { agent = name, task = "work", responses = { { { text = "ok" } } } },
      })
      local offered = {}
      for _, tool in ipairs(results[1].requests[1].tools) do offered[tool.name] = true end
      for _, tool in ipairs({ "use_skill", "web_fetch", "edit_file", "shell", "job_output" }) do
        assert.truthy(offered[tool], name .. " missing " .. tool)
      end
      assert.falsy(offered.spawn_cancel)
    end
  end)

  it("gives an explore child only the tools its definition lists", function()
    local s = rb.test.session()
    local results = s:children({
      { agent = "explore", task = "look", responses = { { { text = "ok" } } } },
    })
    local offered = {}
    for _, tool in ipairs(results[1].requests[1].tools) do offered[tool.name] = true end
    assert.truthy(offered.use_skill)
    assert.truthy(offered.read_file)
    assert.truthy(offered.grep)
    assert.falsy(offered.write_file)
    assert.falsy(offered.edit_file)
  end)

  it("keeps two parallel children apart", function()
    local s = rb.test.session()
    local results = s:children({
      { agent = "explore", task = "check alpha", responses = { { { text = "alpha ok" } } } },
      { agent = "planner", task = "check beta", responses = { { { text = "beta ok" } } } },
    })
    assert.equal(results[1].output, "alpha ok")
    assert.equal(results[2].output, "beta ok")
    assert.equal(#results[1].requests, 1)
    assert.equal(#results[2].requests, 1)
    assert.truthy(results[1].session_id ~= results[2].session_id)
  end)
end)

-- These need `agent_patch` (shipped-plugins 4): the engine lets any plugin
-- patch any agent today.
describe("who may patch an agent", function()
  pending("a plugin without agent_patch cannot patch executor")
  pending("two plugins holding agent_patch for executor and both patching its tools fail with one error naming both")
end)

-- T3: a child spawned with an `output_schema` answers a recorded object.
describe("schema results", function()
  local SCHEMA = [[
    {
      type = "object",
      properties = {
        summary = { type = "string" },
        findings = {
          type = "array",
          items = {
            type = "object",
            properties = { path = { type = "string" }, text = { type = "string" } },
            required = { "path", "text" },
          },
        },
      },
      required = { "summary", "findings" },
    }
  ]]
  local AGENT = [[
    rb.agents.register("recorder", {
      description = "Records its answer as an object.",
      prompt = "Record the findings.",
      tools = {},
      output_schema = ]] .. SCHEMA .. [[,
    })
  ]]
  local RECORDED = { summary = "clean", findings = { { path = "a.rs", text = "unused import" } } }

  it("answers the recorded object and hands it to agent.finish", function()
    local s = rb.test.session({
      files = {
        [".rustbucket/init.lua"] = AGENT .. [[
          rb.on("agent.finish", function(ctx)
            _G.FINISHED = { agent = ctx.agent, status = ctx.status, result = ctx.result }
          end)
        ]],
      },
    })
    local results = s:children({
      {
        agent = "recorder",
        task = "record the walk",
        responses = { { { tool = "submit_result", input = RECORDED } } },
      },
    })
    local run = results[1]
    assert.equal(run.status, "completed")
    assert.same(run.result, RECORDED)
    -- The submit ended the child's turn: one request, and it offered the tool.
    assert.equal(#run.requests, 1)
    local offered = {}
    for _, tool in ipairs(run.requests[1].tools) do offered[tool.name] = true end
    assert.truthy(offered.submit_result)
    local finished = s:eval("return _G.FINISHED")
    assert.equal(finished.agent, "recorder")
    assert.equal(finished.status, "ok")
    assert.same(finished.result, RECORDED)
  end)

  it("returns the recorded object from rb.spawn.run as a table", function()
    local s = rb.test.session({
      files = {
        [".rustbucket/init.lua"] = [[
          rb.agents.register("recorder", {
            description = "Records its answer as an object.",
            prompt = "Record the findings.",
            tools = {},
            output_schema = {
              type = "object",
              properties = { summary = { type = "string" } },
              required = { "summary" },
            },
          })
          rb.tools.register({
            name = "hand_over",
            description = "Run the recorder and hand its object back.",
            input_schema = { type = "object", properties = {}, additionalProperties = false },
            permission = { category = "read" },
            run = function()
              local r = rb.spawn.run("recorder", "record the walk")
              return r.result.summary .. "|" .. tostring(r.is_error) .. "|" .. (r.text == "" and "no prose" or r.text)
            end,
          })
        ]],
      },
    })
    s:script_child("record the walk", {
      { { tool = "submit_result", input = { summary = "tidy" } } },
    })
    local out = s:turn("go", {
      { { tool = "hand_over", input = {} } },
      { { text = "done" } },
    }, { approve = "all" })
    local hand_over
    for _, block in ipairs(out.tool_results) do
      if block.tool_name == "hand_over" then hand_over = block end
    end
    assert.truthy(hand_over, "the hand_over tool ran")
    assert.equal(hand_over.is_error, false)
    assert.equal(hand_over.output, "tidy|false|no prose")
  end)

  it("fails a child that never records one, after one nudge", function()
    local s = rb.test.session({ files = { [".rustbucket/init.lua"] = AGENT } })
    local results = s:children({
      {
        agent = "recorder",
        task = "record the walk",
        responses = { { { text = "nothing to say" } }, { { text = "still nothing" } } },
      },
    })
    local run = results[1]
    assert.equal(run.status, "failed")
    assert.equal(run.result, nil)
    assert.equal(run.output, "still nothing")
    assert.equal(#run.requests, 2, "the original turn and the one nudge")
    -- The nudge asks for the tool by name.
    local asked = false
    for _, message in ipairs(run.requests[2].messages) do
      for _, block in ipairs(message.content) do
        if block.text and block.text:find("submit_result", 1, true) then asked = true end
      end
    end
    assert.truthy(asked, "the follow-up names submit_result")
  end)
end)
