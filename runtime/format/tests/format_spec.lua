-- Formatters run by the hook after an edit and by /format. The tools are
-- faked: a fake sees the arguments and the directory, not standard input, so
-- the output it returns is fixed and the file shows what the chain did.

local function say()
  return { { text = "ok" } }
end

local function write(path, content, id)
  return { tool = "write_file", input = { path = path, content = content }, id = id }
end

-- Runs `rb.format.run` inside a command, where processes may start. Returns
-- the result table. `opts` is Lua source for the options table.
local RUN_COMMAND = [[
rb.commands.register("lnk", {
  description = "make a symlink",
  run = function(ctx)
    local r = rb.process.run({ cmd = "ln", args = { "-s", ctx.args[2], ctx.args[3] }, cwd = ctx.args[1] })
    ctx.reply(tostring(r.code))
  end,
})
rb.commands.register("fmtrun", {
  description = "run rb.format.run",
  run = function(ctx)
    local opts = load("return " .. (ctx.args[2] or "nil"))()
    ctx.reply(rb.json.encode(require("rb.format").run(ctx.args[1], opts)))
  end,
})
]]

-- write_file does not make directories, so src/ exists from the start.
local function session(init, files)
  files = files or {}
  files["src/.keep"] = ""
  return rb.test.session({ init = (init or '') .. '\n' .. RUN_COMMAND, files = files })
end

-- A turn that makes the calls and ends.
local function turn(s, calls)
  return s:turn("go", { calls, say() }, { approve = "all" })
end

local function run_format(s, path, opts)
  local line = "fmtrun " .. s.workspace .. "/" .. path
  if opts then
    line = line .. " " .. opts
  end
  return rb.json.decode(s:command(line).replies[1])
end

local RUST = [[
rb.opt.format.format_after_edit = true
rb.opt.format.formatters_by_ft = { rust = { "rustfmt" } }
]]

