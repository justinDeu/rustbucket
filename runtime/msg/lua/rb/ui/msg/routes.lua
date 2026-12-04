-- The routes of the message core: which fields a filter reads, how one
-- matches, and which route wins. Modeled on noice.nvim.
--
--   rb.opt.ui.messages = {
--     history = 500,
--     routes = {
--       { filter = { kind = "progress" }, view = "none" },
--       { filter = { level = "error" }, view = "toast", opts = { timeout_ms = 8000 } },
--       { filter = { find = "^steer" }, opts = { skip = true } },
--       { filter = {}, view = "toast" },
--     },
--   }
--
-- The shipped defaults are `M.DEFAULT_ROUTES`: progress as one line, errors
-- as toasts that hold, a command's answer in the transcript, an echo nowhere
-- (the transcript already shows it), a steer notice nowhere, a long message
-- in a window, and everything else as a toast.
--
-- The first route whose filter holds wins, unless its opts say stop = false:
-- then it applies and the walk goes on, and a later match takes the view and
-- its options over it. A filter is a table of fields that must all hold, or
-- a function that takes the message (Lua code only: `rb.opt` is data). A
-- filter table with no fields holds for every message.
--
-- The config is read once, on the first emit after the files loaded, and
-- kept: nothing is read per frame, and no work happens while nothing is
-- emitted.

local M = {}

---The levels, quietest first. `min_level` and the order of `history` read it.
M.LEVELS = { "debug", "info", "warn", "error" }

---The routes every UI starts from, the same list `rb-schema` defaults to:
---they are what `rb.opt.ui.messages.routes` replaces.
M.DEFAULT_ROUTES = {
  { filter = { kind = "progress" }, view = "mini" },
  { filter = { level = "error" }, view = "toast", opts = { timeout_ms = 8000 } },
  { filter = { kind = "command" }, view = "transcript" },
  { filter = { kind = "echo" }, view = "none" },
  { filter = { find = "^steer" }, view = "none", opts = { skip = true } },
  { filter = { min_lines = 6 }, view = "popup", opts = { timeout_ms = false } },
  { filter = {}, view = "toast" },
}

local LEVEL_OF = {}
for index, name in ipairs(M.LEVELS) do
  LEVEL_OF[name] = index
end

---A message's level as a number, unknown levels counting as info.
---@param level string
---@return integer
function M.level_rank(level)
  return LEVEL_OF[level] or LEVEL_OF.info
end

local FILTER_FIELDS = {
  kind = true,
  level = true,
  min_level = true,
  source = true,
  find = true,
  min_lines = true,
  max_lines = true,
  any = true,
  ["not"] = true,
}

local MESSAGE_FIELDS = {
  text = "string",
  node = "table",
  title = "string",
  level = "string",
  kind = "string",
  source = "string",
  timeout_ms = "number",
  progress = "table",
  desktop = "boolean",
  history = "boolean",
}

local ROUTE_FIELDS = { filter = true, view = true, opts = true }
local OPT_FIELDS = { skip = true, stop = true, timeout_ms = true }

local function fail(where, message)
  if message == nil then
    error(where, 0)
  end
  error(where .. ": " .. message, 0)
end

local function check_string(value, where, what)
  if type(value) ~= "string" or value == "" then
    fail(where, what .. " must be a non-empty string")
  end
end

---`value` holds `want` when it is one name or a list of them.
local function one_of(value, want)
  if type(value) == "table" then
    for _, item in ipairs(value) do
      if item == want then
        return true
      end
    end
    return false
  end
  return value == want
end

---How many lines a message's text runs to. A `node` body counts as one
---line: a view that renders one measures its own height.
---@param msg table
---@return integer
function M.lines(msg)
  local text = msg.text
  if type(text) ~= "string" or text == "" then
    return 1
  end
  return select(2, text:gsub("\n", "")) + 1
end

