-- The session picker built-in (`/sessions`, `/resume`): the saved sessions
-- of every project, the current project first and each group newest first.
-- Enter resumes, Ctrl-d deletes after a confirm that defaults to keeping
-- the session, Ctrl-e exports it as Markdown. `rb.ui.pickers.open`
-- ("session") reaches this through the `picker.session` surface, whose
-- replacement (rb.ui.replace) takes the picker over; this file registers the
-- shipped one as the chain's built-in.
--
-- The list comes from the daemon: `ListSessions` for every project, its
-- `SessionList` answer filling the picker in place through
-- `rb.ui.picker.refresh`, which keeps the query and the highlight. The
-- query matches by words: every word must be a substring of the title, the
-- first prompt, the last reply, the folder or the id, in any order. A
-- delete or an export that the daemon refuses says why in the line under
-- the list, and nowhere else: both requests are sent with `claim_error`.

local Pick = require("rb.ui.kit.pick")
local shared = require("rb.ui.pickers.shared")
local text = require("rb.ui.kit.text")

-- The words the picker says, as `rb.opt.ui.picker.text.session` replaces
-- them. `%s` takes the path or the message.
local WORDS = {
  loading = "loading...",
  empty = "Nothing to resume. Sessions appear here once you have talked to the model.",
  deleted = "Session deleted.",
  exporting = "Exporting...",
  exported = "Exported to %s",
  failed = "%s failed: %s",
  delete = "Delete",
  export = "Export",
  list = "Listing sessions",
  open = "That session is open. Switch to another one first.",
  untitled = "(untitled)",
}

local COLUMNS = { "title", "updated", "messages", "cwd" }

local function word(state, key)
  return state.words[key] or WORDS[key]
end

-- One line of what the daemon or a session wrote: runs of whitespace
-- become one space, and the bidi controls show as code points.
local function squash(value)
  return (tostring(value or ""):gsub("%s+", " "))
end

local function one_line(value)
  return rb.ui.visible(squash(value))
end

