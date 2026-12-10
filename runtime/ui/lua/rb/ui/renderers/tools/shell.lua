-- The shell family of the tool surface (`runtime/doc/surfaces.md`, "tool"):
-- the `shell` and `bash` tools, whose card folds the command and its output
-- together. Installs the family's built-ins into the dispatch table the
-- surface's init.lua owns: `require("rb.ui.renderers.tools.shell").install(M,
-- dispatch, diff)`.

local M = {}

-- Parse the text format emitted by src/tools/shell.rs:
--   status: {code}
--   stdout:
--   {content}
--
--   stderr:
--   {content}
--
-- A command that went on as a background job has a note after a marker line:
--   ...stderr content
--
--   @@job@@
--   {note}
-- Keep the marker in sync with `JOB_NOTE_MARKER` in src/tools/shell.rs.
--
-- Returns { status = int|nil, stdout = string, stderr = string, note =
-- string|nil } or nil.
local JOB_NOTE_MARKER = "@@job@@"

local function parse_shell_result(text)
  if type(text) ~= "string" then
    return nil
  end
  -- Quick rejection: shell results always start with "status: ".
  if not text:find("^status:%s*") or not text:find("\nstdout:\n", 1, true) then
    return nil
  end

  local note
  local body, trailer = text:match("^(.-)\n\n" .. JOB_NOTE_MARKER .. "\n(.*)$")
  if body then
    text = body
    note = trailer
  end

  local status_str = text:match("^status:%s*(%-?%d+)")
  local status
  if status_str then
    status = tonumber(status_str)
  else
    return nil
  end

  local stdout_text = ""
  local stderr_text = ""

  -- Extract stdout: everything between "stdout:\n" and "\n\nstderr:\n".
  -- The Rust format is: "status: N\nstdout:\n{content}\n\nstderr:\n{content}".
  -- Preserve content newlines; the compact preview counts logical output lines.
  local stdout_start = text:find("stdout:\n", 1, true)
  if stdout_start then
    local content_start = stdout_start + #"stdout:\n"
    local stderr_marker = text:find("\n\nstderr:\n", content_start, true)
    if stderr_marker then
      stdout_text = text:sub(content_start, stderr_marker - 1)
    else
      -- No stderr section; everything after stdout: is stdout.
      stdout_text = text:sub(content_start)
    end
  end

  -- Extract stderr: everything after "stderr:\n".
  local stderr_start = text:find("\nstderr:\n", 1, true)
  if stderr_start then
    local content_start = stderr_start + #"\nstderr:\n"
    stderr_text = text:sub(content_start)
  end

  return {
    status = status,
    stdout = stdout_text,
    stderr = stderr_text,
    note = note,
  }
end

-- The job a result started, as its id and log path, or nil. A call with
-- `run_in_background` answers "Started background job <id>." and a command
-- that left processes behind carries the id in its note.
local function job_of(text, parsed)
  if type(text) == "string" then
    local id = text:match("^Started background job (%S-)%.\n")
    if id then
      return id, text:match("\nlog: ([^\n]+)")
    end
  end
  local note = parsed and parsed.note
  if type(note) == "string" then
    local id, log = note:match("background job (%S+) %(log: (.-)%)%.")
    if id then
      return id, log
    end
  end
  return nil
end

-- The rows that stand for a job: its id with a clock that runs while the job
-- does (`rb.ui.job_clock` fills it each frame), the log, and where to look.
-- `clock_only` keeps the first row, for a card that says the rest already.
local function job_rows(T, ctx, id, log, first, clock_only)
  local opts = ctx.opts or {}
  local clock = require("rb.ui.job_clock")
  local room = math.max(8, (ctx.width or 80) - 12)
  local rows = {
    {
      kind = "line",
      spans = {
        { text = T.gutter(opts, first), style = "ui.tool.connector" },
        { text = id .. "  ", style = clock.ID_STYLE },
        clock.placeholder(),
      },
    },
  }
  if clock_only then
    return rows
  end
  if type(log) == "string" and log ~= "" then
    rows[#rows + 1] = {
      kind = "line",
      spans = {
        { text = T.gutter(opts, false), style = "ui.tool.connector" },
        { text = "log " .. rb.ui.text.ellipsize(log, room, true), style = "ui.tool.summary" },
      },
    }
  end
  rows[#rows + 1] = {
    kind = "line",
    spans = {
      { text = T.gutter(opts, false), style = "ui.tool.connector" },
      { text = "/jobs shows its output and stops it", style = "ui.tool.hint" },
    },
  }
  return rows
end

-- The command of a call, whatever field carried it.
local function command_of(input)
  if type(input) ~= "table" then
    return nil
  end
  local command = input.command or input.cmd
  if type(command) == "string" and command ~= "" then
    return command
  end
  return nil
end

-- The compact card's open body: the command, one highlighted row per line,
-- and the directory when the model named one.
local function card_rows(T, vm, ctx)
  if not vm.fold.open then
    return {}
  end
  local command = command_of(vm.input)
  if not command then
    return {}
  end
  local opts = ctx.opts or {}
  local rows = {
    {
      kind = "line",
      spans = {
        { text = T.gutter(opts, true), style = "ui.tool.label" },
        { text = "Command:", style = "ui.tool.label" },
      },
    },
  }
  local highlighted = rb.ui.highlight.lines("bash", command)
  for index, text in ipairs(T.split_lines(command)) do
    local spans = { { text = T.gutter(opts, false), style = "ui.tool.connector" } }
    local tokens = highlighted and highlighted[index]
    if tokens then
      for _, token in ipairs(rb.ui.markdown.shell_tokens(tokens)) do
        spans[#spans + 1] = {
          text = token.text,
          style = token.group and rb.ui.markdown.syntax_style(token.group) or "ui.tool.cmd",
        }
      end
    else
      spans[#spans + 1] = { text = text, style = "ui.tool.cmd" }
    end
    rows[#rows + 1] = { kind = "line", spans = spans }
  end
  local workdir = vm.input.workdir
  if type(workdir) == "string" and workdir ~= "" then
    rows[#rows + 1] = {
      kind = "line",
      spans = {
        { text = T.gutter(opts, false), style = "ui.tool.connector" },
        { text = "Directory: " .. workdir, style = "ui.tool.summary" },
      },
    }
  end
  return rows
end

-- The compact card's result tail: the exit line and the job note first, then
-- the output — the whole of it when the fold is open, the last lines of it
-- when it is not. The stderr joins the text it belongs to.
local function compact_result_rows(T, vm, ctx, parsed)
  local started, log = job_of(vm.result.text, parsed)
  if started and not parsed then
    return job_rows(T, ctx, started, log, true)
  end
  local opts = ctx.opts or {}
  local open = vm.fold.open
  local failed = vm.result.is_error == true
  local width = math.max(1, (ctx.width or 80) - 4)
  local style = failed and "ui.tool.output.err" or "ui.tool.summary"
  local rows = {}
  local function row(text, first, row_style)
    rows[#rows + 1] = {
      kind = "line",
      spans = {
        { text = T.gutter(opts, first), style = row_style or "ui.tool.connector" },
        {
          text = open and text or rb.ui.text.ellipsize(text:gsub("%c", " "), width),
          style = row_style or style,
        },
      },
    }
  end

  local output = vm.result.text
  if parsed then
    output = parsed.stdout == "<empty>" and "" or parsed.stdout
    if parsed.stderr ~= "" and parsed.stderr ~= "<empty>" then
      output = output
        .. (output ~= "" and output:sub(-1) ~= "\n" and "\n" or "")
        .. "stderr:\n" .. parsed.stderr
    end
    if parsed.status ~= 0 then
      row("exit " .. parsed.status, true, "ui.tool.output.err")
    end
    if parsed.note then
      row(parsed.note, true)
    end
  end
  -- Drop only the terminal newline, not genuine blank output lines.
  if output:sub(-1) == "\n" then
    output = output:sub(1, -2)
  end
  local lines = T.split_lines(output)
  local shown = open and #lines or math.min(#lines, 3)
  local first = open and 1 or #lines - shown + 1
  for i = first, first + shown - 1 do
    row(lines[i], i == first)
  end
  if #lines == 0 then
    row(T.hints.no_output(opts, failed), true)
  end
  if #lines > shown then
    row(T.hints.expand(opts, #lines - shown), false, "ui.tool.hint")
  elseif not open and #lines > 0 then
    -- A wide logical line is clipped even when no line was omitted.
    for _, line in ipairs(lines) do
      if rb.ui.text.width(line) > width then
        row(T.hints.details(opts, true), false, "ui.tool.hint")
        break
      end
    end
  end
  if open then
    row(T.hints.details(opts, false), false, "ui.tool.hint")
  end
  if started then
    for _, job_row in ipairs(job_rows(T, ctx, started, log, false, true)) do
      rows[#rows + 1] = job_row
    end
  end
  return rows
end

-- A result card of its own: the exit line when the command failed, the
-- stdout under the connector, then stderr and the job note.
local function standalone_result_rows(T, vm, ctx, parsed)
  local started, log = job_of(nil, parsed)
  local opts = ctx.opts or {}
  local open = vm.fold.open
  local is_error = vm.result.is_error == true
  local style = T.output_style(vm)
  local rows = {}

  -- Non-zero exit code: show prominently.
  if parsed.status ~= 0 then
    rows[#rows + 1] = {
      kind = "line",
      spans = {
        { text = T.gutter(opts, true), style = "ui.tool.output.err" },
        { text = "exit " .. tostring(parsed.status), style = "ui.tool.output.err" },
      },
    }
  end

  local stdout = parsed.stdout
  if stdout == "" or stdout == "<empty>" then
    if parsed.status == 0 then
      rows[#rows + 1] = {
        kind = "line",
        spans = {
          { text = T.gutter(opts, #rows == 0), style = "ui.tool.connector" },
          { text = T.hints.no_output(opts, is_error), style = style },
        },
      }
    end
  else
    local lines = T.trim_lines(T.split_lines(stdout))
    local total = #lines
    local function add(line_text)
      rows[#rows + 1] = {
        kind = "line",
        spans = {
          { text = T.gutter(opts, #rows == 0), style = "ui.tool.connector" },
          { text = line_text, style = style },
        },
      }
    end
    if not open then
      -- Collapsed: a short preview. Both the line count AND the per-line
      -- character cap matter — a single minified-JSON line would otherwise
      -- wrap to the same height in both fold states.
      local shown = math.min(total, T.collapsed_lines(opts, vm.tool))
      local clipped = false
      for idx = 1, shown do
        local preview = T.truncate_chars(lines[idx], 160)
        if preview ~= lines[idx] then
          clipped = true
        end
        add(preview)
      end
      if total > shown or clipped then
        rows[#rows + 1] = {
          kind = "line",
          spans = {
            { text = T.gutter(opts, false) .. "… ", style = "ui.tool.hint" },
            {
              text = T.hints.expand(opts, total > shown and total - shown or nil),
              style = "ui.tool.hint",
            },
          },
        }
      end
    else
      for _, line_text in ipairs(lines) do
        add(line_text)
      end
      if total > 20 then
        rows[#rows + 1] = {
          kind = "line",
          spans = {
            { text = T.gutter(opts, false) .. "… ", style = "ui.tool.hint" },
            { text = T.hints.collapse(opts, total), style = "ui.tool.hint" },
          },
        }
      end
    end
  end

  -- Stderr: only when non-empty and not the "<empty>" placeholder.
  local stderr = parsed.stderr
  if stderr ~= "" and stderr ~= "<empty>" then
    for _, line_text in ipairs(T.trim_lines(T.split_lines(stderr))) do
      rows[#rows + 1] = {
        kind = "line",
        spans = {
          { text = T.gutter(opts, false), style = "ui.tool.output.err" },
          { text = line_text, style = "ui.tool.output.err" },
        },
      }
    end
  end

  -- The note on a command that went on as a background job.
  if type(parsed.note) == "string" and parsed.note ~= "" then
    for _, note_line in ipairs(T.split_lines(parsed.note)) do
      rows[#rows + 1] = {
        kind = "line",
        spans = {
          { text = T.gutter(opts, false), style = "ui.tool.hint" },
          { text = note_line, style = "ui.tool.hint" },
        },
      }
    end
  end
  if started then
    for _, job_row in ipairs(job_rows(T, ctx, started, log, false, true)) do
      rows[#rows + 1] = job_row
    end
  end

  return rows
end

function M.install(T, dispatch, diff)
  dispatch.summary.shell = function(input)
    local command = command_of(input)
    if not command then
      return nil
    end
    local summary = T.truncate_chars((command:gsub("%s+", " ")), 120)
    -- Where it ran, when the model said.
    local workdir = type(input) == "table" and input.workdir or nil
    if type(workdir) == "string" and workdir:match("%S") then
      summary = summary .. "  (in " .. workdir .. ")"
    end
    return summary
  end
  dispatch.summary.bash = dispatch.summary.shell

  dispatch.header.shell = function(vm, ctx)
    -- The open card carries the directory, so the header shows the command
    -- alone, as bash tokens.
    local background = type(vm.input) == "table" and vm.input.run_in_background == true
    return T.compact_header(vm, ctx, vm.result and (background and "Started" or "Ran") or "Running", nil,
      command_of(vm.input))
  end
  dispatch.header.bash = dispatch.header.shell

  dispatch.card.shell = function(vm, ctx)
    return card_rows(T, vm, ctx)
  end
  dispatch.card.bash = dispatch.card.shell

  dispatch.result.shell = function(vm, ctx)
    local text = vm.result and vm.result.text or ""
    local parsed = parse_shell_result(text)
    if vm.compact then
      return compact_result_rows(T, vm, ctx, parsed)
    end
    if not parsed then
      local started, log = job_of(text, nil)
      return started and job_rows(T, ctx, started, log, true) or nil
    end
    return standalone_result_rows(T, vm, ctx, parsed)
  end
  dispatch.result.bash = dispatch.result.shell
end

return M
