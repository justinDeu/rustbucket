-- The model walks into a directory with an instruction file of its own. The
-- system prompt holds the files from the filesystem root down to the working
-- directory. A file below it (`sub/AGENTS.md`) is read when the model first
-- reads, edits or writes a file in that directory or under it, and arrives
-- as a note attached to that call.
--
-- `tool.result` finds the files and puts them in the session's state, the
-- next `context.inject` reads them and makes the notes, since a note may
-- only name a call of the batch that just ran. The session's state holds
-- the files noted so far, so each is noted once. A compaction summarizes the
-- notes away and clears that set: the next touch notes the file again.

local hash = require("rb.reminders.hash")

local M = {}

-- The tools whose call is the model reaching into a directory.
local TOOLS = { "read_file", "edit_file", "write_file" }
-- What `on_result` reads of a result. The output, up to the whole capped
-- text, never crosses into Lua.
local FIELDS = { "tool_use_id", "is_error", "cwd", "input", "resources" }
-- The text of the note for the file at `path`: the framing of the system
-- prompt's instruction files, with the bytes cut at `max`.
function M.text(path, dir, content, max)
  local total = #content
  local body = content:gsub("^%s+", ""):gsub("%s+$", "")
  local cut = false
  if #body > max then
    local stop = max
    -- Do not end in the middle of a UTF-8 sequence.
    while stop > 0 do
      local byte = body:byte(stop + 1)
      if byte == nil or byte < 0x80 or byte >= 0xC0 then
        break
      end
      stop = stop - 1
    end
    body = body:sub(1, stop):gsub("%s+$", "")
    cut = true
  end
  local lines = {
    "The instructions below are for work in " .. dir .. " and below. Apply them as you apply the instruction files in the system prompt.",
    '<instructions path="' .. path .. '">',
  }
  if body ~= "" then
    lines[#lines + 1] = body
  end
  if cut then
    lines[#lines + 1] = string.format(
      "[truncated: showing the first %d of %d bytes. Read the file for the rest.]",
      #body,
      total
    )
  end
  lines[#lines + 1] = "</instructions>"
  return table.concat(lines, "\n")
end

-- The directories from the one under `cwd` down to the file's own, as
-- absolute paths. Empty for a file outside `cwd`, or in it directly: the
-- working directory's file is in the system prompt.
function M.chain(cwd, file)
  local rel = rb.path.relative(file, cwd)
  if rel == nil or rel == "." or rel == ".." or rel:sub(1, 3) == "../" then
    return {}
  end
  local parts = {}
  for part in rel:gmatch("[^/]+") do
    parts[#parts + 1] = part
  end
  local dirs = {}
  local dir = cwd
  for i = 1, #parts - 1 do
    if parts[i] == ".git" then
      break
    end
    dir = rb.path.join(dir, parts[i])
    dirs[#dirs + 1] = dir
  end
  return dirs
end

-- The path of the instruction file in `dir`, if it has one. A link counts:
-- `rb.fs.read` refuses one that leaves the working directory.
local function instruction_file(dir)
  -- The names are the system prompt's: `rb.opt.prompt.instruction_files`.
  for _, name in ipairs(rb.prompt.instruction_files()) do
    local path = rb.path.join(dir, name)
    local ok, stat = pcall(rb.fs.stat, path)
    if ok and stat and (stat.kind == "file" or stat.kind == "symlink") then
      return path
    end
  end
  return nil
end

-- The files of the call that are paths under the working directory.
local function touched(ctx)
  local paths = {}
  for _, resource in ipairs(ctx.resources or {}) do
    if resource.kind == "path" then
      paths[#paths + 1] = resource.path
    end
  end
  -- A working directory reached through a link has resource paths with the
  -- link resolved, so the path the model wrote counts as well.
  local given = type(ctx.input) == "table" and ctx.input.path
  if type(given) == "string" and given ~= "" then
    paths[#paths + 1] = rb.path.normalize(rb.path.is_absolute(given) and given or rb.path.join(ctx.cwd, given))
  end
  return paths
end

local function on_result(ctx)
  if ctx.is_error or not ctx.cwd or ctx.cwd == "" then
    return
  end
  local cwd = rb.path.normalize(ctx.cwd)
  local dirs = {}
  for _, path in ipairs(touched(ctx)) do
    dirs = M.chain(cwd, path)
    if #dirs > 0 then
      break
    end
  end
  if #dirs == 0 then
    return
  end
  local own = {}
  for _, path in ipairs(touched(ctx)) do
    own[path] = true
  end
  local noted = rb.session.state.get("noted") or {}
  local pending = rb.session.state.get("pending") or {}
  local changed = false
  for _, dir in ipairs(dirs) do
    local file = instruction_file(dir)
    if file and not noted[file] then
      noted[file] = true
      changed = true
      -- The model has this file in front of it: it read or wrote it.
      if not own[file] then
        pending[#pending + 1] = { id = ctx.tool_use_id, path = file, dir = dir }
      end
    end
  end
  if changed then
    rb.session.state.set("noted", noted)
    rb.session.state.set("pending", pending)
  end
end

-- How many directories `dir` is below `cwd`.
local function depth(dir, cwd)
  local rel = rb.path.relative(dir, cwd) or dir
  local n = 0
  for _ in rel:gmatch("[^/]+") do
    n = n + 1
  end
  return n
end

local function notes_for(ctx, opts)
  local pending = rb.session.state.get("pending")
  if pending == nil or #pending == 0 then
    return nil
  end
  rb.session.state.set("pending", nil)
  local batch = {}
  for _, call in ipairs(ctx.last_batch or {}) do
    batch[call.tool_use_id] = true
  end
  local notes = {}
  for _, entry in ipairs(pending) do
    local ok, content = pcall(rb.fs.read, entry.path)
    if ok and content:match("%S") then
      local note = {
        key = "nested." .. hash.of(entry.path),
        kind = "nested",
        -- The seam orders by priority, then by key. The files of one call
        -- read from the most general to the most specific, as the system
        -- prompt's do.
        priority = -depth(entry.dir, ctx.cwd),
        text = M.text(entry.path, rb.path.relative(entry.dir, ctx.cwd) or entry.dir, content, opts.nested_max_bytes),
        -- The file comes from the repository. The seam marks a note that
        -- reads like an order to the model.
        untrusted = true,
      }
      if batch[entry.id] then
        note.attach = entry.id
      end
      notes[#notes + 1] = note
    end
  end
  return notes
end

function M.install(opts)
  -- Called for the file tools only, with no output.
  rb.on("tool.result", on_result, { match = TOOLS, fields = FIELDS })
  rb.on("context.inject", function(ctx)
    if ctx.reason == "compact" then
      rb.session.state.set("noted", nil)
    end
    return notes_for(ctx, opts)
  end)
end

return M