-- `3m`, `2h`, `5d`. Under a minute is `now`.
local function age(updated_at, now)
  local secs = math.max(0, (now or os.time()) - (updated_at or 0))
  if secs < 60 then
    return "now"
  elseif secs < 3600 then
    return ("%dm"):format(secs // 60)
  elseif secs < 86400 then
    return ("%dh"):format(secs // 3600)
  end
  return ("%dd"):format(secs // 86400)
end

-- A folder with `$HOME` as `~`, cut from the left with `…` past `max`
-- characters so the folder's own name stays.
local function short_path(path, max)
  if path == nil or path == "" then
    return ""
  end
  local home = os.getenv("HOME") or ""
  if home ~= "" and path:sub(1, #home) == home then
    local rest = path:sub(#home + 1)
    if rest == "" then
      path = "~"
    elseif rest:sub(1, 1) == "/" then
      path = "~" .. rest
    end
  end
  local length = utf8.len(path) or #path
  if length > max then
    local from = utf8.offset(path, length - max + 2)
    if from then
      path = "…" .. path:sub(from)
    end
  end
  return path
end

-- The label the filter and the delete prompt name a session by: its title,
-- else the start of its first prompt, else a placeholder.
local function label_of(session, untitled)
  local title = session.title and session.title.text
  if type(title) == "string" and title ~= "" then
    return title
  end
  if type(session.first_prompt) == "string" and session.first_prompt ~= "" then
    return session.first_prompt
  end
  return untitled
end

-- The current project's sessions first, each group newest first.
local function sorted(sessions, working_dir)
  local order = {}
  for i, session in ipairs(sessions) do
    order[#order + 1] = { session = session, at = i, project = session.working_dir == working_dir }
  end
  table.sort(order, function(a, b)
    if a.project ~= b.project then
      return a.project
    end
    local ua, ub = a.session.updated_at or 0, b.session.updated_at or 0
    if ua ~= ub then
      return ua > ub
    end
    return a.at < b.at
  end)
  local out = {}
  for i, entry in ipairs(order) do
    out[i] = entry.session
  end
  return out
end

-- The rows. Per-item data lives in the item's `value`, so a `picker.row`
-- hook reads `vm.value.id` and its kin; the columns come from the column
-- names the option names, in that order, and a name the builder does not
-- know draws an empty cell. A session of the current project leaves the
-- `cwd` cell blank: the whole list is about that folder unless it says
-- another.
local function build_items(state)
  local items, at_current = {}, 1
  local mark = state.glyphs.current or "●"
  local now = os.time()
  for i, session in ipairs(sorted(state.sessions, state.working_dir)) do
    local label = label_of(session, word(state, "untitled"))
    local current = session.id == state.current_id
    local project = session.working_dir == state.working_dir
    local value = {
      id = session.id,
      title = session.title and session.title.text or nil,
      cwd = session.working_dir,
      created_at = session.created_at,
      updated_at = session.updated_at,
      messages = session.message_count,
      model = session.model_name,
      current = current,
      project = project,
      first_prompt = session.first_prompt,
      preview = session.preview,
    }
    local cells = {}
    for _, name in ipairs(state.columns) do
      local cell = ""
      if name == "title" then
        cell = one_line(label)
        if current then
          cell = mark .. " " .. cell
        end
      elseif name == "updated" then
        cell = age(session.updated_at, now)
      elseif name == "messages" then
        cell = ("%d msgs"):format(session.message_count or 0)
      elseif name == "cwd" then
        cell = project and "" or one_line(short_path(session.working_dir, 32))
      elseif name == "model" then
        cell = one_line(session.model_name)
      elseif name == "id" then
        cell = one_line(session.id)
      end
      cells[#cells + 1] = { text = cell }
    end
    if current then
      at_current = i
    end
    items[#items + 1] = {
      label = squash(label),
      detail = table.concat({
        session.first_prompt or "",
        session.preview or "",
        session.working_dir or "",
        session.id or "",
      }, " "),
      style = current and "ui.picker.current" or nil,
      value = value,
      columns = cells,
    }
  end
  return items, at_current
end

-- The preview pane: the last reply, then the first prompt, model and id.
local function preview(item)
  local value = item.value or {}
  local lines = {}
  local function add(label, body, style)
    if body ~= nil and body ~= "" then
      lines[#lines + 1] = {
        kind = "line",
        spans = {
          { text = label .. " ", style = "ui.picker.dim" },
          { text = one_line(body), style = style },
        },
      }
    end
  end
  add("reply", value.preview ~= "" and value.preview or "no reply yet")
  add("first", value.first_prompt)
  add("model", value.model)
  add("folder", value.cwd)
  add("id", value.id)
  return { kind = "vstack", children = lines }
end

-- The window: a Pick with one status line under the list.
local SessionPick = Pick:extend("SessionPick")

function SessionPick:init(opts)
  self.state = opts.state
  SessionPick.super.init(self, opts)
end

-- What the line under the list says: the last thing a key did, else the
-- state of the list.
local function status_of(state)
  if state.status then
    return state.status, state.err
  end
  if not state.loaded then
    return word(state, "loading"), false
  end
  if #state.sessions == 0 then
    return word(state, "empty"), false
  end
  return nil, false
end

function SessionPick:_nodes()
  local inner = SessionPick.super._nodes(self)
  local line, err = status_of(self.state)
  if not line then
    return inner
  end
  return {
    kind = "vstack",
    gap = 0,
    constraints = { "grow:1", "fixed:1" },
    children = {
      inner,
      {
        kind = "text",
        text = rb.ui.visible(line),
        style = err and "ui.picker.status.err" or "ui.picker.status",
      },
    },
  }
end

-- Open the picker. `opts` is what `rb.ui.pickers.open` carried, its
-- session context filled by the host: `session_id`, `working_dir` and
-- `current_session_id`.
local function open(opts)
  opts = opts or {}
  local state = {
    sessions = {},
    loaded = false,
    status = nil,
    err = false,
    done = false,
    working_dir = opts.working_dir,
    current_id = opts.current_session_id or opts.session_id,
    columns = shared.opt("session", "columns") or COLUMNS,
    glyphs = rb.ui.surface.opt("picker", "glyphs", {}).session or {},
    words = rb.ui.surface.opt("picker", "text", { id = "session" }).session or {},
  }

  local function refresh()
    if state.done then
      return
    end
    local items = build_items(state)
    shared.drop_empty_columns(items, #state.columns)
    rb.ui.picker.refresh("session", items)
    if state.win then
      state.win:redraw()
    end
  end

  -- A line under the list, or, when the picker is already gone, a notice.
  local function say(message, err)
    if state.done then
      if err then
        rb.ui.notify({ text = message, level = "warn" })
      end
      return
    end
    state.status = message
    state.err = err or false
    if state.win then
      state.win:redraw()
    end
  end

  local function failed(verb)
    return function(message)
      say(word(state, "failed"):format(verb, message), true)
    end
  end

  local function ended()
    state.done = true
    if state.handle then
      state.handle:remove()
      state.handle = nil
    end
  end

  local function delete(ctx)
    local item = ctx.item
    if not item then
      return
    end
    local value = item.value
    if value.id == state.current_id then
      rb.ui.notify({ text = word(state, "open"), level = "warn" })
      return
    end
    rb.ui.confirm({
      title = "Delete session",
      message = ('Delete "%s"?'):format(one_line(item.label)),
      choices = { "&Yes, delete it", "&No, keep it" },
      default = false,
    }, function(choice)
      -- The open session may have changed while the question was up.
      if choice ~= 1 or value.id == state.current_id then
        return
      end
      state.status = nil
      rb.ui.ipc.send("DeleteSession", { session_id = value.id }, {
        claim_error = failed(word(state, "delete")),
      })
    end)
  end

  local function export(ctx)
    local item = ctx.item
    if not item then
      return
    end
    say(word(state, "exporting"), false)
    rb.ui.ipc.send("ExportSession", { session_id = item.value.id, format = "markdown" }, {
      claim_error = failed(word(state, "export")),
    })
  end

  state.win = SessionPick.new({
    state = state,
    id = "session",
    title = shared.opt("session", "titles") or "Sessions",
    items = {},
    match = "words",
    footer = shared.opt("session", "hints") ~= false,
    choose = "resume",
    cancel = "close",
    preview = preview,
    keys = {
      ["<C-d>"] = { delete, desc = "delete" },
      ["<C-e>"] = { export, desc = "export" },
    },
    on_select = function(item)
      ended()
      rb.ui.session.resume(item.value.id)
    end,
    on_cancel = ended,
  }):mount()

  -- The window is up, so the listener is registered after it: a mount that
  -- fails raises out of `open` before this, and no handler stays behind
  -- with a picker that never opened.
  state.handle = rb.ui.on("server.event", function(ctx)
    if state.done then
      return
    end
    local payload = ctx.payload or {}
    if ctx.type == "SessionList" then
      state.sessions = payload.sessions or {}
      state.loaded = true
      refresh()
    elseif ctx.type == "SessionDeleted" then
      for i = #state.sessions, 1, -1 do
        if state.sessions[i].id == payload.session_id then
          table.remove(state.sessions, i)
        end
      end
      state.status, state.err = word(state, "deleted"), false
      refresh()
    elseif ctx.type == "SessionExported" then
      say(word(state, "exported"):format(payload.path or ""), false)
    end
  end, { types = { "SessionList", "SessionDeleted", "SessionExported" } })

  rb.ui.ipc.send("ListSessions", {}, {
    claim_error = failed(word(state, "list")),
  })
  return true
end

require("rb.ui.pickers.shipped").session = open
