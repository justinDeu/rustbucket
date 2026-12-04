-- A file the model read or wrote changed on disk since. The file tools keep
-- when and what they saw of each file (`rb.session.read_files`). A request
-- compares that with the disk, and a file that differs gets a note.
--
-- The key holds the file's modification time on disk, so one change is one
-- note whatever the number of requests, a second change after a re-read is
-- a second note, and the seam's dedup keeps each to one.

local hash = require("rb.reminders.hash")

local M = {}

-- The files looked at in one request, most recently read first. A session
-- that read thousands of files pays for the newest.
M.CHECKED = 256
-- Paths named in the note about the files past `files_max`.
M.NAMED = 10

function M.text(path)
  return path .. " changed on disk after it was last read. Read it again before editing it."
end

function M.more_text(paths)
  local shown = {}
  for i = 1, math.min(#paths, M.NAMED) do
    shown[i] = paths[i]
  end
  local text = string.format(
    "%d more files changed on disk after they were last read: %s",
    #paths,
    table.concat(shown, ", ")
  )
  if #paths > #shown then
    text = text .. string.format(" and %d others", #paths - #shown)
  end
  return text .. ". Read them again before editing them."
end

-- What the model sees of a path: relative to the working directory when it
-- is inside.
local function shown(path, cwd)
  if cwd and cwd ~= "" then
    local rel = rb.path.relative(path, cwd)
    if rel and rel ~= "." and rel:sub(1, 3) ~= "../" and rel ~= ".." then
      return rel
    end
  end
  return path
end

-- The files whose content is no longer what the session read: another
-- modification time, and another SHA-256 (a touch changes nothing the model
-- needs to know). A file the plugin may not read, or one that is gone, is
-- left out.
local function changed(files)
  table.sort(files, function(a, b)
    return a.read_at > b.read_at
  end)
  local out = {}
  for i = 1, math.min(#files, M.CHECKED) do
    local file = files[i]
    local ok, stat = pcall(rb.fs.stat, file.path)
    if ok and stat and stat.kind == "file" and stat.mtime_ns ~= file.mtime_ns then
      local hashed, sha = pcall(rb.fs.sha256, file.path)
      if hashed and sha ~= file.sha256 then
        out[#out + 1] = { path = file.path, mtime_ns = stat.mtime_ns }
      end
    end
  end
  table.sort(out, function(a, b)
    return a.path < b.path
  end)
  return out
end

function M.install(opts)
  rb.on("context.inject", function(ctx)
    local files = rb.session.read_files()
    if #files == 0 then
      return nil
    end
    local notes = {}
    local rest = {}
    for _, file in ipairs(changed(files)) do
      local name = shown(file.path, ctx.cwd)
      if #notes < opts.files_max then
        notes[#notes + 1] = {
          key = string.format("files.%s.%d", hash.of(file.path), file.mtime_ns),
          kind = "files",
          text = M.text(name),
        }
      else
        rest[#rest + 1] = name
      end
    end
    if #rest > 0 then
      notes[#notes + 1] = { key = "files.more", kind = "files", text = M.more_text(rest) }
    end
    return notes
  end)
end

return M
