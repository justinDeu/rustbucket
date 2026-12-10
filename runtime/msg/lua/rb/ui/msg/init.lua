-- rb.ui.msg: the message layer of the UI, in the manner of noice.nvim. A
-- message is emitted, kept in a history ring, routed by filter to a view,
-- and shown by that view.
--
--   local id = rb.ui.msg.emit({ text = "built", kind = "progress", progress = { pct = 40 } })
--   rb.ui.msg.update(id, { progress = { pct = 80, message = "linking" } })
--   rb.ui.msg.dismiss(id)
--   local recent = rb.ui.msg.history({ level = "warn", limit = 20 })
--
-- The routes are `rb.opt.ui.messages.routes`, the ring's size
-- `rb.opt.ui.messages.history`:
--
--   rb.opt.ui.messages = {
--     history = 500,
--     routes = {
--       { filter = { kind = "progress" }, view = "mini" },
--       { filter = { level = "error" }, view = "toast" },
--       { filter = { kind = "command" }, view = "transcript" },
--       { filter = { kind = "echo" }, view = "none" },
--       { filter = { find = "^steer" }, opts = { skip = true } },
--       { filter = { min_lines = 6 }, view = "popup", opts = { timeout_ms = false } },
--       { filter = {}, view = "toast" },
--     },
--   }
--
-- Views are registered with `rb.ui.msg.view.register(name, { show, update,
-- dismiss })`. This core ships `none` (nothing); the views that draw are
-- `rb.ui.msg.views`, loaded by the component's UI half.
--
-- The config is read once, on the first emit: nothing here runs per frame,
-- and a message that nothing emits costs nothing.

local routes = require("rb.ui.msg.routes")
local history = require("rb.ui.msg.history")

local M = {}

local KINDS = {
  notify = true,
  progress = true,
  command = true,
  daemon = true,
  echo = true,
  error = true,
}

local PROGRESS_FIELDS = { pct = "number", message = "string", done = "boolean" }
local EMIT_NAMES = "id, text, detail, node, title, level, kind, source, timeout_ms, progress, desktop, history"
local EMIT_FIELDS = {
  id = true,
  text = "string",
  detail = "string",
  node = "table",
  title = "string",
  level = "string",
  kind = "string",
  source = "string",
  timeout_ms = true,
  progress = "table",
  desktop = "boolean",
  history = "boolean",
}
local UPDATE_NAMES = "text, detail, node, title, level, kind, source, timeout_ms, progress, desktop"
local UPDATE_FIELDS = {
  text = "string",
  detail = "string",
  node = "table",
  title = "string",
  level = "string",
  kind = "string",
  source = "string",
  timeout_ms = true,
  progress = "table",
  desktop = "boolean",
}

---The longest a message may hold itself up, `rb.ui.notify`'s own ceiling.
local MAX_TIMEOUT_MS = 600000
---How long a short message stays when nothing says otherwise, by level: an
---error holds longer than an info.
local BASE_TIMEOUT_MS = { debug = 4000, info = 4000, warn = 6000, error = 10000 }
---Text up to this many characters needs no extra reading time.
local READ_FREE_CHARS = 30
---Reading time added for each character past `READ_FREE_CHARS`.
local READ_MS_PER_CHAR = 70
---The longest a message holds itself up on the strength of its length.
local MAX_AUTO_TIMEOUT_MS = 30000

