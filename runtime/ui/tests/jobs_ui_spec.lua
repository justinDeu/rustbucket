-- Background jobs on screen: the clock on a job's card, the status line, and
-- the /jobs view with its detail, its output and its keys. The clock is fixed
-- with `rb.ui.job_clock.now`, and time moves with `u:advance`.

local function joined(rows)
  return table.concat(rows, "\n")
end

local NOW = 10000

local function ui()
  local u = rb.test.ui({ size = { width = 110, height = 34 } })
  u:eval(string.format([[ require("rb.ui.job_clock").now = function() return %d end ]], NOW))
  return u
end

local function set_now(u, seconds)
  u:eval(string.format([[ require("rb.ui.job_clock").now = function() return %d end ]], seconds))
end

local function job(id, extra)
  local out = {
    id = id,
    command = "sleep " .. id,
    status = "running",
    started_at = NOW - 723,
    log_path = "/tmp/" .. id .. ".log",
    log_bytes = 0,
  }
  for key, value in pairs(extra or {}) do
    out[key] = value
  end
  return out
end

local function receive_list(u, jobs)
  u:receive({ JobList = { session_id = "s-1", jobs = jobs } })
end

local function started_call(u, id)
  u:receive({ MessageAdded = { message = {
    id = "a1", role = "Assistant", created_at = 1, content = {
      { type = "tool_use", id = "c1", name = "shell",
        input = { command = "cargo test --workspace", run_in_background = true } },
    },
  } } })
  u:receive({ MessageAdded = { message = {
    id = "r1", role = "Tool", created_at = 2, content = {
      { type = "tool_result", tool_use_id = "c1", tool_name = "shell", is_error = false,
        output = "Started background job " .. id .. ".\ncommand: cargo test --workspace\n"
          .. "log: /data/jobs/" .. id .. ".log\nThe command runs detached." },
    },
  } } })
end

-- The tail of a job's log, as `read_tail` hands it over.
local function stub_tail(u, lines, size)
  u:eval(string.format(
    [[ require("rb.ui.jobs").read_tail = function() return %s, %s end ]],
    lines and ("{" .. table.concat(lines, ",") .. "}") or "nil",
    size and tostring(size) or "nil"
  ))
end

describe("the job clock", function()
  it("says how long, in the units the agents list uses", function()
    local u = ui()
    local function f(seconds)
      return u:eval(string.format([[ return require("rb.ui.job_clock").format(%s) ]], seconds))
    end
    assert.equal("0s", f(0))
    assert.equal("59s", f(59))
    assert.equal("1m00s", f(60))
    assert.equal("12m03s", f(723))
    assert.equal("1h00m", f(3600))
    assert.equal("2h05m", f(7500))
    assert.equal("0s", f(-5), "a clock that ran backwards reads zero")
  end)

  it("counts a running job to now and a finished one to its end", function()
    local u = ui()
    local function describe(job_table)
      return u:eval(string.format([[
        local text = require("rb.ui.job_clock").describe(%s)
        return text
      ]], job_table))
    end
    assert.equal("running 12m03s", describe(string.format("{ status = 'running', started_at = %d }", NOW - 723)))
    assert.equal("exit 0 after 3m10s", describe("{ status = 'exited', exit_code = 0, started_at = 100, finished_at = 290 }"))
    assert.equal("exit 2 after 5s", describe("{ status = 'exited', exit_code = 2, started_at = 100, finished_at = 105 }"))
    assert.equal("signal 9 after 1m00s", describe("{ status = 'signaled', signal = 9, started_at = 0, finished_at = 60 }"))
    assert.equal("stopped after 2s", describe("{ status = 'killed', started_at = 0, finished_at = 2 }"))
  end)
end)

