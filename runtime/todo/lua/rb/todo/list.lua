-- The todo list as data: checking what the model sends, counting, the one
-- line the model reads back, what changed, and the notes it is given.
-- Pure functions, so the specs can run them without a session.

local M = {}

-- The caps keep one `rb.emit` payload (64 KiB) and one session record
-- (256 KiB) below their limits: a list the plugin took is always one it can
-- send.
M.MAX_ITEMS = 100
M.MAX_CONTENT = 500
M.MAX_BYTES = 32768
M.MAX_CHANGES = 50

local STATUSES = { pending = true, in_progress = true, completed = true }

local function noun(n)
  return n == 1 and "item" or "items"
end

local trimmed = require("rb.util.str").trim

local function refuse(message)
  return nil, "Todo list not updated: " .. message
end

-- The list the call sends, as plain items, or nil and the error the model
-- reads. The schema has checked the types already: this checks what a
-- schema of the shipped subset cannot.
function M.validate(todos)
  if type(todos) ~= "table" then
    return refuse("todos must be a list.")
  end
  if #todos > M.MAX_ITEMS then
    return refuse(string.format("%d items, at most %d.", #todos, M.MAX_ITEMS))
  end
  local list = {}
  local active = 0
  for index, item in ipairs(todos) do
    if type(item) ~= "table" or type(item.content) ~= "string" then
      return refuse(string.format("item %d has no content.", index))
    end
    local content = trimmed(item.content)
    if content == "" then
      return refuse(string.format("item %d has no content.", index))
    end
    if utf8.len(content) == nil or utf8.len(content) > M.MAX_CONTENT then
      return refuse(string.format("item %d is longer than %d characters.", index, M.MAX_CONTENT))
    end
    if not STATUSES[item.status] then
      return refuse(string.format("item %d has the status %q.", index, tostring(item.status)))
    end
    if item.status == "in_progress" then
      active = active + 1
    end
    local entry = { content = content, status = item.status }
    if type(item.active_form) == "string" then
      local form = trimmed(item.active_form)
      if form ~= "" and utf8.len(form) ~= nil and utf8.len(form) <= M.MAX_CONTENT then
        entry.active_form = form
      end
    end
    list[#list + 1] = entry
  end
  if active > 1 then
    return refuse(string.format("%d items are in_progress, at most 1 may be.", active))
  end
  if #rb.json.encode(list) > M.MAX_BYTES then
    return refuse(string.format("the list is over %d bytes.", M.MAX_BYTES))
  end
  return list
end

-- total, completed, in_progress and open (everything not completed).
function M.counts(list)
  local completed, active = 0, 0
  for _, item in ipairs(list) do
    if item.status == "completed" then
      completed = completed + 1
    elseif item.status == "in_progress" then
      active = active + 1
    end
  end
  return { total = #list, completed = completed, in_progress = active, open = #list - completed }
end

-- The answer the model reads: one line.
function M.summary(list)
  local counts = M.counts(list)
  if counts.total == 0 then
    return "Todo list cleared."
  end
  return string.format(
    "Todo list updated: %d of %d completed, %d in progress.",
    counts.completed,
    counts.total,
    counts.in_progress
  )
end

-- What `new` changed against `old`, matching items by their content:
-- `added`, `started`, `completed`, `reopened` and `removed`, in the order of
-- the new list with the removed items last. Items with equal content match
-- in order.
function M.changes(old, new)
  local waiting = {}
  for _, item in ipairs(old) do
    local queue = waiting[item.content] or {}
    queue[#queue + 1] = item.status
    waiting[item.content] = queue
  end
  local changes = {}
  for _, item in ipairs(new) do
    local queue = waiting[item.content]
    local before = queue and table.remove(queue, 1)
    local op
    if before == nil then
      op = "added"
    elseif before ~= item.status then
      if item.status == "completed" then
        op = "completed"
      elseif item.status == "in_progress" then
        op = "started"
      else
        op = "reopened"
      end
    end
    if op then
      changes[#changes + 1] = { op = op, content = item.content, active_form = item.active_form }
    end
  end
  for _, item in ipairs(old) do
    local queue = waiting[item.content]
    if queue and #queue > 0 then
      table.remove(queue, 1)
      changes[#changes + 1] = { op = "removed", content = item.content }
    end
  end
  return changes
end

-- The data a UI renderer draws the call from. The model never sees it.
function M.display(old, new)
  local counts = M.counts(new)
  local changes = M.changes(old, new)
  local shown = {}
  for index = 1, math.min(#changes, M.MAX_CHANGES) do
    shown[index] = changes[index]
  end
  return {
    total = counts.total,
    completed = counts.completed,
    in_progress = counts.in_progress,
    changes = shown,
    more = #changes - #shown,
  }
end

-- The note that restates the list after a compaction.
function M.reminder(list)
  local rows = { "These are the items of your todo list:" }
  for _, item in ipairs(list) do
    local mark = item.status == "completed" and "[x]" or "[ ]"
    local suffix = item.status == "in_progress" and " (in progress)" or ""
    rows[#rows + 1] = string.format("- %s %s%s", mark, item.content, suffix)
  end
  return table.concat(rows, "\n")
end

-- The note that asks the model to look at a list it left alone.
function M.nudge(open, turns)
  return string.format(
    "The todo list has %d open %s and was last updated %d %s ago.",
    open,
    noun(open),
    turns,
    turns == 1 and "turn" or "turns"
  )
end

return M
