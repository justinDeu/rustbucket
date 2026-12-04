-- The environment bootstrap. It runs once per VM, as host code (chunk
-- "rb-lua:env"), in the real global table, before any script. `...` is the
-- table of host helpers `env.rs` builds. It returns the constructor of
-- script environments and the wrappers the VM's own globals take.
--
-- Everything here stays a Lua function on purpose: `pcall` and `coroutine`
-- wrappers written in Rust would stop a script from yielding through them.

local h = ...
local G = _G

local assert, error, ipairs, next, pairs = assert, error, ipairs, next, pairs
local pcall, xpcall, rawequal, rawget, rawset, rawlen = pcall, xpcall, rawequal, rawget, rawset, rawlen
local select, setmetatable, getmetatable, tonumber, tostring, type = select, setmetatable, getmetatable, tonumber, tostring, type
local real_load = load
local sub, concat = string.sub, table.concat
local co_create, co_resume, co_wrap = coroutine.create, coroutine.resume, coroutine.wrap
local co_yield, co_status, co_running, co_isyieldable, co_close =
  coroutine.yield, coroutine.status, coroutine.running, coroutine.isyieldable, coroutine.close
local real_os = os

-- The string metatable is shared by every string in the VM. Its `__index` is
-- a read-only table the host owns, and `getmetatable("")` returns false, so a
-- script cannot add a method to every string.
do
  local lib = {}
  for key, value in next, string do
    if key ~= "dump" then lib[key] = value end
  end
  local index = setmetatable({}, {
    __index = lib,
    __newindex = function() error("the string library is read-only here", 2) end,
    __metatable = false,
  })
  local meta = getmetatable("")
  meta.__index = index
  meta.__metatable = false
end

-- An error a binding raised reaches a script as a host object. A script sees
-- its message as a string, as `<module>.<fn>: <reason>`.
local function plain(err)
  if type(err) == "userdata" then return h.message(err) end
  return err
end

-- A deadline that is over stays over: an error handler must not swallow it.
local function after(ok, ...)
  if ok then return ok, ... end
  local over = h.exceeded()
  if over then error(over, 0) end
  return false, plain((...))
end

local function safe_pcall(f, ...)
  return after(pcall(f, ...))
end

local function safe_xpcall(f, handler, ...)
  if type(handler) == "function" then
    local inner = handler
    handler = function(err) return inner(plain(err)) end
  end
  return after(xpcall(f, handler, ...))
end

-- A read-only view of `source`. `hidden` names keys the view does not show.
-- `nested` wraps the tables it hands out in read-only views too.
local function readonly(source, hidden, nested, label)
  local cache = setmetatable({}, { __mode = "k" })
  local proxy
  local function view(value)
    if nested and type(value) == "table" then
      local wrapped = cache[value]
      if not wrapped then
        wrapped = readonly(value, nil, true, label)
        cache[value] = wrapped
      end
      return wrapped
    end
    return value
  end
  proxy = setmetatable({}, {
    __index = function(_, key)
      if hidden and hidden[key] then return nil end
      return view(source[key])
    end,
    __newindex = function(_, key)
      error(label .. " is read-only: cannot assign " .. tostring(key), 2)
    end,
    __pairs = function()
      return function(_, key)
        local k, v = next(source, key)
        while hidden and k ~= nil and hidden[k] do k, v = next(source, k) end
        return k, view(v)
      end, proxy, nil
    end,
    __len = function() return #source end,
    __metatable = false,
  })
  return proxy
end

-- Coroutines plugin code makes inherit the root of the thread that made
-- them. The host keeps the root stack: `enter` pushes the root of the thread
-- about to run and returns the depth it found, `restore` cuts the stack back
-- to that depth. A deadline can raise between the two, and then `restore`
-- never runs: the host call that started the root cuts the stack back to its
-- own depth when it ends.
local function create(f)
  local thread = co_create(f)
  h.record(thread)
  return thread
end

