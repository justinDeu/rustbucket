-- The notes of the reminders plugin, one describe per module, then the shape
-- of each on the wire.

local function say(text)
  return { { text = text or "ok" } }
end

-- A session with the `rustbucket` component off: its skills note opens
-- every session, and these specs count the reminders' notes.
local function session(opts)
  opts = opts or {}
  opts.init = "rb.opt.rustbucket = { enabled = false }\n" .. (opts.init or "")
  return rb.test.session(opts)
end

local function read(path, id)
  return { tool = "read_file", input = { path = path }, id = id }
end

-- A turn whose first response is `calls` and whose second ends it.
local function turn_with(s, text, calls)
  return s:turn(text, { calls, say() }, { approve = "all" })
end

local function keys(notes)
  local out = {}
  for _, note in ipairs(notes) do
    out[#out + 1] = note.key
  end
  return out
end

local function of_kind(notes, kind)
  local out = {}
  for _, note in ipairs(notes) do
    if note.kind == kind then
      out[#out + 1] = note
    end
  end
  return out
end

local PLAN = "The permission mode is now plan. File writes other than the plan file, and shell "
  .. "commands outside the read-only catalog, will be denied. Investigate, use ask for "
  .. "necessary clarification, then submit a complete plan with exit_plan. Include the "
  .. "changes, their order and verification steps. When approval is unavailable, return "
  .. "the plan in your final reply."
local REGULAR = "The permission mode is now regular. Shell commands and file writes ask the user first."
local ALLOW = "The permission mode is now dangerous. Tool calls run without asking, within the remaining rules."

describe("date", function()
  it("tells the model once when the day moved on", function()
    local s = session({ date = "2026-10-05" })
    local first = s:turn("one", { say() })
    assert.equal(#first.notes, 0, "the start date is in the system prompt")
    s:set_date("2026-10-06")
    local second = s:turn("two", { say() })
    assert.equal(#second.notes, 1)
    local note = second.notes[1]
    assert.equal(note.source, "plugin:reminders")
    assert.equal(note.key, "reminders.date")
    assert.equal(note.kind, "date")
    assert.equal(note.lifetime, "kept")
    assert.equal(note.text, "The local date is now 2026-10-06.")
    local third = s:turn("three", { say() })
    assert.equal(#third.notes, 0, "the seam drops a note equal to the newest one with its key")
  end)

  it("says nothing on the same date", function()
    local s = session({ date = "2026-10-05" })
    s:turn("one", { say() })
    s:turn("two", { say() })
    assert.equal(#s:notes(), 0)
  end)

  it("says the next date again", function()
    local s = session({ date = "2026-10-05" })
    s:turn("one", { say() })
    s:set_date("2026-10-06")
    s:turn("two", { say() })
    s:set_date("2026-10-07")
    local result = s:turn("three", { say() })
    assert.equal(result.notes[1].text, "The local date is now 2026-10-07.")
    assert.equal(#s:notes(), 2)
  end)

  it("keeps the date of each child apart", function()
    local s = session({ date = "2026-10-05" })
    s:turn("one", { say() })
    s:set_date("2026-10-06")
    local results = s:children({
      { agent = "explore", task = "look at alpha", responses = { say("alpha") } },
      { agent = "explore", task = "look at beta", responses = { say("beta") } },
    })
    -- A child is a new session: it starts on the date it finds. Its
    -- system prompt is assembled then.
    for _, child in ipairs(results) do
      assert.equal(#of_kind(child.notes, "date"), 0)
    end
  end)

  it("is off with date = false", function()
    local s = session({ date = "2026-10-05", opts = { reminders = { date = false } } })
    s:turn("one", { say() })
    s:set_date("2026-10-06")
    assert.equal(#s:turn("two", { say() }).notes, 0)
  end)
end)

describe("mode", function()
  it("asks a lead that starts in plan mode for a plan once", function()
    local s = session({ mode = "plan" })
    local first = s:turn("go", { say() })
    assert.equal(#first.notes, 1)
    assert.equal(first.notes[1].text, PLAN)
    assert.equal(#s:turn("continue", { say() }).notes, 0)
  end)

  it("tells the model the plan mode text", function()
    local s = session()
    s:set_mode("plan")
    local result = s:turn("go", { say() })
    assert.equal(#result.notes, 1)
    assert.equal(result.notes[1].text, PLAN)
    assert.equal(result.notes[1].source, "plugin:reminders")
    assert.equal(result.notes[1].key, "reminders.mode")
    assert.equal(result.notes[1].lifetime, "kept")
  end)

  it("pins the text of the other shipped modes", function()
    local s = session({ mode = "plan", dangerous = true })
    s:turn("one", { say() })
    s:set_mode("dangerous")
    assert.equal(s:turn("two", { say() }).notes[1].text, ALLOW)
    s:set_mode("regular")
    assert.equal(s:turn("three", { say() }).notes[1].text, REGULAR)
  end)

  it("says plan, regular, plan as three notes", function()
    local s = session()
    s:set_mode("plan")
    s:turn("one", { say() })
    s:set_mode("regular")
    s:turn("two", { say() })
    s:set_mode("plan")
    s:turn("three", { say() })
    local notes = s:notes()
    assert.equal(#notes, 3)
    assert.equal(notes[1].text, PLAN)
    assert.equal(notes[2].text, REGULAR)
    assert.equal(notes[3].text, notes[1].text)
  end)

  it("says nothing when the mode stays", function()
    local s = session()
    s:set_mode("regular")
    assert.equal(#s:turn("one", { say() }).notes, 0)
  end)

  it("batches two switches before one request into two notes in order", function()
    local s = session({ dangerous = true })
    s:set_mode("plan")
    s:set_mode("dangerous")
    local result = s:turn("go", { say() })
    assert.equal(#result.notes, 2)
    assert.equal(result.notes[1].text, PLAN)
    assert.equal(result.notes[2].text, ALLOW)
  end)

  it("describes a mode of the user with its label and description", function()
    local s = session({
      files = {
        [".rustbucket/init.lua"] = [[
          rb.permissions.register_mode("project.dev", {
            label = "Dev", description = "Asks by default.", default = "ask", rules = {},
          })
          rb.permissions.register_mode("project.bare", { label = "Bare", default = "ask", rules = {} })
        ]],
      },
    })
    s:set_mode("project.dev")
    assert.equal(
      s:turn("one", { say() }).notes[1].text,
      "The permission mode is now Dev: Asks by default."
    )
    s:set_mode("project.bare")
    assert.equal(s:turn("two", { say() }).notes[1].text, "The permission mode is now Bare.")
  end)

  it("restates a mode that is not the starting one after a compaction", function()
    local s = session()
    s:turn("one", { say() })
    local function after_compaction(mode)
      local answers = s:fire("context.inject", { reason = "compact", mode = mode, cwd = s.workspace })
      local out = {}
      for _, answer in ipairs(answers) do
        if type(answer) == "table" then
          for _, note in ipairs(answer) do
            if note.key == "mode" then
              out[#out + 1] = note
            end
          end
        end
      end
      return out
    end
    local plan = after_compaction("plan")
    assert.equal(#plan, 1)
    assert.equal(plan[1].text, PLAN)
    assert.equal(plan[1].on_compact, "reinject")
    assert.equal(#after_compaction("regular"), 0, "the starting mode needs no note")
    assert.equal(#after_compaction("dangerous"), 1)
  end)

  it("takes the mode before the first switch as the starting one", function()
    local s = session()
    s:set_mode("plan")
    local answers = s:fire("context.inject", { reason = "compact", mode = "plan", cwd = s.workspace })
    local restated = 0
    for _, answer in ipairs(answers) do
      if type(answer) == "table" then
        for _, note in ipairs(answer) do
          if note.key == "mode" then
            restated = restated + 1
          end
        end
      end
    end
    assert.equal(restated, 1, "the session started in regular")
    answers = s:fire("context.inject", { reason = "compact", mode = "regular", cwd = s.workspace })
    for _, answer in ipairs(answers) do
      assert.equal(type(answer), "userdata", "regular is where it started")
    end
  end)

  it("is off with mode = false", function()
    local s = session({ opts = { reminders = { mode = false } } })
    s:set_mode("plan")
    assert.equal(#s:turn("go", { say() }).notes, 0)
  end)
end)

describe("model", function()
  local function model_notes(s, text)
    return of_kind(s:turn(text, { say() }).notes, "model")
  end

  it("tells the model when the user switches", function()
    local s = session()
    s:set_model("claude-opus-4-7")
    local notes = model_notes(s, "go")
    assert.equal(#notes, 1)
    assert.equal(notes[1].source, "plugin:reminders")
    assert.equal(notes[1].key, "reminders.model")
    assert.equal(
      notes[1].text,
      "The user switched the model from claude-sonnet-4-5 to claude-opus-4-7. "
        .. "Earlier assistant messages came from claude-sonnet-4-5."
    )
  end)

  it("says A to B, B to A, A to B as three notes", function()
    local s = session()
    s:set_model("claude-opus-4-7")
    model_notes(s, "one")
    s:set_model("claude-sonnet-4-5")
    model_notes(s, "two")
    s:set_model("claude-opus-4-7")
    model_notes(s, "three")
    local notes = of_kind(s:notes(), "model")
    assert.equal(#notes, 3)
    assert.equal(notes[3].text, notes[1].text)
  end)

  it("tells the model a change of effort", function()
    local s = session()
    s:set_effort("high")
    local notes = model_notes(s, "go")
    assert.equal(notes[1].text, "The user changed the reasoning effort from medium to high.")
  end)

  it("says nothing for the effort it already had", function()
    local s = session()
    s:set_effort("medium")
    assert.equal(#model_notes(s, "go"), 0)
  end)

  it("words the changes", function()
    local s = session()
    local function text(from, to)
      return s:eval(string.format(
        "local json = rb.json.decode return require('rb.reminders.model').text(json(%q), json(%q))",
        rb.json.encode(from),
        rb.json.encode(to)
      ))
    end
    local a = { provider = "openai", model = "gpt-5.4", effort = "low" }
    local b = { provider = "anthropic", model = "claude-sonnet-4-5", effort = "medium" }
    assert.equal(
      text(a, b),
      "The user switched the model from gpt-5.4 to claude-sonnet-4-5 (effort medium). "
        .. "Earlier assistant messages came from gpt-5.4."
    )
    assert.equal(
      text({ provider = "a", model = "m" }, { provider = "b", model = "m" }),
      "The user switched the model from a/m to b/m. Earlier assistant messages came from a/m."
    )
    assert.equal(
      text({ provider = "a", model = "m" }, { provider = "a", model = "m", effort = "high" }),
      "The user set the reasoning effort to high."
    )
    assert.equal(
      text({ provider = "a", model = "m", effort = "high" }, { provider = "a", model = "m" }),
      nil
    )
  end)

  it("ignores a change an agent definition made", function()
    local s = session()
    local from = { provider = "anthropic", model = "claude-sonnet-4-5", effort = "medium" }
    local to = { provider = "anthropic", model = "claude-opus-4-7", effort = "medium" }
    s:fire("model.changed", { by = "agent_definition", from = from, to = to })
    assert.equal(#model_notes(s, "go"), 0)
    s:fire("model.changed", { by = "user", from = from, to = to })
    assert.equal(#model_notes(s, "again"), 1)
  end)

  it("is off with model = false", function()
    local s = session({ opts = { reminders = { model = false } } })
    s:set_model("claude-opus-4-7")
    assert.equal(#model_notes(s, "go"), 0)
  end)
end)

describe("files", function()
  local CHANGED = "src/lib.rs changed on disk after it was last read. Read it again before editing it."

  it("tells the model a file it read changed on disk", function()
    local s = session({ files = { ["src/lib.rs"] = "one\n" } })
    turn_with(s, "read it", { read("src/lib.rs") })
    rb.test.fs.write("src/lib.rs", "two\n")
    local result = s:turn("next", { say() })
    local notes = of_kind(result.notes, "files")
    assert.equal(#notes, 1)
    assert.equal(notes[1].text, CHANGED)
    assert.equal(notes[1].source, "plugin:reminders")
    assert.matches(notes[1].key, "^reminders%.files%.%x+%.%d+$")
    assert.equal(notes[1].lifetime, "kept")
  end)

  it("says nothing for a file that did not change", function()
    local s = session({ files = { ["src/lib.rs"] = "one\n" } })
    turn_with(s, "read it", { read("src/lib.rs") })
    assert.equal(#s:turn("next", { say() }).notes, 0)
  end)

  it("says nothing for a touch that kept the content", function()
    local s = session({ files = { ["src/lib.rs"] = "one\n" } })
    turn_with(s, "read it", { read("src/lib.rs") })
    rb.test.fs.write("src/lib.rs", "one\n")
    assert.equal(#s:turn("next", { say() }).notes, 0)
  end)

  it("says a change once however many requests follow", function()
    local s = session({ files = { ["src/lib.rs"] = "one\n" } })
    turn_with(s, "read it", { read("src/lib.rs") })
    rb.test.fs.write("src/lib.rs", "two\n")
    assert.equal(#s:turn("next", { say() }).notes, 1)
    assert.equal(#s:turn("again", { say() }).notes, 0, "the seam drops the same note")
  end)

  it("says a second change after a re-read as a second note", function()
    local s = session({ files = { ["src/lib.rs"] = "one\n" } })
    turn_with(s, "read it", { read("src/lib.rs") })
    rb.test.fs.write("src/lib.rs", "two\n")
    s:turn("next", { say() })
    turn_with(s, "read again", { read("src/lib.rs") })
    assert.equal(#s:turn("quiet", { say() }).notes, 0, "the re-read made the cache current")
    rb.test.fs.write("src/lib.rs", "three\n")
    s:turn("changed again", { say() })
    local notes = of_kind(s:notes(), "files")
    assert.equal(#notes, 2)
    assert.truthy(notes[1].key ~= notes[2].key, "the modification time is in the key")
  end)

  it("does not report the model's own edit", function()
    local s = session({ files = { ["src/lib.rs"] = "one\n" } })
    turn_with(s, "read it", { read("src/lib.rs") })
    turn_with(s, "edit it", {
      { tool = "edit_file", input = { path = "src/lib.rs", old_string = "one", new_string = "two" } },
    })
    assert.equal(#of_kind(s:notes(), "files"), 0)
    assert.equal(#s:turn("next", { say() }).notes, 0)
  end)

  it("names the files past files_max in one note", function()
    local files = {}
    local calls = {}
    for i = 1, 6 do
      local path = string.format("f%d.txt", i)
      files[path] = "old\n"
      calls[#calls + 1] = read(path, "r" .. i)
    end
    local s = session({ files = files, opts = { reminders = { files_max = 5 } } })
    turn_with(s, "read them", calls)
    for i = 1, 6 do
      rb.test.fs.write(string.format("f%d.txt", i), "new\n")
    end
    local notes = of_kind(s:turn("next", { say() }).notes, "files")
    assert.equal(#notes, 6)
    local texts = {}
    for _, note in ipairs(notes) do
      texts[note.text] = note.key
    end
    for i = 1, 5 do
      local text = string.format("f%d.txt changed on disk after it was last read. Read it again before editing it.", i)
      assert.truthy(texts[text], text)
    end
    local more = "1 more files changed on disk after they were last read: f6.txt. "
      .. "Read them again before editing them."
    assert.equal(texts[more], "reminders.files.more")
  end)

  it("cuts the list of names in the summary", function()
    local text = session():eval([[
      local paths = {}
      for i = 1, 12 do paths[i] = "g" .. i end
      return require("rb.reminders.files").more_text(paths)
    ]])
    assert.equal(
      text,
      "12 more files changed on disk after they were last read: g1, g2, g3, g4, g5, g6, g7, g8, g9, g10 "
        .. "and 2 others. Read them again before editing them."
    )
  end)

  it("keeps the files of two children apart", function()
    local s = session({ files = { ["a.txt"] = "a\n", ["b.txt"] = "b\n" } })
    local results = s:children({
      { agent = "explore", task = "read alpha", responses = { { read("a.txt") }, say() } },
      { agent = "explore", task = "read beta", responses = { { read("b.txt") }, say() } },
    })
    assert.equal(#results, 2)
    assert.equal(#of_kind(s:turn("parent", { say() }).notes, "files"), 0, "the parent read nothing")
  end)

  it("is off with files = false", function()
    local s = session({ files = { ["src/lib.rs"] = "one\n" }, opts = { reminders = { files = false } } })
    turn_with(s, "read it", { read("src/lib.rs") })
    rb.test.fs.write("src/lib.rs", "two\n")
    assert.equal(#s:turn("next", { say() }).notes, 0)
  end)
end)

describe("nested", function()
  local function nested(notes)
    return of_kind(notes, "nested")
  end

  local function framed(path, dir, body)
    return "The instructions below are for work in "
      .. dir
      .. " and below. Apply them as you apply the instruction files in the system prompt.\n"
      .. '<instructions path="'
      .. path
      .. '">\n'
      .. body
      .. "\n</instructions>"
  end

  it("attaches the file of a subdirectory to the first read there", function()
    local s = session({
      files = { ["sub/AGENTS.md"] = "Use tabs.\n", ["sub/x.rs"] = "x", ["sub/y.rs"] = "y" },
    })
    local result = turn_with(s, "read it", { read("sub/x.rs", "r1") })
    local notes = nested(result.notes)
    assert.equal(#notes, 1)
    assert.equal(notes[1].attach, "r1")
    assert.equal(notes[1].source, "plugin:reminders")
    assert.matches(notes[1].key, "^reminders%.nested%.%x+$")
    assert.equal(notes[1].lifetime, "kept")
    assert.equal(notes[1].untrusted, true)
    assert.equal(notes[1].text, framed(s.workspace .. "/sub/AGENTS.md", "sub", "Use tabs."))
    local second = turn_with(s, "read another", { read("sub/y.rs", "r2") })
    assert.equal(#nested(second.notes), 0, "the directory is noted once")
  end)

  it("takes AGENTS.md before CLAUDE.md, as the system prompt does", function()
    local s = session({
      files = { ["sub/AGENTS.md"] = "agents", ["sub/CLAUDE.md"] = "claude", ["sub/x.rs"] = "x" },
    })
    local notes = nested(turn_with(s, "read it", { read("sub/x.rs") }).notes)
    assert.equal(#notes, 1)
    assert.matches(notes[1].text, "agents")
  end)

  it("uses CLAUDE.md when it is the only one", function()
    local s = session({ files = { ["sub/CLAUDE.md"] = "claude", ["sub/x.rs"] = "x" } })
    local notes = nested(turn_with(s, "read it", { read("sub/x.rs") }).notes)
    assert.equal(#notes, 1)
    assert.matches(notes[1].text, "claude")
  end)

  it("notes each directory of the chain, outermost first, all attached to the call", function()
    local s = session({
      files = {
        ["a/AGENTS.md"] = "outer",
        ["a/b/CLAUDE.md"] = "inner",
        ["a/b/c/x.rs"] = "x",
      },
    })
    local notes = nested(turn_with(s, "read it", { read("a/b/c/x.rs", "r1") }).notes)
    assert.equal(#notes, 2)
    assert.matches(notes[1].text, "work in a and below")
    assert.matches(notes[1].text, "outer")
    assert.matches(notes[2].text, "work in a/b and below")
    assert.matches(notes[2].text, "inner")
    assert.equal(notes[1].attach, "r1")
    assert.equal(notes[2].attach, "r1")
  end)

  it("does not repeat a directory a read already noted when a deeper one comes", function()
    local s = session({
      files = { ["a/AGENTS.md"] = "outer", ["a/x.rs"] = "x", ["a/b/AGENTS.md"] = "inner", ["a/b/y.rs"] = "y" },
    })
    assert.equal(#nested(turn_with(s, "one", { read("a/x.rs") }).notes), 1)
    local notes = nested(turn_with(s, "two", { read("a/b/y.rs") }).notes)
    assert.equal(#notes, 1)
    assert.matches(notes[1].text, "inner")
  end)

  it("leaves the working directory's own file to the system prompt", function()
    local s = session({ files = { ["AGENTS.md"] = "root", ["x.rs"] = "x" } })
    assert.equal(#nested(turn_with(s, "read it", { read("x.rs") }).notes), 0)
  end)

  it("says nothing for a directory without an instruction file", function()
    local s = session({ files = { ["sub/x.rs"] = "x" } })
    assert.equal(#nested(turn_with(s, "read it", { read("sub/x.rs") }).notes), 0)
  end)

  it("notes an edit and a write as it notes a read", function()
    local s = session({
      files = { ["e/AGENTS.md"] = "e rules", ["e/x.rs"] = "old", ["w/AGENTS.md"] = "w rules" },
    })
    local edit = turn_with(s, "edit", {
      { tool = "edit_file", input = { path = "e/x.rs", old_string = "old", new_string = "new" }, id = "e1" },
    })
    local notes = nested(edit.notes)
    assert.equal(#notes, 1)
    assert.equal(notes[1].attach, "e1")
    local write = turn_with(s, "write", {
      { tool = "write_file", input = { path = "w/new.rs", content = "fn main() {}\n" }, id = "w1" },
    })
    notes = nested(write.notes)
    assert.equal(#notes, 1)
    assert.equal(notes[1].attach, "w1")
    assert.matches(notes[1].text, "w rules")
  end)

  it("says nothing when the model read the instruction file itself", function()
    local s = session({
      files = { ["sub/AGENTS.md"] = "rules", ["sub/x.rs"] = "x" },
    })
    assert.equal(#nested(turn_with(s, "read the rules", { read("sub/AGENTS.md") }).notes), 0)
    assert.equal(#nested(turn_with(s, "read code", { read("sub/x.rs") }).notes), 0, "it has them already")
  end)

  it("says nothing for a call that failed", function()
    local s = session({ files = { ["sub/AGENTS.md"] = "rules" } })
    local result = turn_with(s, "read it", { read("sub/missing.rs") })
    assert.equal(result.tool_results[1].is_error, true)
    assert.equal(#nested(result.notes), 0)
  end)

  it("says nothing for a tool that is not a file tool", function()
    local s = session({ files = { ["sub/AGENTS.md"] = "rules", ["sub/x.rs"] = "needle" } })
    local result = turn_with(s, "search", {
      { tool = "grep", input = { pattern = "needle", path = "sub" } },
    })
    assert.equal(#nested(result.notes), 0)
  end)

  it("gives a parallel read in the same directory to the first call only", function()
    local s = session({
      files = { ["sub/AGENTS.md"] = "rules", ["sub/x.rs"] = "x", ["sub/y.rs"] = "y" },
    })
    local result = turn_with(s, "read both", { read("sub/x.rs", "r1"), read("sub/y.rs", "r2") })
    local notes = nested(result.notes)
    assert.equal(#notes, 1)
    assert.equal(notes[1].attach, "r1")
  end)

  it("cuts a file at nested_max_bytes and says so", function()
    local body = string.rep("0123456789", 100)
    local s = session({
      files = { ["sub/AGENTS.md"] = body, ["sub/x.rs"] = "x" },
      opts = { reminders = { nested_max_bytes = 256 } },
    })
    local notes = nested(turn_with(s, "read it", { read("sub/x.rs") }).notes)
    assert.equal(#notes, 1)
    assert.equal(
      notes[1].text,
      framed(
        s.workspace .. "/sub/AGENTS.md",
        "sub",
        string.sub(body, 1, 256) .. "\n[truncated: showing the first 256 of 1000 bytes. Read the file for the rest.]"
      )
    )
  end)

  it("does not cut a multibyte character in half", function()
    local text = session():eval(
      [[return require("rb.reminders.nested").text("/w/sub/AGENTS.md", "sub", "ab" .. string.rep("é", 4), 5)]]
    )
    assert.equal(
      text,
      framed("/w/sub/AGENTS.md", "sub", "abé\n[truncated: showing the first 4 of 10 bytes. Read the file for the rest.]")
    )
  end)

  it("refuses instruction file names from a project config", function()
    -- The project's file stops at the refused assignment; the session opens
    -- with the user's choice, the default here.
    local s = session({
      files = {
        [".rustbucket/init.lua"] = "rb.opt.prompt = { instruction_files = { '.netrc' } }\nafter_refusal = true",
      },
    })
    assert.same({ "AGENTS.md", "CLAUDE.md" }, s:eval("return rb.prompt.instruction_files()"))
    assert.equal(nil, s:eval("return after_refusal"))
  end)

  it("defaults to AGENTS.md then CLAUDE.md", function()
    local s = session()
    assert.same({ "AGENTS.md", "CLAUDE.md" }, s:eval("return rb.prompt.instruction_files()"))
  end)

  it("skips a blank file", function()
    local s = session({ files = { ["sub/AGENTS.md"] = "  \n\n", ["sub/x.rs"] = "x" } })
    assert.equal(#nested(turn_with(s, "read it", { read("sub/x.rs") }).notes), 0)
  end)

  it("notes a directory again after a compaction", function()
    local s = session({
      files = { ["sub/AGENTS.md"] = "rules", ["sub/x.rs"] = "x", ["sub/y.rs"] = "y" },
    })
    assert.equal(#nested(turn_with(s, "one", { read("sub/x.rs") }).notes), 1)
    -- The file reads another text now: the seam would drop a note equal to
    -- the one still in this transcript, which a real compaction summarizes
    -- away.
    rb.test.fs.write("sub/AGENTS.md", "new rules")
    assert.equal(#nested(turn_with(s, "two", { read("sub/y.rs") }).notes), 0, "noted already")
    s:fire("context.inject", { reason = "compact", mode = "regular", cwd = s.workspace })
    local notes = nested(turn_with(s, "three", { read("sub/y.rs") }).notes)
    assert.equal(#notes, 1)
    assert.matches(notes[1].text, "new rules")
  end)

  it("gives each of two children its own note on its own call", function()
    local s = session({
      files = { ["sub/AGENTS.md"] = "rules", ["sub/x.rs"] = "x", ["sub/y.rs"] = "y" },
    })
    local results = s:children({
      { agent = "explore", task = "read alpha", responses = { { read("sub/x.rs", "ra") }, say() } },
      { agent = "explore", task = "read beta", responses = { { read("sub/y.rs", "rb") }, say() } },
    })
    local function attached(child)
      local last = child.requests[#child.requests].messages
      local out = {}
      for _, message in ipairs(last) do
        for _, block in ipairs(message.content) do
          if block.type == "reminder" and block.kind == "nested" then
            out[#out + 1] = block.attach
          end
        end
      end
      return out
    end
    assert.same(attached(results[1]), { "ra" })
    assert.same(attached(results[2]), { "rb" })
  end)

  it("is off with nested = false", function()
    local s = session({
      files = { ["sub/AGENTS.md"] = "rules", ["sub/x.rs"] = "x" },
      opts = { reminders = { nested = false } },
    })
    assert.equal(#nested(turn_with(s, "read it", { read("sub/x.rs") }).notes), 0)
  end)
end)

describe("on the wire", function()
  local function last(wire)
    return wire.messages[#wire.messages]
  end

  it("sends the date note as a system message after the user's text", function()
    local s = session({ date = "2026-10-05", model_caps = { system_messages = true } })
    s:turn("one", { say() })
    s:set_date("2026-10-06")
    s:turn("two", { say() })
    local request = s:requests()[2]
    assert.equal(request.note_render, "system")
    local message = last(request.wire)
    assert.equal(message.role, "system")
    assert.same(message.content, {
      {
        type = "text",
        text = '<reminder source="plugin:reminders" kind="date">\nThe local date is now 2026-10-06.\n</reminder>',
      },
    })
    assert.equal(message.clear_at, nil, "a kept note is never cleared")
    local user = request.wire.messages[#request.wire.messages - 1]
    assert.equal(user.role, "user")
    assert.equal(user.content[1].text, "two")
  end)

  it("sends the date note as text in the user message for a model without system messages", function()
    local s = session({ date = "2026-10-05", model_caps = { system_messages = false } })
    s:turn("one", { say() })
    s:set_date("2026-10-06")
    s:turn("two", { say() })
    local request = s:requests()[2]
    assert.equal(request.note_render, "text")
    local message = last(request.wire)
    assert.equal(message.role, "user")
    assert.equal(message.content[1].text, "two")
    assert.equal(
      message.content[2].text,
      '<reminder source="plugin:reminders" kind="date">\nThe local date is now 2026-10-06.\n</reminder>'
    )
  end)

  it("sends a note of the tool batch behind the merged tool results", function()
    local files = { ["sub/AGENTS.md"] = "rules", ["sub/x.rs"] = "x" }
    for _, caps in ipairs({ true, false }) do
      local s = session({ files = files, model_caps = { system_messages = caps } })
      turn_with(s, "read it", { read("sub/x.rs", "r1") })
      local message = last(s:requests()[2].wire)
      -- A note that concerns a call goes with the call's result, whatever
      -- the model accepts.
      assert.equal(message.role, "user")
      assert.equal(message.content[1].type, "tool_result")
      assert.equal(message.content[2].type, "text")
      assert.matches(
        message.content[2].text,
        '^<reminder source="plugin:reminders" kind="nested">\nConcerns tool call r1 %(read_file%)%.'
      )
    end
  end)

  it("sends a note no call concerns after a batch as a system message", function()
    rb.test.process.fake("mutate", function()
      rb.test.fs.write("f.txt", "new\n")
      return { stdout = "" }
    end)
    local changed = "f.txt changed on disk after it was last read. Read it again before editing it."
    local function run(caps)
      local s = session({ files = { ["f.txt"] = "old\n" }, model_caps = { system_messages = caps } })
      turn_with(s, "read it", { read("f.txt") })
      turn_with(s, "change it", { { tool = "shell", input = { command = "mutate" } } })
      local requests = s:requests()
      return requests[#requests].wire
    end
    local wire = run(true)
    local tail = wire.messages[#wire.messages]
    assert.equal(tail.role, "system")
    assert.truthy(tail.content[1].text:find(changed, 1, true))
    assert.equal(wire.messages[#wire.messages - 1].role, "user")
    assert.equal(wire.messages[#wire.messages - 1].content[1].type, "tool_result")

    wire = run(false)
    tail = wire.messages[#wire.messages]
    assert.equal(tail.role, "user")
    assert.equal(tail.content[1].type, "tool_result")
    assert.equal(tail.content[2].type, "text")
    assert.truthy(tail.content[2].text:find(changed, 1, true))
  end)

  it("sends a mode note queued while idle behind the next user message", function()
    local s = session({ model_caps = { system_messages = true } })
    s:set_mode("plan")
    s:turn("go", { say() })
    local wire = s:requests()[1].wire
    assert.equal(#wire.messages, 2)
    assert.equal(wire.messages[1].role, "user")
    assert.equal(wire.messages[1].content[1].text, "go")
    assert.equal(wire.messages[2].role, "system")
    assert.equal(
      wire.messages[2].content[1].text,
      '<reminder source="plugin:reminders" kind="mode">\n' .. PLAN .. "\n</reminder>"
    )
  end)

  it("keeps the note where it was when the conversation goes on", function()
    local s = session({ model_caps = { system_messages = true } })
    s:set_mode("plan")
    s:turn("one", { say() })
    s:turn("two", { say() })
    local wire = s:requests()[2].wire
    assert.equal(wire.messages[2].role, "system")
    local roles = {}
    for _, message in ipairs(wire.messages) do
      roles[#roles + 1] = message.role
    end
    assert.same(roles, { "user", "system", "assistant", "user" })
  end)
end)

describe("the plugin", function()
  it("is on by default with every module", function()
    local s = session()
    local info
    for _, plugin in ipairs(s:plugins()) do
      if plugin.name == "reminders" then
        info = plugin
      end
    end
    assert.truthy(info, "reminders is loaded")
    assert.equal(info.enabled, true)
    assert.same(
      { info.opts.date, info.opts.mode, info.opts.model, info.opts.files, info.opts.nested },
      { true, true, true, true, true }
    )
    assert.equal(info.opts.files_max, 5)
    assert.equal(info.opts.nested_max_bytes, 8192)
  end)

  it("adds no tool and no prompt text", function()
    local s = session({ opts = { reminders = { date = false } } })
    local before = #s:tools()
    local with = session()
    assert.equal(#with:tools(), before)
  end)

  it("holds no grant and reads files only under the working directory", function()
    local s = session()
    for _, plugin in ipairs(s:plugins()) do
      if plugin.name == "reminders" then
        assert.same(plugin.grants, {})
        assert.same(plugin.capabilities.fs.read, { "$cwd" })
        assert.equal(plugin.capabilities.net, false)
        assert.equal(plugin.capabilities.process, false)
      end
    end
    assert.same(s:diagnostics(), {})
  end)
end)
