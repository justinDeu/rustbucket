-- Reading `git status --porcelain=v2 --branch`: the parser, and the helpers
-- the segment and the dedup share.
--
-- A status is a flat table: `repo`, and for a repository `branch` (absent
-- when the head is detached), `detached`, `commit` (the short id, absent
-- before the first commit), `upstream`, `ahead`, `behind`, `staged`,
-- `unstaged`, `untracked` and `conflicts`. A file with changes in both the
-- index and the work tree counts in `staged` and in `unstaged`.

local M = {}

local SHORT_COMMIT = 7

-- The status of a directory that is no repository.
function M.none()
  return { repo = false }
end

-- Count one entry line of kind `1` (changed) or `2` (renamed or copied): the
-- two letters after the kind are the index and the work tree state, and a
-- dot means no change on that side.
local function count_changed(status, line)
  local index = line:sub(3, 3)
  local tree = line:sub(4, 4)
  if index ~= "." and index ~= "" then
    status.staged = status.staged + 1
  end
  if tree ~= "." and tree ~= "" then
    status.unstaged = status.unstaged + 1
  end
end

-- Parse the output of `git status --porcelain=v2 --branch`. A line this does
-- not know is skipped, so a newer git that adds a header line breaks nothing.
function M.parse(output)
  local status = {
    repo = true,
    detached = false,
    ahead = 0,
    behind = 0,
    staged = 0,
    unstaged = 0,
    untracked = 0,
    conflicts = 0,
  }
  local head, oid
  for line in tostring(output):gmatch("[^\n]+") do
    local header = line:match("^# (.*)$")
    if header then
      local value = header:match("^branch%.oid (.+)$")
      if value then
        oid = value
      end
      value = header:match("^branch%.head (.+)$")
      if value then
        head = value
      end
      value = header:match("^branch%.upstream (.+)$")
      if value then
        status.upstream = value
      end
      local ahead, behind = header:match("^branch%.ab %+(%d+) %-(%d+)$")
      if ahead then
        status.ahead = tonumber(ahead)
        status.behind = tonumber(behind)
      end
    else
      local kind = line:sub(1, 2)
      if kind == "1 " or kind == "2 " then
        count_changed(status, line)
      elseif kind == "u " then
        status.conflicts = status.conflicts + 1
      elseif kind == "? " then
        status.untracked = status.untracked + 1
      end
    end
  end
  if head == "(detached)" then
    status.detached = true
  elseif head then
    status.branch = head
  end
  if oid and oid ~= "(initial)" then
    status.commit = oid:sub(1, SHORT_COMMIT)
  end
  return status
end

-- Whether two statuses say the same. They are flat, so a field walk is all
-- it takes.
function M.same(a, b)
  if type(a) ~= "table" or type(b) ~= "table" then
    return false
  end
  for key, value in pairs(a) do
    if b[key] ~= value then
      return false
    end
  end
  for key in pairs(b) do
    if a[key] == nil then
      return false
    end
  end
  return true
end

return M
