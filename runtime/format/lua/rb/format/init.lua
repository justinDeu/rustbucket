-- Run formatters on one file, the way conform.nvim does. A formatter is data
-- (`builtin.lua`, `rb.opt.format.formatters`). The file is
-- written once, after the whole chain succeeded, so a failure leaves it as it
-- was.

local builtin = require("rb.format.builtin")
local filetype = require("rb.format.filetype")

local M = {}

M.builtin = builtin
M.filetype = filetype

local DEFAULT_TIMEOUT_MS = 10000
local FIELDS = { "command", "args", "stdin", "exit_codes", "timeout_ms", "cwd", "env" }

-- A value of `rb.opt` as a plain table. The options are views, and a key that
-- is not set reads as a view too, so only `pairs` tells what is there.
local function plain(value)
  if type(value) ~= "table" and type(value) ~= "userdata" then
    return value
  end
  local out = {}
  for key, inner in pairs(value) do
    out[key] = plain(inner)
  end
  return out
end

-- `rb.opt.format`, read afresh so a reload shows.
local function options()
  return plain(rb.opt.format)
end

M.options = options

-- A field of a table: nil when the table or key is absent.
local function field(tbl, key)
  if type(tbl) ~= "table" then
    return nil
  end
  return tbl[key]
end

local deep_copy = require("rb.util.tbl").deep_copy

-- The formatter `name`, or nil and the reason. The built-in definition is the
-- base and the user's entry in `rb.opt.format.formatters` wins field by field.
---@param name string
---@param config table?
---@return table? definition
---@return string? reason
function M.resolve(name, config)
  config = config or options()
  local out = {}
  local user = field(field(config, "formatters"), name)
  local sources = { builtin[name], user }
  for i = 1, 2 do
    local source = sources[i]
    for _, key in ipairs(FIELDS) do
      local value = field(source, key)
      if value ~= nil then
        out[key] = deep_copy(value)
      end
    end
  end
  if out.command == nil then
    if builtin[name] == nil and user == nil then
      return nil, "unknown formatter " .. name
    end
    return nil, "formatter " .. name .. " has no command"
  end
  out.name = name
  if out.stdin == nil then
    out.stdin = true
  end
  if out.cwd == nil then
    out.cwd = "file"
  end
  return out
end

-- The formatter names `formatters_by_ft` gives the file type of `path`, and
-- the file type.
---@param path string
---@param config table?
---@return string[] names
---@return string? filetype
function M.formatters_for(path, config)
  local ft = filetype.detect(path)
  if ft == nil then
    return {}, nil
  end
  local names = field(field(config or options(), "formatters_by_ft"), ft)
  if names == nil then
    return {}, ft
  end
  return deep_copy(names), ft
end

local function first_line(text)
  for line in (text or ""):gmatch("[^\r\n]+") do
    if line:match("%S") then
      return line
    end
  end
  return nil
end

local function substitute(arg, vars)
  return (arg:gsub("%$([%u_]+)", function(key)
    return vars[key]
  end))
end

local function context(path, cwd)
  local relative = rb.path.relative(path, cwd) or path
  return {
    filename = path,
    dirname = rb.path.dirname(path),
    relative = relative,
    extension = rb.path.ext(path),
    cwd = cwd,
  }
end

local function expand_args(def, ctx)
  local args = def.args or {}
  local vars = {
    FILENAME = ctx.filename,
    DIRNAME = ctx.dirname,
    RELATIVE_FILEPATH = ctx.relative,
    EXTENSION = ctx.extension,
  }
  local out = {}
  for i, arg in ipairs(args) do
    out[i] = substitute(tostring(arg), vars)
  end
  return out
end

local function allowed(codes, code)
  for _, ok in ipairs(codes or { 0 }) do
    if ok == code then
      return true
    end
  end
  return false
end

local temp_count = 0

-- The milliseconds left until `deadline` (a time of `os.time`), or nil for no
-- limit. `os.time` counts whole seconds, so this is off by up to a second
-- the safe way: the formatter never runs past the deadline by more.
local function remaining_ms(deadline)
  if deadline == nil then
    return nil
  end
  return (deadline - os.time()) * 1000
end