---Whether `filter` holds for `msg`. A function filter is called with the
---message and holds when it returns anything but false and nil. The filter
---must have been checked by `M.check` first: this walks fast and assumes the
---fields are well formed.
---@param filter table|function
---@param msg table
---@return boolean
function M.matches(filter, msg)
  local kind = type(filter)
  if kind == "function" then
    local held = filter(msg)
    return held ~= nil and held ~= false
  end
  if filter.kind ~= nil and not one_of(filter.kind, msg.kind) then
    return false
  end
  if filter.level ~= nil and not one_of(filter.level, msg.level) then
    return false
  end
  if filter.min_level ~= nil and M.level_rank(msg.level) < LEVEL_OF[filter.min_level] then
    return false
  end
  if filter.source ~= nil and not one_of(filter.source, msg.source) then
    return false
  end
  if filter.find ~= nil and (msg.text == nil or msg.text:find(filter.find) == nil) then
    return false
  end
  if filter.min_lines ~= nil and M.lines(msg) < filter.min_lines then
    return false
  end
  if filter.max_lines ~= nil and M.lines(msg) > filter.max_lines then
    return false
  end
  local any = filter.any
  if any ~= nil then
    local held = false
    for _, sub in ipairs(any) do
      if M.matches(sub, msg) then
        held = true
        break
      end
    end
    if not held then
      return false
    end
  end
  local negated = filter["not"]
  if negated ~= nil and M.matches(negated, msg) then
    return false
  end
  return true
end

---Check a filter someone wrote, naming every bad field. A `find` pattern is
---tried once here: a malformed one raises now, not on the first message it
---sees.
---@param filter table|function
---@param where string
function M.check(filter, where)
  local kind = type(filter)
  if kind == "function" then
    return
  end
  if kind ~= "table" then
    fail(where, "a filter is a table of fields or a function, not " .. kind)
  end
  for key, value in pairs(filter) do
    local name = tostring(key)
    if not FILTER_FIELDS[name] then
      fail(where, "filter." .. name .. " is not a filter field (kind, level, min_level, source, find, min_lines, max_lines, any, not)")
    end
    local at = where .. "." .. name
    if name == "kind" or name == "level" or name == "source" then
      if type(value) == "table" then
        if #value == 0 then
          fail(at, "must not be an empty list")
        end
        for _, item in ipairs(value) do
          check_string(item, at, "an item")
        end
      else
        check_string(value, at, "the field")
      end
      if name == "level" then
        local items = type(value) == "table" and value or { value }
        for _, item in ipairs(items) do
          if LEVEL_OF[item] == nil then
            fail(at .. " is " .. tostring(item) .. ", expected debug, info, warn or error")
          end
        end
      end
    elseif name == "min_level" then
      check_string(value, at, "the field")
      if LEVEL_OF[value] == nil then
        fail(at .. " is " .. tostring(value) .. ", expected debug, info, warn or error")
      end
    elseif name == "find" then
      check_string(value, at, "the field")
      if not pcall(string.find, "", value) then
        fail(at .. " is not a Lua pattern")
      end
    elseif name == "min_lines" or name == "max_lines" then
      if type(value) ~= "number" or value < 1 or value % 1 ~= 0 then
        fail(at, "must be a whole number of at least 1")
      end
    elseif name == "any" then
      if type(value) ~= "table" or #value == 0 then
        fail(at, "must be a list of filters")
      end
      for index, sub in ipairs(value) do
        M.check(sub, at .. "[" .. index .. "]")
      end
    elseif name == "not" then
      M.check(value, at)
    end
  end
  local min, max = filter.min_lines, filter.max_lines
  if min ~= nil and max ~= nil and min > max then
    fail(where .. ": min_lines " .. min .. " is above max_lines " .. max)
  end
end

