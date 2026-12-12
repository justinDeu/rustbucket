-- The keys of the `/agents` view. `Enter` opens a child, `s` steers a
-- running one, `x` cancels one after a confirm that defaults to keeping
-- it, `m` changes a running child's permission mode — every row answers
-- those. `r` resumes a finished direct child, `a` applies an isolated
-- child's changes after a confirm, `D` discards them after a confirm that
-- defaults to keeping them — those three act on the session's own children
-- only: a descendant belongs to the child that spawned it.

local M = {}

-- The alias of the run `id`, from the roster the host mirrors.
local function alias_of(id)
  for _, run in ipairs(rb.ui.agent.list()) do
    if run.id == id then
      return run.alias or id
    end
  end
  return id
end

-- A descendant's refusal: its parent owns it.
local function belongs_to_parent(row, verb)
  local parent = alias_of(row.run.parent_session_id)
  rb.ui.notify({
    text = string.format("%s belongs to %s: open that agent to %s it", row.alias, parent, verb),
    level = "warn",
  })
  return nil
end

-- Only the session's own children answer r, a and D.
local function own_child(row, verb, fn)
  if (tonumber(row.run.depth) or 0) > 0 then
    return belongs_to_parent(row, verb)
  end
  return fn(row)
end

local function ask_steer(row)
  rb.ui.prompt({
    prompt = "Steer " .. row.alias,
    placeholder = "the message joins its next request",
  }, function(value)
    if not value then
      return nil
    end
    local text = value:gsub("^%s+", ""):gsub("%s+$", "")
    if text == "" then
      rb.ui.notify({ text = "nothing to send", level = "warn" })
      return nil
    end
    rb.ui.agent.steer(row.id, text)
    return nil
  end)
  return nil
end

local function ask_cancel(row)
  rb.ui.confirm({
    title = "Cancel " .. row.alias,
    message = "Stop " .. row.alias .. "? Its work so far stays in its transcript.",
    choices = { "&Yes, cancel it", "&No, keep it" },
    default = false,
  }, function(choice, ctx)
    if choice == 1 then
      return ctx.ipc.request("CancelAgent", {
        session_id = ctx.session_id,
        child_session_id = row.id,
      })
    end
  end)
  return nil
end

local function ask_resume(row)
  rb.ui.prompt({
    prompt = "Resume " .. row.alias,
    placeholder = "it runs another turn in the background",
  }, function(value)
    if not value then
      return nil
    end
    local text = value:gsub("^%s+", ""):gsub("%s+$", "")
    if text == "" then
      rb.ui.notify({ text = "nothing to send", level = "warn" })
      return nil
    end
    rb.ui.agent.resume(row.id, text)
    return nil
  end)
  return nil
end

-- What the confirm of an apply says: the counts of the roster row.
local function change_words(run)
  local changes = type(run.changes) == "table" and run.changes or nil
  if not changes then
    return "Apply its changes to the workspace?"
  end
  local files = tonumber(changes.files) or 0
  return string.format(
    "Apply %d file%s (+%d −%d) to the workspace?",
    files,
    files == 1 and "" or "s",
    tonumber(changes.added) or 0,
    tonumber(changes.removed) or 0
  )
end

local function ask_apply(row)
  rb.ui.confirm({
    title = "Apply " .. row.alias,
    message = change_words(row.run),
    choices = { "&Yes, apply them", "&No" },
    default = false,
  }, function(choice)
    if choice == 1 then
      rb.ui.agent.apply(row.id)
    end
    return nil
  end)
  return nil
end

local function ask_discard(row)
  rb.ui.confirm({
    title = "Discard " .. row.alias,
    message = "Remove " .. row.alias
      .. "'s workspace copy without applying? Its transcript stays.",
    choices = { "&Yes, discard it", "&No, keep it" },
    default = false,
  }, function(choice)
    if choice == 1 then
      rb.ui.agent.apply(row.id, { discard = true })
    end
    return nil
  end)
  return nil
end

---Open the row's child: the window closes and the child's view opens.
function M.open(row, wctx)
  if not row then
    return nil
  end
  wctx.close()
  rb.ui.agent.open(row.id)
  return nil
end

---Steer the row's running child.
function M.steer(row)
  if not row then
    return nil
  end
  if row.run.status ~= "running" then
    rb.ui.notify({ text = row.alias .. " has finished: enter opens its transcript" })
    return nil
  end
  return ask_steer(row)
end

---Cancel the row's running child.
function M.cancel(row)
  if not row then
    return nil
  end
  if row.run.status ~= "running" then
    rb.ui.notify({ text = row.alias .. " has finished: enter opens its transcript" })
    return nil
  end
  return ask_cancel(row)
end

---Change the row's running child's permission mode.
function M.mode(row)
  if not row then
    return nil
  end
  if row.run.status ~= "running" then
    rb.ui.notify({ text = row.alias .. " has finished: enter opens its transcript" })
    return nil
  end
  return { kind = "ui_action", action = "agent.control." .. row.id }
end

---Resume the row's finished child, if it is the session's own.
function M.resume(row)
  if not row then
    return nil
  end
  if row.run.status == "running" then
    rb.ui.notify({ text = row.alias .. " is still running: steer it instead" })
    return nil
  end
  return own_child(row, "resume", ask_resume)
end

local function managed_by_git(row)
  if row.run.isolation ~= "project_worktree" then return false end
  rb.ui.notify({ text = row.alias .. " works on a Git branch. Manage it with Git or a merge request." })
  return true
end

---Apply the row's isolated child's changes, if it is the session's own.
function M.apply(row)
  if not row then
    return nil
  end
  if managed_by_git(row) then return nil end
  if not row.run.isolation then
    rb.ui.notify({
      text = row.alias .. " ran in the parent's workspace: nothing to apply",
      level = "warn",
    })
    return nil
  end
  if row.run.status == "running" then
    rb.ui.notify({
      text = row.alias .. " is still running: wait for it to finish, or cancel it first",
      level = "warn",
    })
    return nil
  end
  local changes = type(row.run.changes) == "table" and row.run.changes or nil
  if not changes or (tonumber(changes.files) or 0) == 0 or changes.applied then
    rb.ui.notify({ text = row.alias .. " has no unapplied changes: nothing to apply", level = "warn" })
    return nil
  end
  return own_child(row, "apply", ask_apply)
end

---Discard the row's isolated child's changes, if it is the session's own.
function M.discard(row)
  if not row then
    return nil
  end
  if managed_by_git(row) then return nil end
  if not row.run.isolation then
    rb.ui.notify({
      text = row.alias .. " ran in the parent's workspace: nothing to discard",
      level = "warn",
    })
    return nil
  end
  if row.run.status == "running" then
    rb.ui.notify({
      text = row.alias .. " is still running: wait for it to finish, or cancel it first",
      level = "warn",
    })
    return nil
  end
  if type(row.run.changes) ~= "table" then
    rb.ui.notify({ text = row.alias .. " has no workspace copy left: nothing to discard", level = "warn" })
    return nil
  end
  return own_child(row, "discard", ask_discard)
end

return M
