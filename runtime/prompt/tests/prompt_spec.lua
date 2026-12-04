-- The prompt component: the core sections it defines, the text of each
-- module, and /compact.

local function texts(s)
  local out = {}
  for _, row in ipairs(s:prompt().texts) do
    out[row.id] = row.text
  end
  return out
end

local function ids(s)
  local out = {}
  for _, row in ipairs(s:prompt().sections) do
    if row.omitted == nil then
      out[#out + 1] = row.id
    end
  end
  return out
end

describe("the core sections", function()
  it("are the base prompt in order, then what notes are, then the env block", function()
    local s = rb.test.session()
    local got = ids(s)
    assert.equal(got[1], "core.base.identity")
    assert.equal(got[8], "core.base.communicating")
    assert.equal(got[9], "core.reminders")
    assert.equal(got[#got], "core.env")
  end)

  it("name the harness in place of the placeholder", function()
    local s = rb.test.session()
    local identity = texts(s)["core.base.identity"]
    local harness = s:eval("return rb.prompt.harness()")
    assert.truthy(identity:find("^You are " .. harness .. ", a coding agent%."))
    assert.falsy(identity:find("{{", 1, true))
  end)

  it("give way to the options", function()
    local s = rb.test.session({ opts = { prompt = { remove = { "core.base.delegating" } } } })
    for _, id in ipairs(ids(s)) do
      assert.truthy(id ~= "core.base.delegating", id)
    end
  end)
end)

describe("the env block", function()
  it("says what the facts hold and that it goes stale", function()
    local s = rb.test.session()
    local text = s:eval([[
      local env = require("rb.prompt.env")
      local text = env.render({
        cwd = "/w",
        platform = "linux",
        arch = "x86_64",
        os_version = "Linux 6.19",
        is_git = true,
        git_branch = "main",
        is_worktree = true,
        date = "2026-11-08",
      })
      return { text = text, stale = env.STALE, worktree = env.WORKTREE }
    ]])
    assert.equal(
      text.text,
      table.concat({
        "<env>",
        "Working directory: /w",
        "Platform: linux",
        "Architecture: x86_64",
        "OS Version: Linux 6.19",
        "Is git repo: Yes",
        "Git branch: main",
        "Today's date: 2026-11-08",
        "</env>",
        text.stale,
        text.worktree,
      }, "\n")
    )
  end)

  it("leaves out a fact that is off", function()
    local s = rb.test.session()
    local out = s:eval([[
      local env = require("rb.prompt.env")
      return { text = env.render({ cwd = "/w", is_worktree = false }), stale = env.STALE }
    ]])
    assert.equal(out.text, "<env>\nWorking directory: /w\n</env>\n" .. out.stale)
  end)
end)

describe("the instruction files", function()
  it("are nothing without a file", function()
    local s = rb.test.session()
    assert.equal(s:eval([[return require("rb.prompt.instructions").render({}, "P") == nil]]), true)
  end)

  it("wrap each file in its path and say when one is cut", function()
    local s = rb.test.session()
    local text = s:eval([[
      return require("rb.prompt.instructions").render({
        { path = "/a/AGENTS.md", content = "", size = 40, truncated = true },
        { path = "/a/b/AGENTS.md", content = "rules", size = 9, truncated = true },
        { path = "/a/b/c/AGENTS.md", content = "more", size = 4, truncated = false },
      }, "P")
    ]])
    assert.truthy(text:find('^P\n\n<instructions path="/a/AGENTS.md">\n%[omitted: '))
    assert.truthy(text:find(
      "rules\n[truncated: showing the first 5 of 9 bytes. Read the file for the rest.]\n</instructions>",
      1,
      true
    ))
    assert.truthy(text:find('<instructions path="/a/b/c/AGENTS.md">\nmore\n</instructions>$'))
  end)
end)

describe("/compact", function()
  it("starts a compaction", function()
    local s = rb.test.session()
    assert.equal(s:command("/compact keep the API notes").turn, true)
  end)
end)
