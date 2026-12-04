-- The UI half of the git plugin: the statusline segment and the diff window.
-- The segment reads the status the session half sent with
-- `rb.emit("status", ...)`, which a render finds as
-- `state.plugins.git.status`.

local M = {}

local BRANCH_CELLS = 28

-- The status the daemon half last sent for the session on screen, or nil.
function M.status(state)
  local plugins = type(state) == "table" and state.plugins or nil
  local mine = type(plugins) == "table" and plugins.git or nil
  local status = type(mine) == "table" and mine.status or nil
  if type(status) == "table" and status.repo == true then
    return status
  end
  return nil
end

local function count(status, key)
  local n = tonumber(status[key])
  return n and n > 0 and math.floor(n) or 0
end

-- `main ↑2 ●3 +1`: the branch (`@abc1234` for a detached head), commits
-- ahead of and behind the upstream, then files changed in the work tree (●),
-- staged (+), untracked (?) and in conflict (!). Counts of zero are left out.
function M.segment_text(status)
  local name = status.branch
  if type(name) ~= "string" or name == "" then
    if type(status.commit) == "string" and status.commit ~= "" then
      name = "@" .. status.commit
    else
      return nil
    end
  end
  local parts = { rb.ui.text.ellipsize(name, BRANCH_CELLS) }
  for _, mark in ipairs({
    { "↑", "ahead" },
    { "↓", "behind" },
    { "●", "unstaged" },
    { "+", "staged" },
    { "?", "untracked" },
    { "!", "conflicts" },
  }) do
    local n = count(status, mark[2])
    if n > 0 then
      parts[#parts + 1] = mark[1] .. n
    end
  end
  return table.concat(parts, " ")
end

function M.render_segment(state)
  local status = M.status(state)
  if not status then
    return nil
  end
  local text = M.segment_text(status)
  if not text then
    return nil
  end
  local style = "body.dim"
  if count(status, "conflicts") > 0 then
    style = "status.err"
  elseif count(status, "unstaged") + count(status, "staged") + count(status, "untracked") > 0 then
    style = "ui.statusline.git.dirty"
  end
  return { text = text, style = style }
end

-- The rows of a diff: the stat block that `git diff --stat` prints first,
-- then the patch. Returns `{ text, style }` pairs.
function M.rows(text)
  local rows = {}
  local in_patch = false
  -- Git ends its output with a line end, which starts no further row.
  text = text:gsub("\n$", "")
  for _, line in ipairs(require("rb.util.str").split_lines(text)) do
    local style
    if line:find("^diff %-%-") then
      in_patch = true
      style = "diff.header"
    elseif not in_patch then
      style = line:find("^ %d+ files? changed") and "body.dim" or "body"
    elseif line:find("^@@") then
      style = "diff.hunk"
    elseif line:find("^%+%+%+ ") or line:find("^%-%-%- ") or line:find("^index ")
      or line:find("^new file") or line:find("^deleted file") or line:find("^similarity ")
      or line:find("^rename ") or line:find("^old mode") or line:find("^new mode") then
      style = "diff.header"
    elseif line:sub(1, 1) == "+" then
      style = "diff.ins"
    elseif line:sub(1, 1) == "-" then
      style = "diff.del"
    else
      style = "diff.context"
    end
    rows[#rows + 1] = { text = (line:gsub("\t", "    ")), style = style }
  end
  return rows
end

-- Open the window for a `diff` reply of the daemon half: the rows in a
-- scroll view, where the view is and whether git's output was cut under it.
-- The rows are built once; the window renders on a key (`redraw = "manual"`).
function M.open_diff(reply, args)
  local kit = rb.ui.kit
  local rows = {}
  for i, row in ipairs(M.rows(reply.text)) do
    rows[i] = { row }
  end
  local title = "git diff"
  if #args > 0 then
    title = title .. " " .. table.concat(args, " ")
  end
  local scroll = kit.Scroll.new({ rows = rows, wrap = false })
  -- The line under the view: `1-20 of 300`, and the cut when there was one.
  local Position = kit.Component:extend("GitDiffPosition")
  function Position:render()
    local info = scroll:info()
    local first = math.min(info.total, info.top + 1)
    local last = math.min(info.total, info.top + info.height)
    local line = kit.text.line({ { text = string.format("%d-%d of %d", first, last, info.total), style = "ui.muted" } })
    if reply.truncated then
      line:append(string.format("  cut at %d bytes", tonumber(reply.max_bytes) or 0), "ui.warn")
    end
    return line
  end
  local win = kit.Win.new({
    name = "git.diff",
    style = "float",
    width = "90%",
    title = title,
    redraw = "manual",
    child = scroll,
    keys = {
      ["<Space>"] = { "page_down", desc = "page" },
      b = { "page_up", desc = "page" },
    },
    render = function()
      return kit.layout.col({
        { child = scroll, size = { grow = 1 } },
        { child = Position.new(), size = 1 },
      })
    end,
  })
  return win:mount()
end

-- Ask the daemon half for the diff and show it. An empty diff and an error
-- are notices.
function M.show_diff(args)
  rb.ui.request("git", "diff", { args = rb.json.array(args) }, {
    timeout_ms = 30000,
    on_reply = function(reply, err)
      if err then
        rb.ui.notify({ text = "/diff: " .. tostring(err), level = "error" })
      elseif type(reply) ~= "table" then
        rb.ui.notify({ text = "/diff: no answer", level = "error" })
      elseif reply.error then
        rb.ui.notify({ text = tostring(reply.error), level = "warn" })
      elseif reply.empty then
        rb.ui.notify({ text = "No changes." })
      else
        M.open_diff(reply, args)
      end
    end,
  })
end

return M