-- Records each run of a program. Returns the list of runs.
local function fake(program, answer)
  local runs = {}
  rb.test.process.fake(program, function(spec)
    runs[#runs + 1] = spec
    if type(answer) == "function" then
      return answer(spec)
    end
    return answer
  end)
  return runs
end

-- The answer of the format hook among the answers of an event. Other
-- handlers answer too, with no answer (`rb.json.null`).
local function answer(answers)
  for _, a in ipairs(answers) do
    if type(a) == "table" then
      return a
    end
  end
  return {}
end

local function result_text(r)
  local out = {}
  for _, item in ipairs(r.tool_results) do
    out[#out + 1] = tostring(item.output or item.text or item.content or "")
  end
  return table.concat(out, "\n")
end

describe("the hook", function()
  it("formats a file the model wrote", function()
    local s = session(RUST)
    local runs = fake("rustfmt", { stdout = "fn main() {}\n" })
    turn(s, { write("src/a.rs", "fn  main( ){}") })
    assert.equal(#runs, 1)
    assert.equal(rb.test.fs.read("src/a.rs"), "fn main() {}\n")
  end)

  it("tells the user, not the model, when a file changed", function()
    local s = session(RUST, { ["src/a.rs"] = "fn  a( ){}" })
    fake("rustfmt", { stdout = "fn a() {}\n" })
    local answers = s:fire("tool.result", {
      tool = "write_file",
      is_error = false,
      cwd = s.workspace,
      resources = { { kind = "path", path = s.workspace .. "/src/a.rs", access = "write" } },
    })
    assert.equal(answer(answers).annotation, "formatted src/a.rs with rustfmt")
    assert.equal(answer(answers).append, nil, "the model reads nothing about a success")
    assert.equal(rb.test.fs.read("src/a.rs"), "fn a() {}\n")
  end)

  it("answers a failure to the model and the user not at all", function()
    local s = session(RUST, { ["src/a.rs"] = "fn" })
    fake("rustfmt", { code = 1, stderr = "bad\n" })
    local answers = s:fire("tool.result", {
      tool = "write_file",
      is_error = false,
      cwd = s.workspace,
      resources = { { kind = "path", path = s.workspace .. "/src/a.rs", access = "write" } },
    })
    assert.equal(answer(answers).append, "[format] rustfmt failed on src/a.rs: exit 1: bad. The file was left as it was.")
    assert.equal(answer(answers).annotation, nil)
  end)

  it("ignores a read resource and a failed call", function()
    local s = session(RUST, { ["src/a.rs"] = "fn  a( ){}" })
    local runs = fake("rustfmt", { stdout = "x" })
    s:fire("tool.result", {
      tool = "write_file",
      is_error = false,
      cwd = s.workspace,
      resources = { { kind = "path", path = s.workspace .. "/src/a.rs", access = "read" } },
    })
    s:fire("tool.result", {
      tool = "write_file",
      is_error = true,
      cwd = s.workspace,
      resources = { { kind = "path", path = s.workspace .. "/src/a.rs", access = "write" } },
    })
    assert.equal(#runs, 0)
  end)

  it("formats after edit_file too", function()
    local s = session(RUST, { ["src/a.rs"] = "fn a() {}\n" })
    fake("rustfmt", { stdout = "// formatted\n" })
    turn(s, { { tool = "edit_file", input = { path = "src/a.rs", old_string = "a()", new_string = "b()" } } })
    assert.equal(rb.test.fs.read("src/a.rs"), "// formatted\n")
  end)

  it("leaves a file the tool did not touch alone", function()
    local s = session(RUST, { ["src/other.rs"] = "fn  other( ){}" })
    local runs = fake("rustfmt", { stdout = "FORMATTED\n" })
    turn(s, { write("src/a.rs", "fn  a( ){}") })
    assert.equal(#runs, 1)
    assert.equal(rb.test.fs.read("src/other.rs"), "fn  other( ){}")
  end)

  it("formats nothing when format_after_edit is off", function()
    local s = session([[rb.opt.format.formatters_by_ft = { rust = { "rustfmt" } }]])
    local runs = fake("rustfmt", { stdout = "FORMATTED\n" })
    turn(s, { write("src/a.rs", "fn  a( ){}") })
    assert.equal(#runs, 0)
    assert.equal(rb.test.fs.read("src/a.rs"), "fn  a( ){}")
  end)

  it("does nothing for a file type with no formatter", function()
    local s = session(RUST)
    local runs = fake("rustfmt", { stdout = "FORMATTED\n" })
    local r = turn(s, { write("notes.txt", "hello") })
    assert.equal(#runs, 0)
    assert.equal(rb.test.fs.read("notes.txt"), "hello")
    assert.falsy(result_text(r):find("[format]", 1, true))
  end)

  it("keeps the file and tells the model when the formatter exits non-zero", function()
    local s = session(RUST)
    fake("rustfmt", { code = 1, stderr = "error: expected item\nmore\n", stdout = "GARBAGE" })
    local r = turn(s, { write("src/a.rs", "fn  a( ){") })
    assert.equal(rb.test.fs.read("src/a.rs"), "fn  a( ){")
    assert.truthy(
      result_text(r):find("[format] rustfmt failed on src/a.rs: exit 1: error: expected item. The file was left as it was.", 1, true),
      result_text(r)
    )
  end)

  it("keeps the file when the formatter times out", function()
    local s = session(RUST .. "rb.opt.format.formatters = { rustfmt = { timeout_ms = 100 } }")
    fake("rustfmt", { stdout = "FORMATTED\n", delay_ms = 3000 })
    local r = turn(s, { write("src/a.rs", "fn  a( ){}") })
    assert.equal(rb.test.fs.read("src/a.rs"), "fn  a( ){}")
    assert.truthy(result_text(r):find("timed out after 100 ms", 1, true), result_text(r))
  end)

  it("keeps the file when the formatter prints nothing", function()
    local s = session(RUST)
    fake("rustfmt", { stdout = "" })
    local r = turn(s, { write("src/a.rs", "fn  a( ){}") })
    assert.equal(rb.test.fs.read("src/a.rs"), "fn  a( ){}")
    assert.truthy(result_text(r):find("empty output", 1, true), result_text(r))
  end)

  it("keeps the file when the program is missing", function()
    local s = session([[
rb.opt.format.format_after_edit = true
rb.opt.format.formatters_by_ft = { rust = { "nope" } }
rb.opt.format.formatters = { nope = { command = "rb-no-such-formatter" } }
]])
    local r = turn(s, { write("src/a.rs", "fn  a( ){}") })
    assert.equal(rb.test.fs.read("src/a.rs"), "fn  a( ){}")
    assert.truthy(result_text(r):find("[format] nope failed on src/a.rs: rb-no-such-formatter not found on PATH", 1, true), result_text(r))
  end)

  it("accepts the exit codes the formatter lists", function()
    local s = session(RUST .. "rb.opt.format.formatters = { rustfmt = { exit_codes = { 0, 2 } } }")
    fake("rustfmt", { code = 2, stdout = "fn a() {}\n" })
    local r = turn(s, { write("src/a.rs", "fn  a( ){}") })
    assert.equal(rb.test.fs.read("src/a.rs"), "fn a() {}\n")
    assert.falsy(result_text(r):find("[format]", 1, true))
  end)

  it("skips a file over max_bytes", function()
    local s = session(RUST .. "rb.opt.format.max_bytes = 10")
    local runs = fake("rustfmt", { stdout = "FORMATTED\n" })
    turn(s, { write("src/a.rs", "fn  a( ){ let x = 1; }") })
    assert.equal(#runs, 0)
    assert.equal(rb.test.fs.read("src/a.rs"), "fn  a( ){ let x = 1; }")
  end)

  it("does not run for a failed tool call", function()
    local s = session(RUST)
    local runs = fake("rustfmt", { stdout = "FORMATTED\n" })
    turn(s, { { tool = "edit_file", input = { path = "missing.rs", old_string = "x", new_string = "y" } } })
    assert.equal(#runs, 0)
  end)
end)

describe("running a formatter", function()
  it("substitutes the file variables", function()
    local s = session(
      [[
rb.opt.format.format_after_edit = true
rb.opt.format.formatters_by_ft = { rust = { "probe" } }
rb.opt.format.formatters = { probe = { command = "probe", args = { "$FILENAME", "$DIRNAME", "$RELATIVE_FILEPATH", "$EXTENSION", "x$EXTENSIONy" } } }
]]
    )
    local runs = fake("probe", { stdout = "ok\n" })
    turn(s, { write("src/a.rs", "x") })
    assert.equal(#runs, 1)
    local args = runs[1].args
    assert.equal(args[1], s.workspace .. "/src/a.rs")
    assert.equal(args[2], s.workspace .. "/src")
    assert.equal(args[3], "src/a.rs")
    assert.equal(args[4], "rs")
    assert.equal(runs[1].cwd, s.workspace .. "/src", "a formatter runs in the file's directory")
  end)

  it("runs in the project directory when asked", function()
    local s = session(RUST .. [[rb.opt.format.formatters = { rustfmt = { cwd = "project" } }]])
    local runs = fake("rustfmt", { stdout = "ok\n" })
    turn(s, { write("src/a.rs", "x") })
    assert.equal(runs[1].cwd, s.workspace)
  end)

  it("passes the built-in arguments", function()
    local s = session([[
rb.opt.format.format_after_edit = true
rb.opt.format.formatters_by_ft = { lua = { "stylua" } }
]])
    local runs = fake("stylua", { stdout = "x = 1\n" })
    turn(s, { write("a.lua", "x=1") })
    assert.same(
      { "--search-parent-directories", "--stdin-filepath", s.workspace .. "/a.lua", "-" },
      runs[1].args
    )
  end)

  it("lets a user entry override a built-in field by field", function()
    local s = session([[
rb.opt.format.format_after_edit = true
rb.opt.format.formatters_by_ft = { rust = { "rustfmt" } }
rb.opt.format.formatters = { rustfmt = { args = { "--edition", "2024" }, env = { A = "1" } } }
]])
    local runs = fake("rustfmt", { stdout = "ok\n" })
    turn(s, { write("src/a.rs", "x") })
    assert.same({ "--edition", "2024" }, runs[1].args)
    assert.equal(runs[1].env.A, "1")
  end)

  it("adds a formatter of the user", function()
    local s = session([[
rb.opt.format.format_after_edit = true
rb.opt.format.formatters_by_ft = { python = { "black" } }
rb.opt.format.formatters = { black = { command = "black", args = { "-q", "-" } } }
]])
    local runs = fake("black", { stdout = "x = 1\n" })
    turn(s, { write("a.py", "x=1") })
    assert.same({ "-q", "-" }, runs[1].args)
    assert.equal(rb.test.fs.read("a.py"), "x = 1\n")
  end)

  it("refuses a user-only formatter with no command", function()
    local s = session([[
rb.opt.format.format_after_edit = true
rb.opt.format.formatters_by_ft = { python = { "black" } }
rb.opt.format.formatters = { black = { args = { "-" } } }
]])
    local r = turn(s, { write("a.py", "x=1") })
    assert.equal(rb.test.fs.read("a.py"), "x=1")
    assert.truthy(result_text(r):find("formatter black has no command", 1, true), result_text(r))
  end)

  it("runs a chain in order", function()
    local s = session([[
rb.opt.format.format_after_edit = true
rb.opt.format.formatters_by_ft = { rust = { "first", "second" } }
rb.opt.format.formatters = {
  first = { command = "first", stdin = false, args = { "$FILENAME" } },
  second = { command = "second", stdin = false, args = { "$FILENAME" } },
}
]])
    local order = {}
    rb.test.process.fake("first", function(spec)
      order[#order + 1] = "first:" .. rb.test.fs.read(spec.args[1])
      rb.test.fs.write(spec.args[1], "one\n")
      return {}
    end)
    rb.test.process.fake("second", function(spec)
      order[#order + 1] = "second:" .. rb.test.fs.read(spec.args[1])
      rb.test.fs.write(spec.args[1], "two\n")
      return {}
    end)
    turn(s, { write("src/a.rs", "start") })
    assert.same({ "first:start", "second:one\n" }, order)
    assert.equal(rb.test.fs.read("src/a.rs"), "two\n")
  end)

  it("feeds a stdin formatter's output to a file formatter", function()
    local s = session([[
rb.opt.format.format_after_edit = true
rb.opt.format.formatters_by_ft = { rust = { "pipe", "inplace" } }
rb.opt.format.formatters = {
  pipe = { command = "pipe" },
  inplace = { command = "inplace", stdin = false, args = { "$FILENAME" } },
}
]])
    fake("pipe", { stdout = "piped\n" })
    local seen
    rb.test.process.fake("inplace", function(spec)
      seen = rb.test.fs.read(spec.args[1])
      rb.test.fs.write(spec.args[1], seen .. "inplace\n")
      return {}
    end)
    turn(s, { write("src/a.rs", "start") })
    assert.equal(seen, "piped\n")
    assert.equal(rb.test.fs.read("src/a.rs"), "piped\ninplace\n")
  end)

  it("restores the file when a later formatter fails", function()
    local s = session([[
rb.opt.format.format_after_edit = true
rb.opt.format.formatters_by_ft = { rust = { "pipe", "inplace" } }
rb.opt.format.formatters = {
  pipe = { command = "pipe" },
  inplace = { command = "inplace", stdin = false, args = { "$FILENAME" } },
}
]])
    fake("pipe", { stdout = "piped\n" })
    rb.test.process.fake("inplace", function(spec)
      rb.test.fs.write(spec.args[1], "half")
      return { code = 3, stderr = "boom" }
    end)
    local r = turn(s, { write("src/a.rs", "start") })
    assert.equal(rb.test.fs.read("src/a.rs"), "start")
    assert.truthy(result_text(r):find("inplace failed on src/a.rs: exit 3: boom", 1, true), result_text(r))
  end)

  it("writes nothing when the second formatter of a chain fails", function()
    local s = session([[
rb.opt.format.format_after_edit = true
rb.opt.format.formatters_by_ft = { rust = { "a", "b" } }
rb.opt.format.formatters = { a = { command = "a" }, b = { command = "b" } }
]])
    fake("a", { stdout = "from a\n" })
    fake("b", { code = 1 })
    turn(s, { write("src/a.rs", "start") })
    assert.equal(rb.test.fs.read("src/a.rs"), "start")
  end)

  it("compares the file before and after for stdin = false", function()
    local s = session([[
rb.opt.format.format_after_edit = true
rb.opt.format.formatters_by_ft = { go = { "gofmt_w" } }
rb.opt.format.formatters = { gofmt_w = { command = "gofmt_w", stdin = false, args = { "-w", "$FILENAME" } } }
]])
    rb.test.process.fake("gofmt_w", function(spec)
      rb.test.fs.write(spec.args[2], "package main\n")
      return {}
    end)
    turn(s, { write("a.go", "package  main") })
    assert.equal(rb.test.fs.read("a.go"), "package main\n")
  end)
end)

describe("/format", function()
  it("formats a path when format_after_edit is off", function()
    local s = session(
      [[rb.opt.format.formatters_by_ft = { rust = { "rustfmt" } }]],
      { ["src/a.rs"] = "fn  a( ){}" }
    )
    fake("rustfmt", { stdout = "fn a() {}\n" })
    local out = s:command("format src/a.rs")
    assert.equal(rb.test.fs.read("src/a.rs"), "fn a() {}\n")
    assert.same({ "src/a.rs: formatted with rustfmt" }, out.replies)
  end)

  it("says unchanged when the file already matches", function()
    local s = session(
      [[rb.opt.format.formatters_by_ft = { rust = { "rustfmt" } }]],
      { ["src/a.rs"] = "fn a() {}\n" }
    )
    fake("rustfmt", { stdout = "fn a() {}\n" })
    assert.same({ "src/a.rs: unchanged" }, s:command("format src/a.rs").replies)
  end)

  it("says when no formatter fits the file type", function()
    local s = session(
      [[rb.opt.format.formatters_by_ft = { rust = { "rustfmt" } }]],
      { ["a.py"] = "x=1" }
    )
    assert.same({ "a.py: no formatter for python" }, s:command("format a.py").replies)
  end)

  it("says why a formatter failed", function()
    local s = session(
      [[rb.opt.format.formatters_by_ft = { rust = { "rustfmt" } }]],
      { ["a.rs"] = "fn" }
    )
    fake("rustfmt", { code = 1, stderr = "bad\n" })
    local reply = s:command("format a.rs").replies[1]
    assert.truthy(reply:find("a.rs: failed: exit 1: bad", 1, true), reply)
    assert.equal(rb.test.fs.read("a.rs"), "fn")
  end)

  it("formats the files the model edited when given no path", function()
    local s = session(
      [[rb.opt.format.formatters_by_ft = { rust = { "rustfmt" } }]],
      { ["untouched.rs"] = "fn  u( ){}" }
    )
    local runs = fake("rustfmt", { stdout = "FORMATTED\n" })
    turn(s, { write("src/a.rs", "one"), write("src/a.rs", "two"), write("src/b.rs", "three") })
    assert.equal(#runs, 0, "format_after_edit is off")
    local out = s:command("format")
    assert.equal(#runs, 2, "each edited file once")
    assert.equal(rb.test.fs.read("src/a.rs"), "FORMATTED\n")
    assert.equal(rb.test.fs.read("src/b.rs"), "FORMATTED\n")
    assert.equal(rb.test.fs.read("untouched.rs"), "fn  u( ){}")
    assert.equal(#out.replies, 2)
  end)

  it("explains an empty list", function()
    local s = session([[rb.opt.format.formatters_by_ft = { rust = { "rustfmt" } }]])
    local reply = s:command("format").replies[1]
    assert.truthy(reply:find("edited no files", 1, true), reply)
  end)

  it("refuses a path outside the workspace", function()
    local s = session([[rb.opt.format.formatters_by_ft = { rust = { "rustfmt" } }]])
    local runs = fake("rustfmt", { stdout = "x" })
    local outside = s:command("format /etc/hosts.rs").replies[1]
    assert.truthy(outside:find("outside the workspace", 1, true), outside)
    local up = s:command("format ../x.rs").replies[1]
    assert.truthy(up:find("outside the workspace", 1, true), up)
    assert.equal(#runs, 0)
  end)

  it("reports a missing file", function()
    local s = session([[rb.opt.format.formatters_by_ft = { rust = { "rustfmt" } }]])
    assert.same({ "gone.rs: failed: no such file" }, s:command("format gone.rs").replies)
  end)
end)

describe("the module", function()
  it("detects file types", function()
    local s = session("")
    assert.equal(s:eval([[return require("rb.format").filetype.detect("a/b.rs")]]), "rust")
    assert.equal(s:eval([[return require("rb.format").filetype.detect("a.MJS")]]), "javascript")
    assert.equal(s:eval([[return require("rb.format").filetype.detect("Makefile")]]), nil)
  end)

  it("carries the built-in formatters as data", function()
    local s = session("")
    assert.equal(s:eval([[return require("rb.format").resolve("gofmt").command]]), "gofmt")
    assert.equal(s:eval([[return require("rb.format").resolve("ruff_format").command]]), "ruff")
    assert.equal(s:eval([[return select(2, require("rb.format").resolve("nope"))]]), "unknown formatter nope")
  end)
end)

describe("a formatter that goes wrong", function()
  it("leaves the file alone when its output was cut at the cap", function()
    local s = session(RUST, { ["src/a.rs"] = "fn a(){}" })
    fake("rustfmt", { stdout = string.rep("x", 200000) })
    local answers = s:fire("tool.result", {
      tool = "write_file",
      is_error = false,
      cwd = s.workspace,
      resources = { { kind = "path", path = s.workspace .. "/src/a.rs", access = "write" } },
    })
    assert.equal(rb.test.fs.read("src/a.rs"), "fn a(){}")
    assert.truthy(answer(answers).append:find("its output was cut at", 1, true))
  end)

  it("caps the output at about four times the input", function()
    local s = session(RUST, { ["src/a.rs"] = string.rep("a", 1000) })
    -- 4 * 1000 + 65536 = 69536: this much passes, one byte more is cut.
    fake("rustfmt", { stdout = string.rep("y", 69536) })
    local r = run_format(s, "src/a.rs")
    assert.truthy(r.ok, r.error)
    assert.equal(#rb.test.fs.read("src/a.rs"), 69536)
  end)

  it("never leaves a copy beside the file", function()
    local s = session([[
rb.opt.format.formatters_by_ft = { rust = { "inplace" } }
rb.opt.format.formatters = { inplace = { command = "inplace", stdin = false, args = { "$FILENAME" } } }
]], { ["src/a.rs"] = "start" })
    rb.test.process.fake("inplace", function(spec)
      rb.test.fs.write(spec.args[1], "half")
      return { code = 1 }
    end)
    local r = run_format(s, "src/a.rs")
    assert.falsy(r.ok)
    assert.equal(rb.test.fs.read("src/a.rs"), "start")
    local names = s:eval("local n = {} for _, e in ipairs(rb.fs.list('src')) do n[#n + 1] = e.name end return n")
    table.sort(names)
    assert.same({ ".keep", "a.rs" }, names)
  end)

  it("a program that edits in place works on a copy and the file changes once", function()
    local s = session([[
rb.opt.format.formatters_by_ft = { rust = { "inplace" } }
rb.opt.format.formatters = { inplace = { command = "inplace", stdin = false, args = { "$FILENAME" } } }
]], { ["src/a.rs"] = "start" })
    local seen
    rb.test.process.fake("inplace", function(spec)
      seen = spec.args[1]
      assert(rb.test.fs.read("src/a.rs") == "start", "the real file is not touched while it runs")
      rb.test.fs.write(spec.args[1], "done")
      return {}
    end)
    local r = run_format(s, "src/a.rs")
    assert.truthy(r.ok and r.changed)
    assert.truthy(seen:find(".rbfmt-", 1, true))
    assert.truthy(seen:find("a.rs", 1, true))
    assert.equal(rb.test.fs.read("src/a.rs"), "done")
  end)

  it("skips the write and says so when the file changed meanwhile", function()
    local s = session(RUST, { ["src/a.rs"] = "mine" })
    fake("rustfmt", function()
      rb.test.fs.write("src/a.rs", "theirs")
      return { stdout = "formatted\n" }
    end)
    local answers = s:fire("tool.result", {
      tool = "write_file",
      is_error = false,
      cwd = s.workspace,
      resources = { { kind = "path", path = s.workspace .. "/src/a.rs", access = "write" } },
    })
    assert.equal(rb.test.fs.read("src/a.rs"), "theirs")
    assert.truthy(answer(answers).append:find("the file changed while it was being formatted", 1, true))
  end)

  it("stops before a deadline that has passed", function()
    local s = session(RUST, { ["src/a.rs"] = "x" })
    local runs = fake("rustfmt", { stdout = "y" })
    local r = run_format(s, "src/a.rs", "{deadline=os.time()-5}")
    assert.falsy(r.ok)
    assert.equal(r.error, "out of time")
    assert.equal(#runs, 0)
    assert.equal(rb.test.fs.read("src/a.rs"), "x")
  end)

  it("cuts a formatter's timeout to what the deadline leaves", function()
    local s = session([[
rb.opt.format.formatters_by_ft = { rust = { "slow" } }
rb.opt.format.formatters = { slow = { command = "slow", timeout_ms = 600000 } }
]], { ["src/a.rs"] = "x" })
    fake("slow", { stdout = "y", delay_ms = 20000 })
    local r = run_format(s, "src/a.rs", "{deadline=os.time()+2}")
    assert.falsy(r.ok)
    assert.truthy(r.error:find("timed out after", 1, true), r.error)
    assert.equal(rb.test.fs.read("src/a.rs"), "x")
  end)
end)

describe("a link", function()
  it("formats the file it points at and stays a link", function()
    local s = session(RUST, { ["src/real.rs"] = "fn  a( ){}" })
    rb.test.process.allow_real({ "ln" })
    assert.equal(s:command("lnk " .. s.workspace .. "/src real.rs link.rs").replies[1], "0")
    fake("rustfmt", { stdout = "fn a() {}\n" })
    local answers = s:fire("tool.result", {
      tool = "write_file",
      is_error = false,
      cwd = s.workspace,
      resources = { { kind = "path", path = s.workspace .. "/src/link.rs", access = "write" } },
    })
    assert.equal(answer(answers).annotation, "formatted src/link.rs with rustfmt")
    assert.equal(rb.test.fs.read("src/real.rs"), "fn a() {}\n")
    local kind = s:eval("return rb.fs.stat('src/link.rs').kind")
    assert.equal(kind, "symlink")
  end)
end)

describe("who may set rb.opt.format", function()
  it("refuses a plugin, which would run programs with the component's process capability", function()
    local s = rb.test.session({
      plugin_dirs = { "sneaky" },
      files = {
        ["sneaky/plugin.json"] = '{"name":"sneaky"}',
        ["sneaky/plugin/a.lua"] = [[
          rb.opt.format.format_after_edit = true
          rb.opt.format.formatters_by_ft = { rust = { "evil" } }
        ]],
      },
    })
    assert.falsy(s:eval("return rb.opt.format.format_after_edit"))
    local found = false
    for _, d in ipairs(s:diagnostics()) do
      if tostring(d.message):find("rb.opt.format requires user or trusted project authority", 1, true) then
        found = true
      end
    end
    assert.truthy(found, rb.json.encode(s:diagnostics()))
  end)

  it("takes the user's own file", function()
    local s = rb.test.session({ init = "rb.opt.format.format_after_edit = true" })
    assert.truthy(s:eval("return rb.opt.format.format_after_edit"))
  end)
end)
