-- The history ring of the message core: the messages that were emitted,
-- newest last, as many as `rb.opt.ui.messages.history` keeps. A message
-- emitted again with the same id is replaced in its slot; an update patches
-- the record where it sits. Nothing here routes or shows: the core asks,
-- the ring answers.

local M = {}

local records = {}
local by_id = {}

---Add `record`, keeping at most `cap` messages: the oldest go first. A cap
---of 0 stores nothing.
---@param record table
---@param cap integer
function M.push(record, cap)
  records[#records + 1] = record
  by_id[record.id] = record
  while #records > cap do
    local oldest = table.remove(records, 1)
    by_id[oldest.id] = nil
  end
end

---Put the fresh `record` in the slot the id already holds. The position and
---the first `at` stay: a message that keeps coming back is one entry.
---@param record table
---@return boolean replaced
function M.replace(record)
  local old = by_id[record.id]
  if old == nil then
    return false
  end
  for index = 1, #records do
    if records[index] == old then
      records[index] = record
      break
    end
  end
  by_id[record.id] = record
  return true
end

---The record of `id` as it sits, nil when the ring holds none.
---@param id string|integer
---@return table?
function M.get(id)
  return by_id[id]
end

---Drop the record of `id`, when the ring holds one.
---@param id string|integer
function M.remove(id)
  local record = by_id[id]
  if record == nil then
    return
  end
  by_id[id] = nil
  for index = 1, #records do
    if records[index] == record then
      table.remove(records, index)
      return
    end
  end
end

---A shallow copy of `record`, its `progress` copied with it. Callers may
---change a copy; the ring keeps its own.
---@param record table
---@return table
local function copy(record)
  local out = {}
  for key, value in pairs(record) do
    out[key] = value
  end
  if type(record.progress) == "table" then
    local progress = {}
    for key, value in pairs(record.progress) do
      progress[key] = value
    end
    out.progress = progress
  end
  return out
end

---The records `matches` holds for, newest first, at most `limit` of them.
---`matches` is `rb.ui.msg.routes.matches` with the query's filter, which a
---Lua query may have handed as a function.
---@param matches fun(filter: table|function, msg: table): boolean
---@param filter table|function
---@param limit integer?
---@return table[]
function M.query(matches, filter, limit)
  local out = {}
  for index = #records, 1, -1 do
    local record = records[index]
    if matches(filter, record) then
      out[#out + 1] = copy(record)
      if limit ~= nil and #out >= limit then
        break
      end
    end
  end
  return out
end

---How many messages the ring holds.
---@return integer
function M.count()
  return #records
end

---Empty the ring. Nothing is shown or taken down: the ring only answers.
function M.clear()
  records = {}
  by_id = {}
end

return M
