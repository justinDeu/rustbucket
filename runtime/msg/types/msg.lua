---@meta
-- The types of rb.ui.msg, for lua-language-server. `rustbucket types` writes them
-- beside the rest of the stubs. The reference is runtime/doc/msg.md.

-- A message, as `rb.ui.msg.emit` takes it and as the history holds it. The
-- history adds `at` (unix seconds of the first emit), `updates` (how many
-- times it changed) and `dismissed`.
---@class rb.ui.Msg
---@field id? string|integer The same id again replaces the message where it sits.
---@field text? string A short sentence: a toast shows all of it.
---@field detail? string What a toast is too short to hold, code to copy or a longer explanation. The history keeps it, `/messages` shows it and `y` copies it, and a toast points there.
---@field node? table A rich body instead of text: whatever the view's renderer draws, a kit line or component.
---@field title? string
---@field level? "debug"|"info"|"warn"|"error" Default "info".
---@field kind? "notify"|"progress"|"command"|"daemon"|"echo"|"error" Default "notify".
---@field source? string Who emitted it: "plugin:x", "user", "daemon".
---@field timeout_ms? integer|false How long the message stays shown; false holds it until dismissed. Without it the time follows the level and the length of the text (`rb.ui.msg.auto_timeout`).
---@field progress? { pct?: number, message?: string, done?: boolean }
---@field desktop? boolean Also send the terminal notification.
---@field history? boolean Keep it in the history ring (default true).
---@field at? integer Set on the record: when it was first emitted.
---@field updates? integer Set on the record: how many times it changed.
---@field dismissed? boolean Set on the record: whether a shown copy was dismissed.

---A route filter: every field must hold. A filter with no fields holds for
---every message. `kind`, `level` and `source` take one name or a list;
---`find` is a Lua pattern matched against the text; `min_lines` and
---`max_lines` count the text's lines (a node body counts as one); `any`
---holds when one of its filters does; `not` inverts its one. Lua code may
---hand a function that takes the message instead.
---@class rb.ui.msg.Filter
---@field kind? string|string[]
---@field level? string|string[]
---@field min_level? "debug"|"info"|"warn"|"error"
---@field source? string|string[]
---@field find? string
---@field min_lines? integer
---@field max_lines? integer
---@field any? rb.ui.msg.Filter[]
---@field not? rb.ui.msg.Filter

---What a route does with the messages its filter catches. `skip` shows
---none, `stop = false` lets a later route take over, `timeout_ms` holds a
---shown message up, and the rest reach the view as they are.
---@class rb.ui.msg.RouteOpts
---@field skip? boolean
---@field stop? boolean
---@field timeout_ms? integer|false
---@field [string] any The options of the view the route names.

---One route of `rb.opt.ui.messages.routes`.
---@class rb.ui.msg.Route
---@field filter? rb.ui.msg.Filter
---@field view? string
---@field opts? rb.ui.msg.RouteOpts

---A query of `rb.ui.msg.history`: a route filter, plus `limit`.
---@class rb.ui.msg.HistoryQuery
---@field kind? string|string[]
---@field level? string|string[]
---@field min_level? "debug"|"info"|"warn"|"error"
---@field source? string|string[]
---@field find? string
---@field min_lines? integer
---@field max_lines? integer
---@field any? rb.ui.msg.Filter[]
---@field not? rb.ui.msg.Filter
---@field limit? integer

---What a view is told of how long its message stays, counted from the call:
---`timeout_ms` is false when it stays until dismissed.
---@class rb.ui.msg.Timing
---@field timeout_ms integer|false

---A view: how one kind of message is shown. `update` and `dismiss` are
---optional. The options are the route's.
---@class rb.ui.msg.View
---@field show fun(msg: rb.ui.Msg, opts: rb.ui.msg.RouteOpts, timing: rb.ui.msg.Timing)
---@field update? fun(id: string|integer, msg: rb.ui.Msg, patch: table, opts: rb.ui.msg.RouteOpts, timing: rb.ui.msg.Timing)
---@field dismiss? fun(id: string|integer)

---@class rb.ui.msg.view
local view = {}
---Register view `name`; registering a name again replaces the view.
---@param name string
---@param spec rb.ui.msg.View
function view.register(name, spec) end

---@class rb.ui.msg
local msg = {}

---Emit a message and return its id. The same id again replaces the message
---where it sits: one history entry, and a shown message is updated in place
---rather than shown twice.
---@param message rb.ui.Msg
---@return string|integer id
function msg.emit(message) end

---`vim.notify` parity: emit with `kind = "notify"`, whatever kind the table
---names.
---@param message rb.ui.Msg
---@return string|integer id
function msg.notify(message) end

---How long a message with no `timeout_ms` of its own stays: the level's base
---time (4 s info, 6 s warn, 10 s error) and 70 ms for each character past the
---first 30, at most 30 s.
---@param message rb.ui.Msg
---@return integer
function msg.auto_timeout(message) end

---Patch the message `id`: `progress` merges field by field, everything else
---replaces. A shown message's view hears of it and its timer starts again.
---@param id string|integer
---@param patch table
function msg.update(id, patch) end

---Take the message `id` down, or every shown message when `id` is nil. The
---history keeps what it holds, marked dismissed.
---@param id? string|integer
function msg.dismiss(id) end

---Empty the history ring. What a view shows stays up.
function msg.clear() end

---Be told after every change: `emit`, `update`, `dismiss` and `clear` all
---report, once the change is in. Returns a handle with a `remove`. A
---listener runs inside the core and must not emit.
---@param fn fun()
---@return { remove: fun() }
function msg.on(fn) end

---The messages the history holds, newest first, that the query accepts.
---@param query? rb.ui.msg.HistoryQuery|fun(msg: rb.ui.Msg): boolean
---@return rb.ui.Msg[]
function msg.history(query) end

---Empty the history ring. What a view shows stays shown.
function msg.clear() end

rb.ui.msg = msg
msg.view = view