describe("a background job's card", function()
  it("shows the job and its log, and the clock follows the job", function()
    local u = ui()
    started_call(u, "job_dev")
    local screen = joined(u:text())
    assert.matches(screen, "Started cargo test")
    assert.matches(screen, "job_dev")
    assert.matches(screen, "/data/jobs/job_dev.log")
    assert.matches(screen, "/jobs shows its output and stops it")
    -- The daemon has not listed the job yet: the clock waits.
    assert.falsy(screen:find("running", 1, true))

    receive_list(u, { job("job_dev") })
    assert.matches(joined(u:text()), "job_dev  running 12m03s")

    set_now(u, NOW + 61)
    u:advance(1000)
    assert.matches(joined(u:text()), "job_dev  running 13m04s")
  end)

  it("asks for a frame each second while its job runs, and not after", function()
    local u = ui()
    -- The status line's segment asks as well: take it out, so a wake is the card's.
    u:eval([[
      rb.ui.statusline.segment("jobs", { render = function() return nil end })
      _G.WAKES = {}
      rb.ui.request_redraw_after = function(ms) table.insert(_G.WAKES, ms) end
    ]])
    started_call(u, "job_dev")
    receive_list(u, { job("job_dev") })
    assert.matches(joined(u:text()), "job_dev  running 12m03s")
    assert.same({ 1000 }, u:eval("return { _G.WAKES[1] }"), "a running clock wants its next second")

    receive_list(u, { job("job_dev", { status = "exited", exit_code = 0, finished_at = NOW - 700 }) })
    assert.matches(joined(u:text()), "job_dev  exit 0 after 23s")
    -- A frame draws what the last one left in the state: look at the next.
    u:eval("_G.WAKES = {}")
    u:advance(1000)
    assert.same({}, u:eval("return _G.WAKES"), "a finished clock wants nothing")
  end)

  it("ends the clock when the job ends", function()
    local u = ui()
    started_call(u, "job_dev")
    receive_list(u, { job("job_dev") })
    u:receive({ JobUpdated = { session_id = "s-1", job = job("job_dev", {
      status = "exited", exit_code = 0, finished_at = NOW - 723 + 190,
    }) } })
    assert.matches(joined(u:text()), "job_dev  exit 0 after 3m10s")
    set_now(u, NOW + 600)
    u:advance(5000)
    assert.matches(joined(u:text()), "job_dev  exit 0 after 3m10s", "a finished job's time stands still")
  end)

  it("says how a failed job ended", function()
    local u = ui()
    started_call(u, "job_dev")
    receive_list(u, { job("job_dev", { status = "exited", exit_code = 101, finished_at = NOW - 700 }) })
    assert.matches(joined(u:text()), "job_dev  exit 101 after 23s")
  end)
end)

describe("the status line", function()
  it("shows how long the longest-running job has run", function()
    local u = ui()
    receive_list(u, {
      job("job_new", { started_at = NOW - 5 }),
      job("job_dev"),
      job("job_done", { status = "exited", exit_code = 0, started_at = NOW - 9000, finished_at = NOW - 8000 }),
    })
    assert.matches(joined(u:text()), "jobs:2 12m03s")
    set_now(u, NOW + 57)
    u:advance(1000)
    assert.matches(joined(u:text()), "jobs:2 13m00s")
  end)

  it("asks for a frame each second while a job runs", function()
    local u = ui()
    u:eval([[
      _G.WAKES = {}
      rb.ui.request_redraw_after = function(ms) table.insert(_G.WAKES, ms) end
    ]])
    receive_list(u, { job("job_dev") })
    assert.same({ 1000 }, u:eval("return { _G.WAKES[1] }"))
  end)

  it("shows nothing and asks for nothing when no job runs", function()
    local u = ui()
    u:eval([[
      _G.WAKES = {}
      rb.ui.request_redraw_after = function(ms) table.insert(_G.WAKES, ms) end
    ]])
    receive_list(u, { job("job_done", { status = "exited", exit_code = 0, finished_at = NOW }) })
    u:advance(1000)
    assert.falsy(joined(u:text()):find("jobs:", 1, true))
    assert.same({}, u:eval("return _G.WAKES"))
  end)
end)

