-- What every built-in picker reads out of the shared `picker` surface's
-- options: one option read for one picker id, and the column pass that
-- leaves an all-empty column out.

-- One `rb.opt.ui.picker` option for one picker. A function-valued option
-- is called with `{ id = id }` and may answer for this picker alone (a
-- title string, a hint boolean, a list of column names) or with the map
-- the option takes, keyed by picker id.
local function opt(id, key)
  local value = rb.ui.surface.opt("picker", key, { id = id })
  if type(value) == "table" and value[1] == nil then
    return value[id]
  end
  return value
end

-- A column that is empty in every row is left out, so an unknown figure
-- (a cost the client does not hold, a count no IPC carries) costs no width.
local function drop_empty_columns(items, count)
  if count == 0 then
    return
  end
  local empty = {}
  for at = 1, count do
    empty[at] = true
  end
  for _, item in ipairs(items) do
    for at = 1, count do
      if item.columns and item.columns[at] and item.columns[at].text ~= "" then
        empty[at] = false
      end
    end
  end
  for _, item in ipairs(items) do
    if item.columns then
      local kept = {}
      for at = 1, count do
        if not empty[at] then
          kept[#kept + 1] = item.columns[at]
        end
      end
      item.columns = kept
    end
  end
end

return {
  opt = opt,
  drop_empty_columns = drop_empty_columns,
}