---Check and keep the route list someone wrote. Each entry is
---`{ filter = ...?, view = ...?, opts = ...? }`; the filter defaults to one
---that holds for every message and the view to "none".
---@param routes table
---@param where string
---@return table
function M.build(routes, where)
  if type(routes) ~= "table" then
    fail(where, "must be a list of routes")
  end
  local out = {}
  for index, route in ipairs(routes) do
    local at = where .. "[" .. index .. "]"
    if type(route) ~= "table" then
      fail(at, "a route is a table, not " .. type(route))
    end
    for key in pairs(route) do
      if not ROUTE_FIELDS[tostring(key)] then
        fail(at .. "." .. tostring(key) .. " is not a route field (filter, view, opts)")
      end
    end
    local filter = route.filter
    if filter == nil then
      filter = {}
    end
    M.check(filter, at .. ".filter")
    local view = route.view
    if view ~= nil then
      check_string(view, at .. ".view", "the field")
    end
    local opts = route.opts
    if opts ~= nil then
      if type(opts) ~= "table" then
        fail(at .. ".opts must be a table")
      end
      for key, value in pairs(opts) do
        local name = tostring(key)
        if name == "timeout_ms" then
          if value ~= false and (type(value) ~= "number" or value < 1 or value % 1 ~= 0) then
            fail(at .. ".opts.timeout_ms must be a whole number of at least 1, or false")
          end
        elseif OPT_FIELDS[name] and type(value) ~= "boolean" then
          fail(at .. ".opts." .. name .. " must be a boolean")
        end
      end
    end
    out[#out + 1] = { filter = filter, view = view, opts = opts or {} }
  end
  return out
end

---Walk the routes for `msg`: the first filter that holds wins, unless its
---opts say `stop = false`, in which case it applies and the walk goes on and
---a later match takes the view over it. Route options merge key by key, the
---later route winning each key it names.
---
---Returns `{ skip = true }`, or `{ view = name, opts = merged }`. A message
---no route catches has no view: it is stored in the history and shown
---nowhere.
---@param routes table the built routes of `M.build`
---@param msg table
---@return table
function M.resolve(routes, msg)
  local skip = false
  local view = nil
  local opts = nil
  for _, route in ipairs(routes) do
    if M.matches(route.filter, msg) then
      if route.opts.skip then
        return { skip = true }
      end
      view = route.view or "none"
      if opts == nil then
        opts = {}
      end
      for key, value in pairs(route.opts) do
        opts[key] = value
      end
      if route.opts.stop ~= false then
        break
      end
    end
  end
  if view == nil then
    return {}
  end
  return { view = view, opts = opts }
end

---The filter a `rb.ui.msg.history` query stands for: the same fields a
---route filter reads, `limit` aside, or the function the query itself is.
---@param query table|function?
---@return table|function filter
---@return integer? limit
function M.query_filter(query)
  if query == nil then
    return {}, nil
  end
  if type(query) == "function" then
    return query, nil
  end
  if type(query) ~= "table" then
    fail("rb.ui.msg.history", "the query is a table or a function, not " .. type(query))
  end
  local limit = query.limit
  if limit ~= nil and (type(limit) ~= "number" or limit < 1 or limit % 1 ~= 0) then
    fail("rb.ui.msg.history.limit", "must be a whole number of at least 1")
  end
  local filter = {}
  for _, field in ipairs({ "kind", "level", "min_level", "source", "find", "min_lines", "max_lines", "any", "not" }) do
    if query[field] ~= nil then
      filter[field] = query[field]
    end
  end
  for key in pairs(query) do
    local name = tostring(key)
    if not FILTER_FIELDS[name] and name ~= "limit" then
      fail("rb.ui.msg.history." .. name, "is not a filter field (kind, level, min_level, source, find, min_lines, max_lines, any, not) or limit")
    end
  end
  M.check(filter, "rb.ui.msg.history")
  return filter, limit
end

---The fields a message and an update patch may carry, with their Lua types,
---for the core's own checks.
M.MESSAGE_FIELDS = MESSAGE_FIELDS

return M