describe("/jobs", function()
  it("lists a restart blocker from another session and directs stop to its owner", function()
    local u = ui()
    u:command("/jobs")
    receive_list(u, {})
    u:receive({ DaemonSwap = { event = { kind = "waiting", generation = 2, elapsed_ms = 10, wait = {
      { kind = "job", session = "child-42", id = "job_web", title = "serve web", since = NOW - 7 },
      { kind = "job", session = "", title = "development", since = NOW },
    } } } })
    local screen = joined(u:text())
    assert.matches(screen, "child%-42")
    assert.matches(screen, "job_web")
    u:press("x")
    local sent
    for _, request in ipairs(u:sent()) do sent = request.KillJob or sent end
    assert.same({ session_id = "child-42", job_id = "job_web" }, sent)
    u:receive({ DaemonSwap = { event = { kind = "cancelled", generation = 2, reason = "owner" } } })
    assert.matches(joined(u:text()), "No background jobs")
  end)

  it("lists the jobs with their times", function()
    local u = ui()
    u:command("/jobs")
    receive_list(u, {
      job("job_old", { status = "exited", exit_code = 0, started_at = NOW - 900, finished_at = NOW - 710 }),
      job("job_dev"),
    })
    local screen = joined(u:text())
    assert.matches(screen, "1 running")
    assert.matches(screen, "1 ended")
    assert.matches(screen, "job_dev%s+running%s+%d%d:%d%d:%d%d%s+12m03s")
    assert.matches(screen, "job_old%s+exit 0%s+%d%d:%d%d:%d%d%s+3m10s")
  end)

  it("describes the selected running job and says it has no time limit", function()
    local u = ui()
    u:command("/jobs")
    stub_tail(u, { "'Compiling a'", "'test result: ok'" }, 3412)
    receive_list(u, { job("job_dev", {
      command = "cargo test --workspace 2>&1",
      cwd = "/work/rustbucket",
    }) })
    local screen = joined(u:text())
    assert.matches(screen, "status%s+running%s+12m03s elapsed")
    assert.matches(screen, "limit%s+none")
    assert.matches(screen, "started%s+%d%d%d%d%-%d%d%-%d%d %d%d:%d%d:%d%d")
    assert.matches(screen, "cwd%s+/work/rustbucket")
    assert.matches(screen, "command%s+cargo test %-%-workspace 2>&1")
    assert.matches(screen, "log%s+/tmp/job_dev.log")
    assert.matches(screen, "output%s+3.3 KiB in the log")
    assert.matches(screen, "Compiling a")
    assert.matches(screen, "test result: ok")
    -- The keys the view takes are in its footer.
    assert.matches(screen, "o open log")
    assert.matches(screen, "x stop")
    assert.matches(screen, "y copy log path")
  end)

  it("describes an ended job with its exit status and total time", function()
    local u = ui()
    u:command("/jobs")
    stub_tail(u, { "'done'" }, 5)
    receive_list(u, { job("job_old", {
      status = "exited", exit_code = 2, started_at = NOW - 900, finished_at = NOW - 710,
    }) })
    local screen = joined(u:text())
    assert.matches(screen, "status%s+exit 2%s+3m10s total")
    assert.matches(screen, "ended%s+%d%d%d%d%-%d%d%-%d%d")
    assert.falsy(screen:find("limit", 1, true), "an ended job has no limit to show")
  end)

  it("wraps a long command and leaves the rest of the view in place", function()
    local u = ui()
    u:command("/jobs")
    stub_tail(u, {}, 0)
    local command = "cargo test " .. string.rep("--features some_feature ", 12) .. "-- --nocapture"
    receive_list(u, { job("job_dev", { command = command }) })
    local screen = joined(u:text())
    assert.matches(screen, "command%s+cargo test %-%-features")
    assert.matches(screen, "log%s+/tmp/job_dev.log")
    assert.matches(screen, "output%s+empty in the log")
  end)

  it("says where the output goes when the log is empty", function()
    local u = ui()
    u:command("/jobs")
    stub_tail(u, {}, 0)
    receive_list(u, { job("job_dev", { command = "cargo test > /tmp/out.txt 2>&1" }) })
    local screen = joined(u:text()):gsub("%s+", " ")
    assert.matches(screen, "redirects its own output")

    stub_tail(u, {}, 0)
    receive_list(u, { job("job_dev", { command = "cargo test 2>&1" }) })
    screen = joined(u:text()):gsub("%s+", " ")
    assert.matches(screen, "Nothing yet")
    assert.falsy(screen:find("redirects", 1, true), "2>&1 only joins the streams")
  end)

  it("says so when the log file is not there", function()
    local u = ui()
    u:command("/jobs")
    stub_tail(u, nil, nil)
    receive_list(u, { job("job_dev") })
    assert.matches(joined(u:text()), "The log file does not exist yet")
  end)

  it("keeps the running clock moving", function()
    local u = ui()
    u:command("/jobs")
    stub_tail(u, {}, 0)
    receive_list(u, { job("job_dev") })
    assert.matches(joined(u:text()), "status%s+running%s+12m03s elapsed")
    set_now(u, NOW + 7)
    u:advance(1000)
    assert.matches(joined(u:text()), "status%s+running%s+12m10s elapsed")
  end)

  it("opens the log in the editor with o and Enter", function()
    local u = ui()
    u:eval([[
      _G.EDITED = {}
      rb.ui.edit_file = function(path)
        table.insert(_G.EDITED, path)
        return path ~= "/tmp/job_gone.log"
      end
    ]])
    u:command("/jobs")
    stub_tail(u, {}, 0)
    receive_list(u, { job("job_dev"), job("job_gone", { started_at = NOW - 800 }) })
    u:press("o")
    u:press("<CR>")
    assert.same({ "/tmp/job_dev.log", "/tmp/job_dev.log" }, u:eval("return _G.EDITED"))
    u:press("j")
    u:press("o")
    assert.matches(joined(u:text()), "no log file at /tmp/job_gone.log")
  end)

  it("copies the log path with y", function()
    local u = ui()
    u:command("/jobs")
    stub_tail(u, {}, 0)
    receive_list(u, { job("job_dev") })
    u:press("y")
    assert.same({ "/tmp/job_dev.log" }, u:clipboard())
  end)
end)

