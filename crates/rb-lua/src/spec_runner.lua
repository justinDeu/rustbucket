-- The spec runner (plugins 13.1, lua-api 20.1): describe, it, before_each,
-- after_each, pending and the assertions. It runs in the spec VM, never in a
-- plugin's. `...` is the table of globals the specs see.
--
-- A spec file runs once to collect its tests. Each test then runs as one
-- callback of the VM's actor, so a body may wait. An assertion raises its
-- message with the position of the spec line that called it, so a failure
-- names file and line.

local G = ...

local error, pcall, select, tostring, type = error, pcall, select, tostring, type
local pairs, ipairs, next, rawequal = pairs, ipairs, next, rawequal
local sort, concat = table.sort, table.concat
local format, find = string.format, string.find

local function node(name, parent)
  return { name = name, parent = parent, before = {}, after = {} }
end

local root = node(nil, nil)
local current = root
local tests = {}

local function full_name(n)
  local parts = {}
  while n and n.name do
    table.insert(parts, 1, n.name)
    n = n.parent
  end
  return concat(parts, " ")
end

function G.describe(name, fn)
  if type(name) ~= "string" or type(fn) ~= "function" then
    error("describe(name, fn) takes a string and a function", 2)
  end
  local parent = current
  current = node(name, parent)
  local ok, err = pcall(fn)
  current = parent
  if not ok then error(err, 0) end
end

function G.it(name, fn)
  if type(name) ~= "string" or type(fn) ~= "function" then
    error("it(name, fn) takes a string and a function", 2)
  end
  tests[#tests + 1] = { name = full_name({ name = name, parent = current }), fn = fn, scope = current }
end

function G.pending(name)
  if type(name) ~= "string" then error("pending(name) takes a string", 2) end
  tests[#tests + 1] = { name = full_name({ name = name, parent = current }), pending = true, scope = current }
end

function G.before_each(fn)
  if type(fn) ~= "function" then error("before_each(fn) takes a function", 2) end
  table.insert(current.before, fn)
end

function G.after_each(fn)
  if type(fn) ~= "function" then error("after_each(fn) takes a function", 2) end
  table.insert(current.after, fn)
end

-- Values as a failure message shows them: strings quoted, tables with sorted
-- keys, and a depth limit.
local function show(value, depth, seen)
  local kind = type(value)
  if kind == "string" then return format("%q", value) end
  if kind ~= "table" then return tostring(value) end
  depth = depth or 0
  seen = seen or {}
  if seen[value] then return "<cycle>" end
  if depth >= 4 then return "{...}" end
  seen[value] = true
  local keys = {}
  for key in pairs(value) do keys[#keys + 1] = key end
  sort(keys, function(a, b)
    local ta, tb = type(a), type(b)
    if ta ~= tb then return ta < tb end
    if ta == "number" or ta == "string" then return a < b end
    return tostring(a) < tostring(b)
  end)
  local parts = {}
  local n = #value
  for _, key in ipairs(keys) do
    local text = show(value[key], depth + 1, seen)
    if type(key) == "number" and key >= 1 and key <= n and math.type(key) == "integer" then
      parts[#parts + 1] = text
    elseif type(key) == "string" and find(key, "^[%a_][%w_]*$") then
      parts[#parts + 1] = key .. " = " .. text
    else
      parts[#parts + 1] = "[" .. show(key, depth + 1, seen) .. "] = " .. text
    end
  end
  seen[value] = nil
  return "{ " .. concat(parts, ", ") .. " }"
end

local function same(a, b, seen)
  if rawequal(a, b) then return true end
  if type(a) ~= "table" or type(b) ~= "table" then return a == b end
  seen = seen or {}
  if seen[a] == b then return true end
  seen[a] = b
  for key, value in pairs(a) do
    if not same(value, b[key], seen) then return false end
  end
  for key in pairs(b) do
    if a[key] == nil then return false end
  end
  return true
end

local function fail(message, extra)
  if extra ~= nil then message = tostring(extra) .. ": " .. message end
  -- Level 3: the spec line that called the assertion function.
  error(message, 3)
end

local A = {}

function A.equal(a, b, message)
  if not (a == b) then
    fail(format("expected %s, got %s", show(b), show(a)), message)
  end
end

function A.same(a, b, message)
  if not same(a, b) then
    fail(format("expected %s, got %s", show(b), show(a)), message)
  end
end

function A.truthy(value, message)
  if not value then fail(format("expected a truthy value, got %s", show(value)), message) end
end

function A.falsy(value, message)
  if value then fail(format("expected a falsy value, got %s", show(value)), message) end
end

function A.matches(text, pattern, message)
  if type(text) ~= "string" then
    fail(format("expected a string to match %s, got %s", show(pattern), show(text)), message)
  end
  if not find(text, pattern) then
    fail(format("%s does not match %s", show(text), show(pattern)), message)
  end
end

function A.errors(fn, pattern, message)
  if type(fn) ~= "function" then fail("assert.errors takes a function", message) end
  local ok, err = pcall(fn)
  if ok then fail("expected the function to raise an error, it returned", message) end
  if pattern ~= nil then
    local text = tostring(err)
    if not find(text, pattern) then
      fail(format("the error %s does not match %s", show(text), show(pattern)), message)
    end
  end
end

G.assert = setmetatable(A, {
  __call = function(_, value, message, ...)
    if not value then error(message or "assertion failed!", 2) end
    return value, message, ...
  end,
})

local api = {}

-- `fn` as a spec calls it. An error that is a string gets the position of the
-- spec line that called it.
function api.guard(fn)
  return function(...)
    local result = table.pack(pcall(fn, ...))
    if result[1] then return table.unpack(result, 2, result.n) end
    local err = result[2]
    if type(err) == "string" then error(err, 2) end
    error(err, 0)
  end
end

function api.count() return #tests end

function api.info(i)
  local test = tests[i]
  return test.name, test.pending == true
end

local function chain(scope)
  local scopes = {}
  while scope do
    table.insert(scopes, 1, scope)
    scope = scope.parent
  end
  return scopes
end

-- Run test `i`: before hooks outside in, the body, after hooks inside out.
-- Every after hook runs, and the first failure is the one reported.
function api.run(i)
  local test = tests[i]
  local scopes = chain(test.scope)
  local failure
  local ok, err
  for _, scope in ipairs(scopes) do
    for _, hook in ipairs(scope.before) do
      ok, err = pcall(hook)
      if not ok then failure = failure or err end
    end
  end
  if not failure then
    ok, err = pcall(test.fn)
    if not ok then failure = err end
  end
  for index = #scopes, 1, -1 do
    for _, hook in ipairs(scopes[index].after) do
      ok, err = pcall(hook)
      if not ok then failure = failure or err end
    end
  end
  if failure == nil then return true end
  return false, tostring(failure)
end

return api
