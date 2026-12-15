-- The todo list the model keeps: the tool, the record in the session, what
-- the UI half is sent, and the optional nudge.
--
-- The list of a session is its newest `todos` entry. Entries are cut with
-- the transcript, so a rewind takes back the lists the cut turns wrote, and a
-- resume finds the list where it was left. Per-session counters live in
-- `rb.session.state` for the same reason: two children never share them.

local list = require("rb.todo.list")

local TOOL = "todo_write"

-- Short on purpose: the definition is part of every request.
local DESCRIPTION = "Track a multi-step task. Send the whole list each call. "
  .. "Keep one item in_progress and mark items completed as you finish them."

local SCHEMA = {
  type = "object",
  properties = {
    todos = {
      type = "array",
      items = {
        type = "object",
        properties = {
          content = { type = "string" },
          status = { type = "string", enum = { "pending", "in_progress", "completed" } },
          active_form = { type = "string", description = "Present tense, e.g. Running tests" },
        },
        required = { "content", "status" },
        additionalProperties = false,
      },
    },
  },
  required = { "todos" },
  additionalProperties = false,
}

-- The newest list the session holds, empty when it holds none.
local function stored()
  local rows = rb.session.entries("todos")
  local last = rows[#rows]
  return last and last.data or {}
end

-- Hand the list to the UI half. An empty list clears what the daemon kept.
local function publish(todos)
  if #todos == 0 then
    rb.emit("items", nil)
  else
    rb.emit("items", todos)
  end
end

local function run(input)
  local todos, err = list.validate(input.todos)
  if not todos then
    return { output = err, is_error = true }
  end
  local before = stored()
  rb.session.append("todos", todos)
  rb.session.state.set("updated", rb.session.state.get("turn") or 0)
  publish(todos)
  return { output = list.summary(todos), display = list.display(before, todos) }
end

-- Restate active work on resume and the current list after compaction.
local function notes(ctx, nudge_after)
  if ctx.reason == "compact" or ctx.reason == "resume" then
    local todos = stored()
    if #todos == 0 or (ctx.reason == "resume" and list.counts(todos).open == 0) then
      return nil
    end
    return { { key = "list", text = list.reminder(todos), on_compact = "reinject" } }
  end
  if ctx.reason ~= "turn_start" or nudge_after == 0 or ctx.agent then
    return nil
  end
  local turn = (rb.session.state.get("turn") or 0) + 1
  rb.session.state.set("turn", turn)
  local updated = rb.session.state.get("updated")
  if updated == nil then
    return nil
  end
  local quiet_since = math.max(updated, rb.session.state.get("nudged") or 0)
  if turn - quiet_since <= nudge_after then
    return nil
  end
  local open = list.counts(stored()).open
  if open == 0 then
    return nil
  end
  rb.session.state.set("nudged", turn)
  return { { key = "nudge", text = list.nudge(open, turn - updated) } }
end

rb.plugin.setup(function(opts)
  if not opts.tool then
    return
  end
  local nudge_after = opts.nudge_after_turns

  rb.tools.register({
    name = TOOL,
    description = DESCRIPTION,
    input_schema = SCHEMA,
    permission = { category = "other", default_effect = "allow" },
    concurrency = "exclusive",
    run = run,
  })

  -- A session that comes back (resume, fork, reload) shows its list at once.
  rb.on("session.start", function(ctx)
    if ctx.source == "child" then
      return
    end
    local todos = stored()
    if #todos > 0 then
      publish(todos)
    end
  end)

  rb.on("context.inject", function(ctx)
    return notes(ctx, nudge_after)
  end)

  -- A rewind changes the list without a call, so the UI half asks for the
  -- list the cut transcript holds.
  rb.rpc.register("sync", function()
    local todos = stored()
    publish(todos)
    return { items = #todos }
  end)
end)
