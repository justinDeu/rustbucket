-- The session half: the status for the UI, `/diff`, and the commit guidance
-- section.

local function wait_for(s, what, predicate)
  for _ = 1, 200 do
    if predicate() then
      return
    end
    s:eval("rb.async.sleep(25)")
  end
  error("timed out waiting for " .. what, 2)
end

local function statuses(s, count)
  wait_for(s, count .. " status payloads", function()
    return #s:emitted("status") >= count
  end)
  return s:emitted("status")
end

local function settle(s)
  s:eval("rb.async.sleep(150)")
end

-- The subcommand of one git run: the words before it are the plugin's own
-- `-c` and `--no-...` flags.
local function subcommand(args)
  local skip = false
  for _, arg in ipairs(args) do
    if skip then
      skip = false
    elseif arg == "-c" then
      skip = true
    elseif arg:sub(1, 1) ~= "-" then
      return arg
    end
  end
end

-- A git that answers from `answers`: a table of functions by subcommand. The
-- log holds every run.
local function fake_git(answers)
  local log = { runs = {}, status = 0, diff = 0 }
  rb.test.process.fake("git", function(spec)
    local sub = subcommand(spec.args)
    log.runs[#log.runs + 1] = spec
    if sub == "status" then
      log.status = log.status + 1
    elseif sub == "diff" then
      log.diff = log.diff + 1
    end
    local answer = answers[sub]
    if answer == nil then
      return { code = 0, stdout = "" }
    end
    return answer(spec, log)
  end)
  return log
end

local CLEAN = "# branch.oid 1bce100aaaa1111\n# branch.head main\n"

local function quick(opts)
  local merged = { refresh_interval_ms = 0 }
  for key, value in pairs(opts or {}) do
    merged[key] = value
  end
  return { git = merged }
end

describe("the status parser", function()
  local function parse(output)
    return rb.test.session():eval('return require("git.status").parse(' .. string.format("%q", output) .. ")")
  end

  it("reads the branch, the upstream and the distance from it", function()
    local status = parse(
      "# branch.oid 1bce100aaaa1111\n# branch.head main\n# branch.upstream origin/main\n# branch.ab +2 -1\n"
    )
    assert.same(status, {
      repo = true,
      branch = "main",
      commit = "1bce100",
      detached = false,
      upstream = "origin/main",
      ahead = 2,
      behind = 1,
      staged = 0,
      unstaged = 0,
      untracked = 0,
      conflicts = 0,
    })
  end)

  it("counts staged, unstaged, untracked and conflicting files", function()
    local status = parse(table.concat({
      "# branch.oid 1bce100aaaa1111",
      "# branch.head main",
      "1 .M N... 100644 100644 100644 aaa bbb src/lib.rs",
      "1 M. N... 100644 100644 100644 aaa bbb src/staged.rs",
      "1 MM N... 100644 100644 100644 aaa bbb src/both.rs",
      "2 R. N... 100644 100644 100644 aaa bbb R100 new.rs\told.rs",
      "u UU N... 100644 100644 100644 100644 aaa bbb ccc conflict.rs",
      "? notes.txt",
      "? scratch/",
      "! ignored.log",
      "",
    }, "\n"))
    assert.equal(status.staged, 3, "M., MM and the rename")
    assert.equal(status.unstaged, 2, ".M and MM")
    assert.equal(status.untracked, 2)
    assert.equal(status.conflicts, 1)
  end)

  it("names a detached head by its short commit", function()
    local status = parse("# branch.oid 1bce100aaaa1111\n# branch.head (detached)\n")
    assert.equal(status.detached, true)
    assert.equal(status.branch, nil)
    assert.equal(status.commit, "1bce100")
  end)

  it("reads a repository with no commit yet", function()
    local status = parse("# branch.oid (initial)\n# branch.head main\n? a.txt\n")
    assert.equal(status.branch, "main")
    assert.equal(status.commit, nil)
    assert.equal(status.untracked, 1)
  end)

  it("has no upstream and no distance for a branch that tracks nothing", function()
    local status = parse(CLEAN)
    assert.equal(status.upstream, nil)
    assert.equal(status.ahead, 0)
    assert.equal(status.behind, 0)
  end)

  it("skips a line it does not know", function()
    local status = parse("# branch.head main\n# branch.future 7\nX what is this\n? a\n")
    assert.equal(status.branch, "main")
    assert.equal(status.untracked, 1)
  end)

  it("compares two statuses field by field", function()
    local same = rb.test.session():eval([[
      local status = require("git.status")
      local a = status.parse("# branch.head main\n? a\n")
      local b = status.parse("# branch.head main\n? a\n")
      local c = status.parse("# branch.head main\n? a\n? b\n")
      return { status.same(a, b), status.same(a, c), status.same(a, status.none()) }
    ]])
    assert.same(same, { true, false, false })
  end)
end)

describe("the status payload", function()
  it("is sent when a session opens", function()
    fake_git({
      status = function()
        return { code = 0, stdout = "# branch.oid 1bce100aaaa1111\n# branch.head main\n# branch.ab +2 -0\n1 .M N... 100644 100644 100644 a b f\n" }
      end,
    })
    local s = rb.test.session({ opts = quick() })
    local sent = statuses(s, 1)
    assert.equal(sent[1].repo, true)
    assert.equal(sent[1].branch, "main")
    assert.equal(sent[1].ahead, 2)
    assert.equal(sent[1].unstaged, 1)
  end)

  it("runs git status in the session's directory with the flags the plugin pins", function()
    local log = fake_git({ status = function() return { code = 0, stdout = CLEAN } end })
    local s = rb.test.session({ opts = quick() })
    statuses(s, 1)
    local spec = log.runs[1]
    assert.same(spec.args, {
      "-c",
      "core.fsmonitor=false",
      "--no-optional-locks",
      "status",
      "--porcelain=v2",
      "--branch",
    })
    assert.equal(spec.cwd, s.workspace)
    assert.equal(spec.env.GIT_TERMINAL_PROMPT, "0")
  end)

  it("says so outside a repository", function()
    fake_git({
      status = function()
        return { code = 128, stderr = "fatal: not a git repository (or any of the parent directories): .git\n" }
      end,
    })
    local s = rb.test.session({ opts = quick() })
    assert.same(statuses(s, 1)[1], { repo = false })
  end)

  it("sends nothing when git cannot run", function()
    -- Unfaked, and not allowed to run for real: the program cannot start.
    local s = rb.test.session({ opts = quick() })
    settle(s)
    assert.equal(#s:emitted("status"), 0)
  end)

  it("sends nothing when git is slower than its timeout", function()
    fake_git({ status = function() return { code = 0, stdout = CLEAN, delay_ms = 6000 } end })
    local s = rb.test.session({ opts = quick() })
    settle(s)
    assert.equal(#s:emitted("status"), 0)
  end)

  it("is not sent again while nothing changed", function()
    local log = fake_git({ status = function() return { code = 0, stdout = CLEAN } end })
    local s = rb.test.session({ opts = quick() })
    statuses(s, 1)
    s:request("refresh")
    wait_for(s, "a second run", function()
      return log.status >= 2
    end)
    settle(s)
    assert.equal(#s:emitted("status"), 1)
  end)

  it("follows a change a refresh finds", function()
    local dirty = false
    local log = fake_git({
      status = function()
        return { code = 0, stdout = CLEAN .. (dirty and "? new.txt\n" or "") }
      end,
    })
    local s = rb.test.session({ opts = quick() })
    assert.equal(statuses(s, 1)[1].untracked, 0)
    dirty = true
    s:request("refresh")
    local sent = statuses(s, 2)
    assert.equal(sent[2].untracked, 1)
    assert.equal(log.status, 2)
  end)

  it("is read again when a turn ends", function()
    local dirty = false
    fake_git({
      status = function()
        return { code = 0, stdout = CLEAN .. (dirty and "1 .M N... 100644 100644 100644 a b f\n" or "") }
      end,
    })
    local s = rb.test.session({ opts = quick() })
    statuses(s, 1)
    dirty = true
    s:fire("turn.complete", { stop_reason = "end_turn", origin = "tui" })
    assert.equal(statuses(s, 2)[2].unstaged, 1)
  end)

  it("follows the tree while a turn runs, at each tool result", function()
    local dirty = false
    local log = fake_git({
      status = function()
        return { code = 0, stdout = CLEAN .. (dirty and "? made-by-the-tool\n" or "") }
      end,
    })
    rb.test.process.fake("touch", function()
      dirty = true
      return { code = 0, stdout = "" }
    end)
    local s = rb.test.session({ opts = quick() })
    statuses(s, 1)
    local before = log.status
    s:turn("go", { { { tool = "shell", input = { command = "touch made-by-the-tool" }, id = "c1" } }, { { text = "ok" } } })
    assert.equal(statuses(s, 2)[2].untracked, 1)
    assert.truthy(log.status > before)
  end)

  it("is not read for a message that is no tool result", function()
    local log = fake_git({ status = function() return { code = 0, stdout = CLEAN } end })
    local s = rb.test.session({ opts = quick() })
    statuses(s, 1)
    settle(s)
    local before = log.status
    s:fire("message.added", { index = 3, message = { role = "assistant" } })
    s:fire("message.added", { index = 4, message = { role = "user" } })
    settle(s)
    assert.equal(log.status, before)
  end)
end)

describe("the read interval", function()
  it("reads once for a burst of requests and once more after the wait, so the last change shows", function()
    local dirty = false
    local log = fake_git({
      status = function()
        return { code = 0, stdout = CLEAN .. (dirty and "? late.txt\n" or "") }
      end,
    })
    local s = rb.test.session({ opts = quick({ refresh_interval_ms = 400 }) })
    statuses(s, 1)
    -- The session's own read is still inside its wait.
    dirty = true
    for _ = 1, 6 do
      s:request("refresh")
    end
    assert.equal(log.status, 1, "none of the six ran at once")
    local sent = statuses(s, 2)
    assert.equal(sent[2].untracked, 1)
    settle(s)
    assert.equal(log.status, 2, "six requests cost one more run")
  end)
end)

describe("a child agent", function()
  local AGENT = [[
    rb.agents.register("worker", {
      description = "Reads a file.",
      prompt = "Read what you are asked.",
      tools = { "read_file" },
    })
  ]]

  it("starts no read of its own and leaves the parent's status alone", function()
    local log = fake_git({ status = function() return { code = 0, stdout = CLEAN } end })
    local s = rb.test.session({ opts = quick(), files = { [".rustbucket/init.lua"] = AGENT, ["a.txt"] = "x\n" } })
    statuses(s, 1)
    settle(s)
    local before = log.status
    local results = s:children({
      { agent = "worker", task = "one", responses = { { { tool = "read_file", input = { path = "a.txt" }, id = "a" } }, { { text = "a" } } } },
      { agent = "worker", task = "two", responses = { { { tool = "read_file", input = { path = "a.txt" }, id = "b" } }, { { text = "b" } } } },
    })
    settle(s)
    assert.equal(results[1].is_error, false)
    assert.equal(#results[1].emitted, 0)
    assert.equal(#results[2].emitted, 0)
    assert.equal(log.status, before, "no git run for a child's messages")
    assert.equal(#s:emitted("status"), 1)
  end)

  it("is not a top-level session when its start is announced", function()
    local log = fake_git({ status = function() return { code = 0, stdout = CLEAN } end })
    local s = rb.test.session({ opts = quick() })
    statuses(s, 1)
    settle(s)
    local before = log.status
    s:fire("session.start", { session_id = "child-1", source = "child" })
    s:fire("turn.complete", { session_id = "child-1", stop_reason = "end_turn", origin = "child" })
    settle(s)
    assert.equal(log.status, before)
  end)
end)

describe("a repository for real", function()
  it("counts a modified and an untracked file", function()
    rb.test.process.allow_real({ "git" })
    local s = rb.test.session({ git = true, files = { ["a.txt"] = "one\n" }, opts = quick() })
    local first = statuses(s, 1)[1]
    assert.equal(first.repo, true)
    assert.equal(first.unstaged, 0)
    assert.equal(first.untracked, 0)
    assert.truthy(first.branch, "a branch is named")
    rb.test.fs.write("a.txt", "two\n")
    rb.test.fs.write("new.txt", "x\n")
    s:request("refresh")
    local second = statuses(s, 2)[2]
    assert.equal(second.unstaged, 1)
    assert.equal(second.untracked, 1)
    assert.equal(second.staged, 0)
  end)

  it("says a directory with no repository is none", function()
    rb.test.process.allow_real({ "git" })
    local s = rb.test.session({ opts = quick() })
    assert.same(statuses(s, 1)[1], { repo = false })
  end)

  it("reads in plan mode too", function()
    rb.test.process.allow_real({ "git" })
    local s = rb.test.session({ git = true, mode = "plan", opts = quick() })
    assert.equal(statuses(s, 1)[1].repo, true)
  end)
end)

describe("the commit guidance section", function()
  local function section(s, id)
    for _, row in ipairs(s:prompt().sections) do
      if row.id == id then
        return row
      end
    end
  end

  it("is absent without the option", function()
    local s = rb.test.session()
    assert.falsy(section(s, "git.commit_guidance"))
    s:turn("hi", { { { text = "ok" } } })
    for _, block in ipairs(s:requests()[1].system) do
      assert.falsy(block.text:find("git.commit_guidance", 1, true))
    end
  end)

  it("is absent for a blank option", function()
    local s = rb.test.session({ opts = { git = { commit_guidance = "  \n " } } })
    assert.falsy(section(s, "git.commit_guidance"))
  end)

  it("is the option's text in the context band, in the plugin's frame", function()
    local text = "End every commit message with this line:\nCo-Authored-By: Someone <s@example.org>"
    local s = rb.test.session({ opts = { git = { commit_guidance = "\n" .. text .. "\n" } } })
    local row = section(s, "git.commit_guidance")
    assert.truthy(row, "the section is listed")
    assert.equal(row.band, "context")
    assert.equal(row.owner.plugin, "git")
    s:turn("hi", { { { text = "ok" } } })
    local found
    for _, block in ipairs(s:requests()[1].system) do
      if block.text:find("git.commit_guidance", 1, true) then
        found = block.text
      end
    end
    assert.equal(
      found,
      '<plugin-section plugin="git" id="git.commit_guidance">\n' .. text .. "\n</plugin-section>"
    )
  end)
end)

describe("/diff", function()
  local DIFF = table.concat({
    " a.txt | 2 +-",
    " 1 file changed, 1 insertion(+), 1 deletion(-)",
    "",
    "diff --git a/a.txt b/a.txt",
    "index 1111111..2222222 100644",
    "--- a/a.txt",
    "+++ b/a.txt",
    "@@ -1 +1 @@",
    "-one",
    "+two",
    "",
  }, "\n")

  local function diff_git(opts)
    opts = opts or {}
    return fake_git({
      ["rev-parse"] = function()
        return { code = opts.head or 0 }
      end,
      diff = function()
        return { code = opts.diff_code or 0, stdout = opts.stdout or DIFF, stderr = opts.stderr }
      end,
    })
  end

  local function diff_runs(log)
    local out = {}
    for _, spec in ipairs(log.runs) do
      if subcommand(spec.args) == "diff" then
        out[#out + 1] = spec.args
      end
    end
    return out
  end

  it("replies with the stat and the patch against HEAD", function()
    local log = diff_git()
    local s = rb.test.session({ opts = quick() })
    local result = s:command("/diff", { origin = "headless" })
    assert.same(result.replies, { DIFF })
    assert.equal(result.turn, false)
    assert.same(diff_runs(log)[1], {
      "-c",
      "core.fsmonitor=false",
      "--no-optional-locks",
      "--no-pager",
      "diff",
      "--no-ext-diff",
      "--no-textconv",
      "--no-color",
      "--stat",
      "--patch",
      "HEAD",
    })
  end)

  it("answers to its short name and to the full one", function()
    diff_git()
    local s = rb.test.session({ opts = quick() })
    assert.same(s:command("git:diff").replies, { DIFF })
    assert.same(s:command("diff").replies, { DIFF })
  end)

  it("passes the user's words to git and adds no HEAD", function()
    local log = diff_git()
    local s = rb.test.session({ opts = quick() })
    s:command("diff --staged -- a.txt")
    local args = diff_runs(log)[1]
    assert.same({ args[#args - 2], args[#args - 1], args[#args] }, { "--staged", "--", "a.txt" })
    for _, arg in ipairs(args) do
      assert.falsy(arg == "HEAD")
    end
  end)

  it("diffs against the index in a repository with no commit", function()
    local log = diff_git({ head = 1 })
    local s = rb.test.session({ opts = quick() })
    s:command("diff")
    local args = diff_runs(log)[1]
    assert.equal(args[#args], "--patch")
  end)

  it("says there are no changes", function()
    diff_git({ stdout = "" })
    local s = rb.test.session({ opts = quick() })
    assert.same(s:command("diff").replies, { "No changes." })
  end)

  it("says it is no repository", function()
    diff_git({ head = 128 })
    local s = rb.test.session({ opts = quick() })
    assert.same(s:command("diff").replies, { "Not a git repository." })
  end)

  it("says what git complained about", function()
    diff_git({ diff_code = 128, stderr = "fatal: ambiguous argument 'nope': unknown revision or path not in the working tree.\n" })
    local s = rb.test.session({ opts = quick() })
    assert.same(s:command("diff nope").replies, {
      "ambiguous argument 'nope': unknown revision or path not in the working tree.",
    })
  end)

  it("refuses the options that write a file or run a program", function()
    local log = diff_git()
    local s = rb.test.session({ opts = quick() })
    for _, option in ipairs({ "--output=/tmp/x", "--output", "--out=x", "--ext-diff", "--textconv", "--open-files-in-pager" }) do
      assert.same(
        s:command("diff " .. option).replies,
        { "/diff does not pass " .. option .. " to git." },
        option
      )
    end
    assert.equal(log.diff, 0, "git never ran a diff")
  end)

  it("cuts a long diff at a line end and says so", function()
    local lines = {}
    for i = 1, 400 do
      lines[i] = "+line number " .. i
    end
    diff_git({ stdout = table.concat(lines, "\n") .. "\n" })
    local s = rb.test.session({ opts = quick({ diff_max_bytes = 1024 }) })
    local reply = s:command("diff").replies[1]
    local text, note = reply:match("^(.*)\n(%[cut at 1024 bytes%])$")
    assert.truthy(text, "the reply ends with the note")
    assert.truthy(#text <= 1024)
    assert.matches(text, "\n%+line number %d+$", "the cut falls on a line end")
    assert.equal(note, "[cut at 1024 bytes]")
  end)

  it("replaces control characters, and keeps a tab", function()
    diff_git({ stdout = "+ok\r\n+esc \27[31mred\27[0m\n+tab\there\n" })
    local s = rb.test.session({ opts = quick() })
    assert.same(s:command("diff").replies, { "+ok\n+esc \u{FFFD}[31mred\u{FFFD}[0m\n+tab\there\n" })
  end)

  it("answers the UI's request with the text, and whether it was cut", function()
    diff_git()
    local s = rb.test.session({ opts = quick() })
    local result = s:request("diff", { args = { "--staged" } })
    assert.equal(result.text, DIFF)
    assert.equal(result.truncated, false)
    assert.equal(result.max_bytes, 200000)
  end)

  it("answers the UI's request for no changes and for an error", function()
    diff_git({ stdout = "" })
    local s = rb.test.session({ opts = quick() })
    assert.equal(s:request("diff", { args = {} }).empty, true)
    assert.equal(s:request("diff", { args = { "--output=x" } }).error, "/diff does not pass --output=x to git.")
  end)

  it("shows a real change", function()
    rb.test.process.allow_real({ "git" })
    local s = rb.test.session({ git = true, files = { ["a.txt"] = "one\n" }, opts = quick() })
    rb.test.fs.write("a.txt", "two\n")
    rb.test.fs.write("untracked.txt", "x\n")
    local reply = s:command("diff").replies[1]
    assert.matches(reply, " a%.txt | 2 %+%-")
    assert.matches(reply, "\n%-one\n%+two\n")
    assert.falsy(reply:find("untracked.txt", 1, true), "git diff leaves untracked files out")
    assert.same(s:command("diff --staged").replies, { "No changes." })
  end)
end)

describe("the diff module", function()
  local function eval(source)
    return rb.test.session():eval('local diff = require("git.diff") ' .. source)
  end

  it("refuses an option by name or by any abbreviation git accepts", function()
    for _, option in ipairs({ "--output", "--output=f", "--outp", "--ext-diff", "--ext", "--textconv", "--textc", "--open-files-in-pager" }) do
      assert.equal(eval(string.format("return diff.refused({ %q })", option)), option, option)
    end
  end)

  it("lets the rest through, and every path after --", function()
    assert.equal(eval('return diff.refused({ "--stat", "-U5", "--staged", "main...feature", "--", "--output" }) == nil'), true)
    assert.equal(eval('return diff.refused({ "--no-ext-diff", "--color=never" }) == nil'), true)
  end)

  it("replaces bytes that are no text", function()
    assert.equal(
      eval('return diff.clean("+bad \\255 byte\\n+worse \\xE2\\x82 end\\n")'),
      "+bad \u{FFFD} byte\n+worse \u{FFFD}\u{FFFD} end\n"
    )
  end)

  it("cuts on a line end, or inside a long line on a character boundary", function()
    assert.same(eval('return { diff.cap("abc\\ndef\\nghi", 9) }'), { "abc\ndef", true })
    assert.same(eval('return { diff.cap("abc\\ndef\\nghi", 7) }'), { "abc\ndef", true })
    assert.same(eval('return { diff.cap("abc\\ndef", 100) }'), { "abc\ndef", false })
    -- Three-byte characters, cut inside the second one.
    assert.same(eval('return { diff.cap(string.rep("\\u{20AC}", 4), 4) }'), { "\u{20AC}", true })
  end)
end)
