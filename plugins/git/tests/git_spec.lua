-- The session half: `/diff` and the commit guidance section.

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
  local log = { runs = {}, diff = 0 }
  rb.test.process.fake("git", function(spec)
    local sub = subcommand(spec.args)
    log.runs[#log.runs + 1] = spec
    if sub == "diff" then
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

local function quick(opts)
  return { git = opts or {} }
end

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