describe("the tail of a log", function()
  local function tail(content, count)
    local u = ui()
    return u:eval(string.format([[
      local file = io.tmpfile()
      file:write(%q)
      local lines, size = require("rb.ui.jobs").tail_of(file, %d)
      file:close()
      return { lines = lines, size = size }
    ]], content, count))
  end

  it("keeps the last lines in order", function()
    local out = tail("a\nb\nc\nd\n", 2)
    assert.same({ "c", "d" }, out.lines)
    assert.equal(8, out.size)
  end)

  it("drops trailing blank lines and takes a log with no newline at the end", function()
    assert.same({ "x", "y" }, tail("x\ny\n\n\n", 5).lines)
    assert.same({ "x", "y" }, tail("x\ny", 5).lines)
    assert.same({}, tail("", 5).lines)
  end)

  it("shows what a terminal would: no escapes, the last redraw of a line", function()
    local out = tail("\27[31mred\27[0m\nprogress 10%\rprogress 100%\nwith\ttab\n", 3)
    assert.same({ "red", "progress 100%", "with    tab" }, out.lines)
  end)

  it("reads only the end of a big log and drops the line it cut", function()
    local big = string.rep("0123456789\n", 3000) .. "last line\n"
    local out = tail(big, 2)
    assert.same({ "0123456789", "last line" }, out.lines)
    assert.equal(#big, out.size)
  end)
end)