local function resumed(depth, ...)
  h.restore(depth)
  return after(...)
end

local function resume(thread, ...)
  if type(thread) ~= "thread" then return co_resume(thread, ...) end
  local depth = h.enter(thread)
  return resumed(depth, co_resume(thread, ...))
end

local function wrapped(depth, ok, ...)
  h.restore(depth)
  if not ok then error((...), 0) end
  return ...
end

local function wrap(f)
  local thread = create(f)
  return function(...)
    local depth = h.enter(thread)
    return wrapped(depth, co_resume(thread, ...))
  end
end

local function coroutine_copy()
  return {
    create = create, resume = resume, wrap = wrap,
    yield = co_yield, status = co_status, running = co_running,
    isyieldable = co_isyieldable, close = co_close,
  }
end

local function copy(t, skip)
  local out = {}
  for key, value in next, t do
    if not (skip and skip[key]) then out[key] = value end
  end
  return out
end

-- `load` reads text only, names the chunk under the owner's prefix and runs
-- it in the environment unless the call passes another table.
local function make_load(env, prefix)
  local base = prefix:gsub("/$", "")
  return function(chunk, name, _, override)
    if type(chunk) == "function" then
      local parts = {}
      while true do
        local piece = chunk()
        if piece == nil or piece == "" then break end
        if type(piece) ~= "string" then return nil, "reader function must return a string" end
        parts[#parts + 1] = piece
      end
      chunk = concat(parts)
    end
    if type(chunk) ~= "string" then return nil, "bad argument #1 to 'load' (string expected)" end
    if sub(chunk, 1, 1) == "\27" then return nil, "attempt to load a binary chunk (mode is 't')" end
    if name == nil then name = "(load)" end
    name = tostring(name):gsub("^[=@]", "")
    return real_load(chunk, base .. "/load:" .. name, "t", override or env)
  end
end

local function build(spec)
  local env, prefix = spec.env, spec.prefix
  if spec.full then
    -- The user's and the project's files keep the whole standard library:
    -- reads fall through to the real globals, writes stay in the environment.
    setmetatable(env, { __index = G })
  else
    env.assert, env.error, env.ipairs, env.next, env.pairs = assert, error, ipairs, next, pairs
    env.rawequal, env.rawget, env.rawset, env.rawlen = rawequal, rawget, rawset, rawlen
    env.select, env.setmetatable, env.getmetatable = select, setmetatable, getmetatable
    env.tonumber, env.tostring, env.type = tonumber, tostring, type
    env.string = copy(string, { dump = true })
    env.table = copy(table)
    env.math = copy(math)
    env.utf8 = copy(utf8)
    env.os = { time = real_os.time, clock = real_os.clock, date = real_os.date }
    local owner = spec.owner
    env.print = function(...)
      local parts = {}
      for i = 1, select("#", ...) do parts[i] = tostring((select(i, ...))) end
      h.log(owner, concat(parts, "\t"))
    end
  end
  env.pcall, env.xpcall = safe_pcall, safe_xpcall
  env.coroutine = coroutine_copy()
  env.load = make_load(env, prefix)
  env.require = spec.require
  env.rb = readonly(spec.rb, spec.hidden, true, "rb")
  -- `_G` shows the environment without `rb`: no route to the view that
  -- does not go through the name the script was given.
  local globals
  globals = setmetatable({}, {
    __index = function(_, key)
      if key == "rb" then return nil end
      return env[key]
    end,
    __newindex = function(_, key, value)
      if key == "rb" then error("rb is read-only", 2) end
      env[key] = value
    end,
    __pairs = function()
      return function(_, key)
        local k, v = next(env, key)
        if k == "rb" then k, v = next(env, k) end
        return k, v
      end, globals, nil
    end,
    __metatable = false,
  })
  rawset(env, "_G", globals)
  return env
end

return {
  build = build,
  pcall = safe_pcall,
  xpcall = safe_xpcall,
  module_view = function(module) return readonly(module, nil, false, "module") end,
}