local views = {}
-- id -> { view = name, opts = the route's options, msg = the record, timeout = ms|false }
local shown = {}
-- id -> the pending `rb.ui.defer` handle that dismisses the message
local timers = {}
local next_id = 0
-- the routes and the ring size, read from `rb.opt.ui.messages` once
local cached = nil

local function fail(where, message)
  error(where .. ": " .. message, 0)
end

local function check_string(value, where, what)
  if type(value) ~= "string" or value == "" then
    fail(where, what .. " must be a non-empty string")
  end
  return value
end

local function check_level(value, where)
  check_string(value, where, "level")
  for _, level in ipairs(routes.LEVELS) do
    if value == level then
      return value
    end
  end
  fail(where, "level is " .. tostring(value) .. ", expected debug, info, warn or error")
end

local function check_kind(value, where)
  check_string(value, where, "kind")
  if not KINDS[value] then
    fail(where, "kind is " .. tostring(value) .. ", expected notify, progress, command, daemon, echo or error")
  end
  return value
end

local function check_timeout(value, where)
  if value == false then
    return value
  end
  if type(value) ~= "number" or value < 1 or value % 1 ~= 0 or value > MAX_TIMEOUT_MS then
    fail(where, "timeout_ms must be false or 1 to " .. MAX_TIMEOUT_MS .. ", got " .. tostring(value))
  end
  return value
end

local function check_progress(value, where)
  if type(value) ~= "table" then
    fail(where, "progress must be a table")
  end
  for key, item in pairs(value) do
    local want = PROGRESS_FIELDS[key]
    if want == nil then
      fail(where .. ".progress." .. tostring(key) .. " is not a progress field (pct, message, done)")
    end
    if type(item) ~= want then
      fail(where .. ".progress." .. tostring(key) .. " must be a " .. want)
    end
  end
  if value.pct ~= nil and (value.pct < 0 or value.pct > 100) then
    fail(where .. ".progress.pct must be 0 to 100")
  end
  return value
end

---Check a message table (emit) or a patch (update) field by field, and
---return the table itself.
local function check_fields(msg, fields, names, where)
  if type(msg) ~= "table" then
    fail(where, "a message table, not " .. type(msg))
  end
  for key, value in pairs(msg) do
    local want = fields[key]
    if want == nil then
      fail(where .. "." .. tostring(key) .. " is not a message field (" .. names .. ")")
    end
    if want ~= true and type(value) ~= want then
      fail(where .. "." .. tostring(key) .. " must be a " .. want .. ", not " .. type(value))
    end
    if want == "string" then
      check_string(value, where .. "." .. tostring(key), "the field")
    end
    if key == "level" then
      check_level(value, where)
    elseif key == "kind" then
      check_kind(value, where)
    elseif key == "timeout_ms" then
      check_timeout(value, where)
    elseif key == "progress" then
      check_progress(value, where)
    end
  end
  return msg
end

-- The views ---------------------------------------------------------------

---The view registry. Registering a name again replaces the view.
M.view = {}

---Register view `name`. `show(msg, opts)` displays a message (the record,
---with `id` and `at`; treat it as read-only), `update(id, msg, patch, opts)`
---is told the message changed, and `dismiss(id)` takes it down. `update` and
---`dismiss` are optional. The `opts` are the route's: `timeout_ms` and every
---key the route passed through.
---@param name string
---@param view table
function M.view.register(name, view)
  check_string(name, "rb.ui.msg.view.register", "the view name")
  if type(view) ~= "table" then
    fail("rb.ui.msg.view.register", "the view is a table, not " .. type(view))
  end
  if type(view.show) ~= "function" then
    fail("rb.ui.msg.view.register", "the view's show must be a function")
  end
  for _, key in ipairs({ "update", "dismiss" }) do
    if view[key] ~= nil and type(view[key]) ~= "function" then
      fail("rb.ui.msg.view.register", "the view's " .. key .. " must be a function")
    end
  end
  views[name] = {
    show = view.show,
    update = view.update or function() end,
    dismiss = view.dismiss or function() end,
  }
end

---A view that shows nothing: for messages that only belong in the history.
views.none = { show = function() end, update = function() end, dismiss = function() end }

-- The config, read once ----------------------------------------------------

---The routes and the ring size `rb.opt.ui.messages` holds, checked once.
---The files have loaded by the first emit, so their word is final.
local function snapshot()
  if cached ~= nil then
    return cached
  end
  local out = { history = 500, routes = routes.build(routes.DEFAULT_ROUTES, "rb.ui.msg") }
  local opt = rb.opt.ui.messages
  local size = opt.history
  if type(size) == "number" and size >= 0 and size % 1 == 0 then
    out.history = size
  end
  local list = opt.routes
  if type(list) == "table" then
    out.routes = routes.build(list, "rb.opt.ui.messages.routes")
  end
  cached = out
  return out
end

-- Timers -------------------------------------------------------------------

local function cancel_timer(id)
  local timer = timers[id]
  if timer ~= nil then
    timers[id] = nil
    timer:cancel()
  end
end

local function arm_timer(id, timeout_ms)
  cancel_timer(id)
  if timeout_ms == false or timeout_ms == nil then
    return
  end
  timers[id] = rb.ui.defer(timeout_ms, function()
    timers[id] = nil
    M.dismiss(id)
  end)
end

---How long a message stays when no route and no field says: the level's
---base time and a reading allowance for the characters past the first
---`READ_FREE_CHARS`, up to `MAX_AUTO_TIMEOUT_MS`.
---@param rec table
---@return integer
function M.auto_timeout(rec)
  local base = BASE_TIMEOUT_MS[rec.level or "info"] or BASE_TIMEOUT_MS.info
  local words = type(rec.text) == "string" and rec.text or (type(rec.title) == "string" and rec.title or "")
  local chars = utf8.len(words) or #words
  local extra = math.max(0, chars - READ_FREE_CHARS) * READ_MS_PER_CHAR
  return math.max(base, math.min(MAX_AUTO_TIMEOUT_MS, base + extra))
end

local function effective_timeout(msg, opts)
  if opts.timeout_ms ~= nil then
    return opts.timeout_ms
  end
  if msg.timeout_ms ~= nil then
    return msg.timeout_ms
  end
  return M.auto_timeout(msg)
end

-- What a view is told of when its message goes: the whole time it stays,
-- from now (`false` when it stays until dismissed).
local function timing_of(timeout)
  return { timeout_ms = timeout }
end

-- Listeners ---------------------------------------------------------------

-- Told after every change, so a view of the ring can render again. Kept out
-- of the ring's own code: the ring answers, the core reports.
local listeners = {}

local function report()
  for _, fn in ipairs(listeners) do
    fn()
  end
end

-- The pipeline -------------------------------------------------------------

-- The words a terminal notification carries: the text, or the title when
-- the message has none.
local function notice_text(rec)
  if type(rec.text) == "string" and rec.text ~= "" then
    return rec.text
  end
  if type(rec.title) == "string" and rec.title ~= "" then
    return rec.title
  end
  return nil
end

---Emit a message and return its id. The same id again replaces that message
---where it sits: one history entry, and a shown message is updated in place
---rather than shown twice. `text` or `node` must be present; every field is
---optional beyond that.
---
---A message no route catches is kept in the history and shown nowhere; a
---route with `opts.skip` is the same for what it catches. `desktop = true`
---also raises a terminal notification, once, when the message is new —
---whatever view shows it (the `desktop` view raises it itself for a message
---that did not ask).
---@param msg rb.ui.Msg
---@return string|integer id
function M.emit(msg)
  check_fields(msg, EMIT_FIELDS, EMIT_NAMES, "rb.ui.msg.emit")
  local id = msg.id
  if id ~= nil and type(id) ~= "string" and type(id) ~= "number" then
    fail("rb.ui.msg.emit.id", "must be a string or a number, not " .. type(id))
  end
  if id == nil then
    next_id = next_id + 1
    id = next_id
  end
  if msg.text == nil and msg.node == nil then
    fail("rb.ui.msg.emit", "a message needs text or node")
  end
  local changed = {}
  for key, value in pairs(msg) do
    changed[key] = value
  end
  local rec = {
    id = id,
    text = msg.text,
    detail = msg.detail,
    node = msg.node,
    title = msg.title,
    level = msg.level or "info",
    kind = msg.kind or "notify",
    source = msg.source,
    timeout_ms = msg.timeout_ms,
    progress = msg.progress,
    desktop = msg.desktop,
    history = msg.history ~= false,
    at = os.time(),
    updates = 0,
    dismissed = false,
  }
  local old = history.get(id)
  local fresh = old == nil and shown[id] == nil
  if rec.history then
    if old ~= nil then
      rec.at = old.at
      rec.updates = old.updates + 1
      history.replace(rec)
    else
      history.push(rec, snapshot().history)
    end
  else
    -- history = false: not in the ring, and out of it when it was.
    history.remove(id)
  end
  if rec.desktop and fresh then
    local body = notice_text(rec)
    if body ~= nil then
      local opts
      if type(rec.title) == "string" and rec.title ~= "" then
        opts = { title = rec.title }
      end
      rb.ui.desktop_notify(body, opts)
    end
  end
  local entry = shown[id]
  if entry ~= nil then
    entry.msg = rec
    entry.timeout = effective_timeout(rec, entry.opts)
    views[entry.view].update(id, rec, changed, entry.opts, timing_of(entry.timeout))
    arm_timer(id, entry.timeout)
    report()
    return id
  end
  local decision = routes.resolve(snapshot().routes, rec)
  if decision.view == nil then
    report()
    return id
  end
  local view = views[decision.view]
  if view == nil then
    fail("rb.ui.msg", "no view named " .. tostring(decision.view) .. " is registered")
  end
  entry = {
    view = decision.view,
    opts = decision.opts,
    msg = rec,
    timeout = effective_timeout(rec, decision.opts),
  }
  shown[id] = entry
  view.show(rec, entry.opts, timing_of(entry.timeout))
  arm_timer(id, entry.timeout)
  report()
  return id
end

---`vim.notify` parity: emit with `kind = "notify"`, whatever kind the table
---names.
---@param msg rb.ui.Msg
---@return string|integer id
function M.notify(msg)
  if type(msg) ~= "table" then
    fail("rb.ui.msg.notify", "a message table, not " .. type(msg))
  end
  local out = {}
  for key, value in pairs(msg) do
    out[key] = value
  end
  out.kind = "notify"
  return M.emit(out)
end

---Patch the message `id`: `progress` merges field by field, everything else
---replaces. A shown message's view hears of it and its timer starts again;
---a message that is not shown stays unseen, and a patch cannot show one.
---@param id string|integer
---@param patch table
function M.update(id, patch)
  local entry = shown[id]
  local rec = entry ~= nil and entry.msg or history.get(id)
  if rec == nil then
    fail("rb.ui.msg.update", "no message " .. tostring(id))
  end
  check_fields(patch, UPDATE_FIELDS, UPDATE_NAMES, "rb.ui.msg.update")
  for key, value in pairs(patch) do
    if key ~= "progress" then
      rec[key] = value
    end
  end
  if patch.progress ~= nil then
    local merged = {}
    for key, value in pairs(rec.progress or {}) do
      merged[key] = value
    end
    for key, value in pairs(patch.progress) do
      merged[key] = value
    end
    rec.progress = merged
  end
  rec.updates = rec.updates + 1
  if history.get(id) ~= nil then
    history.replace(rec)
  end
  if entry ~= nil then
    entry.msg = rec
    if patch.timeout_ms ~= nil then
      entry.timeout = patch.timeout_ms
    end
    views[entry.view].update(id, rec, patch, entry.opts, timing_of(entry.timeout))
    arm_timer(id, entry.timeout)
  end
  report()
end

---Take the message `id` down, or every shown message when `id` is nil. The
---history keeps what it holds, marked dismissed.
---@param id string|integer?
function M.dismiss(id)
  if id == nil then
    local ids = {}
    for key in pairs(shown) do
      ids[#ids + 1] = key
    end
    for _, one in ipairs(ids) do
      M.dismiss(one)
    end
    return
  end
  local entry = shown[id]
  if entry == nil then
    return
  end
  shown[id] = nil
  cancel_timer(id)
  local rec = entry.msg
  if rec ~= nil and rec.history then
    rec.dismissed = true
    history.replace(rec)
  end
  views[entry.view].dismiss(id)
  report()
end

---Empty the history ring. What a view shows stays up, and ids already
---handed out stay used: a message emitted after a clear starts a fresh
---entry, however old an id it reuses.
function M.clear()
  history.clear()
  report()
end

---Be told after every change: `emit`, `update`, `dismiss` and `clear` all
---report, once the change is in. Returns a handle with a `remove`. A
---listener runs inside the core and must not emit.
---@param fn function
---@return { remove: fun() }
function M.on(fn)
  if type(fn) ~= "function" then
    fail("rb.ui.msg.on", "a function, not " .. type(fn))
  end
  listeners[#listeners + 1] = fn
  return {
    remove = function()
      for index, one in ipairs(listeners) do
        if one == fn then
          table.remove(listeners, index)
          break
        end
      end
    end,
  }
end

---The messages the history holds, newest first, that the query's filter
---accepts. The filter fields are a route filter's (`kind`, `level`,
---`min_level`, `source`, `find`, `min_lines`, `max_lines`, `any`, `not`),
---and `limit` caps the count. The query may itself be a function that takes
---each record, which is how a filter a table cannot say reaches the ring.
---@param query table|function?
---@return table[]
function M.history(query)
  local filter, limit = routes.query_filter(query)
  return history.query(routes.matches, filter, limit)
end

return M
