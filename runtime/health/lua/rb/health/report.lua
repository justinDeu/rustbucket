-- The report a health run builds, and the `h` object a check writes to.
--
--   h.start(section)       open a section of the report
--   h.ok(msg)              something works
--   h.info(msg)            a fact that needs no action
--   h.warn(msg, advice?)   something is off and the session still runs
--   h.error(msg, advice?)  something is broken
--
-- `advice` is a string or a list of strings: what to do about it.
local M = {}

---@alias rb.health.Level "ok"|"info"|"warn"|"error"

---@class rb.health.Item
---@field level rb.health.Level
---@field msg string
---@field advice string[]

---@class rb.health.Section
---@field name string
---@field source string The component or plugin whose check opened it, or `core`.
---@field items rb.health.Item[]

---@class rb.health.Report
---@field sections rb.health.Section[]

---An empty report.
---@return rb.health.Report
function M.new()
  return { sections = {} }
end

local function advice_list(advice)
  if advice == nil then
    return {}
  end
  if type(advice) == "string" then
    return { advice }
  end
  local list = {}
  for _, line in ipairs(advice) do
    list[#list + 1] = tostring(line)
  end
  return list
end

---The `h` a check writes to. `default` names the section used until the
---check opens one.
---@param report rb.health.Report
---@param default string
---@return table
function M.writer(report, default)
  local section
  local function current()
    if not section then
      section = { name = default, items = {}, source = default }
      report.sections[#report.sections + 1] = section
    end
    return section
  end
  local function add(level, msg, advice)
    local items = current().items
    items[#items + 1] = { level = level, msg = tostring(msg), advice = advice_list(advice) }
  end
  local h = {}
  function h.start(name)
    section = { name = tostring(name), items = {}, source = default }
    report.sections[#report.sections + 1] = section
  end
  function h.ok(msg)
    add("ok", msg)
  end
  function h.info(msg)
    add("info", msg)
  end
  function h.warn(msg, advice)
    add("warn", msg, advice)
  end
  function h.error(msg, advice)
    add("error", msg, advice)
  end
  return h
end

---How many items of each level the report holds.
---@param report rb.health.Report
---@return { ok: integer, info: integer, warn: integer, error: integer }
function M.counts(report)
  local counts = { ok = 0, info = 0, warn = 0, error = 0 }
  for _, section in ipairs(report.sections) do
    for _, item in ipairs(section.items) do
      counts[item.level] = counts[item.level] + 1
    end
  end
  return counts
end

return M