-- Run one formatter. Returns nil on success, or the reason it failed.
-- `state.content` is the text the formatter starts from and, on success, the
-- text it made. The file itself is not touched: a program that works on a
-- file works on a copy beside it, so a timeout or a kill leaves nothing
-- half rewritten.
local function run_one(def, cwd, state, path, deadline)
  local command = def.command
  local timeout = def.timeout_ms or DEFAULT_TIMEOUT_MS
  local left = remaining_ms(deadline)
  if left ~= nil then
    if left < 200 then
      return "out of time"
    end
    timeout = math.min(timeout, left)
  end
  local filename, copy = path, nil
  if not def.stdin then
    temp_count = temp_count + 1
    copy = rb.path.join(rb.path.dirname(path), string.format(".rbfmt-%d-%d-%s", os.time(), temp_count, rb.path.basename(path)))
    rb.fs.write(copy, state.content)
    filename = copy
  end
  local ctx = context(filename, cwd)
  local spec = {
    cmd = command,
    args = expand_args(def, ctx),
    cwd = def.cwd == "project" and cwd or ctx.dirname,
    env = def.env,
    timeout_ms = timeout,
  }
  if def.stdin then
    spec.stdin = state.content
    -- A formatter's output is about the size of its input. A cap well above
    -- that catches a runaway; a cut output is never written back.
    spec.max_output_bytes = 4 * #state.content + 65536
  end
  local ok, result = pcall(rb.process.run, spec)
  local reason
  if not ok then
    -- Looked up after the failed start: a runner that fakes programs has none
    -- of them on PATH.
    if rb.process.which(command) == nil then
      reason = command .. " not found on PATH"
    else
      reason = "could not start " .. command .. ": " .. tostring(result)
    end
  elseif result.timed_out then
    reason = "timed out after " .. timeout .. " ms"
  elseif result.code == nil or not allowed(def.exit_codes, result.code) then
    reason = result.code ~= nil and ("exit " .. result.code) or ("killed by " .. tostring(result.signal))
    local line = first_line(result.stderr)
    if line then
      reason = reason .. ": " .. line
    end
  elseif def.stdin and result.truncated then
    reason = "its output was cut at " .. spec.max_output_bytes .. " bytes"
  elseif def.stdin and result.stdout == "" and state.content ~= "" then
    reason = "empty output"
  elseif def.stdin then
    state.content = result.stdout
  else
    local read_ok, text = pcall(rb.fs.read, copy)
    if read_ok then
      state.content = text
    else
      reason = "could not read the result back: " .. tostring(text)
    end
  end
  if copy then
    pcall(rb.fs.remove, copy)
  end
  return reason
end

-- Format the file at absolute `path`. `opts`: `cwd` (the session's directory,
-- default the file's), `formatters` (names, in place of `formatters_by_ft`),
-- `deadline` (a time of `os.time` the whole run must end by; each formatter's
-- timeout shrinks to what is left).
-- A link is followed: the file it points at is formatted and the link stays.
-- The result is written once, after the whole chain succeeded, and only if
-- the file still holds what was read.
-- Returns `{ ok, changed, formatter, error }`. `formatter` joins the names
-- that ran, and names the one that failed when `ok` is false. `skipped` is
-- set, with `ok` true, when nothing ran and why: `no_formatter` carries the
-- file type in `filetype`.
---@param path string
---@param opts { cwd: string?, formatters: string[]?, deadline: integer? }?
---@return { ok: boolean, changed: boolean, formatter: string?, error: string?, skipped: string?, filetype: string? }
function M.run(path, opts)
  opts = opts or {}
  local config = options()
  local cwd = opts.cwd or rb.path.dirname(path)
  local names, ft = opts.formatters, filetype.detect(path)
  if names == nil then
    names, ft = M.formatters_for(path, config)
  end
  if #names == 0 then
    return { ok = true, changed = false, skipped = "no_formatter", filetype = ft }
  end

  local real_ok, real = pcall(rb.fs.realpath, path)
  if not real_ok then
    return { ok = false, changed = false, error = tostring(real) }
  end
  if real == nil then
    return { ok = false, changed = false, error = "not a file" }
  end
  local stat_ok, stat = pcall(rb.fs.stat, real)
  if not stat_ok or stat == nil or stat.kind ~= "file" then
    return { ok = false, changed = false, error = "not a file" }
  end
  local max = field(config, "max_bytes") or 1048576
  if stat.size > max then
    return { ok = true, changed = false, skipped = "too_large", filetype = ft }
  end
  local read_ok, original = pcall(rb.fs.read, real)
  if not read_ok then
    return { ok = false, changed = false, error = "could not read the file: " .. tostring(original) }
  end

  local state = { content = original }
  local ran = {}
  local failure
  for _, name in ipairs(names) do
    local def, why = M.resolve(name, config)
    ran[#ran + 1] = name
    if def == nil then
      failure = why
    else
      local call_ok, err = pcall(run_one, def, cwd, state, real, opts.deadline)
      if call_ok then
        failure = err
      else
        failure = tostring(err)
      end
    end
    if failure then
      break
    end
  end

  local joined = table.concat(ran, "+")
  if failure then
    return { ok = false, changed = false, formatter = ran[#ran], error = failure }
  end
  if state.content == original then
    return { ok = true, changed = false, formatter = joined }
  end
  -- Someone else may have written the file while the formatters ran.
  local again_ok, again = pcall(rb.fs.read, real)
  if not again_ok or again ~= original then
    return {
      ok = false,
      changed = false,
      formatter = joined,
      error = "the file changed while it was being formatted, so it was left as it is",
    }
  end
  local write_ok, err = pcall(rb.fs.write, real, state.content)
  if not write_ok then
    return { ok = false, changed = false, formatter = joined, error = "could not write the file: " .. tostring(err) }
  end
  return { ok = true, changed = true, formatter = joined }
end

-- Format `path` with the formatters its file type has in `formatters_by_ft`.
---@param path string
---@param opts { cwd: string? }?
---@return { ok: boolean, changed: boolean, formatter: string?, error: string?, skipped: string?, filetype: string? }
function M.format_path(path, opts)
  return M.run(path, opts)
end

return M
