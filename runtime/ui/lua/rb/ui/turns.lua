-- /rewind and /fork: pick one of your earlier turns. The daemon lists the
-- turns it may cut at, how many workspace files changed after each (the
-- daemon snapshots the workspace around every turn), and does the cutting.
-- This file is the picker and the question a rewind asks first, which says
-- what happens to those files. /undo is the same flow with none of that:
-- it cuts at the newest turn of yours the moment the list arrives and takes
-- the files with it.

local M = {}

-- { mode = "rewind", "fork" or "undo", session_id } while a ListTurns request waits for its TurnList.
local pending

-- The cut a /undo waits to make, set when its TurnList arrives. An event
-- handler cannot send a request, so it stashes the cut here and queues the
-- action below, whose context can.
local undo_cut

-- Send the cut a /undo stashed. Runs when the loop can wait, with the
-- command context an action gets. The files go back with the conversation:
-- that is what /undo is for, so it never asks.
rb.ui.action.register("rb.ui.turns.undo", function(ctx)
  local cut = undo_cut
  undo_cut = nil
  if not cut then return nil end
  return ctx.ipc.request("RewindSession", {
    session_id = cut.session_id,
    message_id = cut.message_id,
    expected_revision = cut.revision,
    restore = "both",
  })
end, { description = "Cut the conversation back one prompt and restore its files, from /undo" })

-- The last code restore this UI saw (`SessionRewound` carrying `code`)
-- and how many turns finished in its session since (`TurnReady`). `/redo`
-- puts the files of the moment right before that restore back, so a turn
-- that ran since is work it would step over: the command asks first. A
-- turn whose snapshot was taken also empties the daemon's redo stack; one
-- whose snapshot failed or was refused, and another session's turns in
-- the same workspace, the daemon refuses on its own — the question comes
-- first, the daemon's refusal is what the user then sees.
local restore

rb.ui.on("server.event", function(ctx)
  local payload = ctx.payload or {}
  if ctx.type == "SessionRewound" then
    if payload.code then
      restore = { session_id = payload.session_id, turns = 0 }
    end
  elseif ctx.type == "TurnReady"
      and restore
      and restore.session_id == payload.session_id then
    restore.turns = restore.turns + 1
  end
end, { types = { "SessionRewound", "TurnReady" } })

-- `/redo`: the files go back the way they were right before the last code
-- restore. Nothing is cut, and when turns ran since that restore the
-- question is asked first, because their file changes are what goes.
function M.redo(ctx)
  if restore and restore.turns > 0 then
    rb.ui.confirm({
      title = "Redo",
      message = "Turns ran since that restore. Put the files back anyway?",
      -- Only `y` goes ahead: Enter starts on No, the answer that keeps
      -- the newer work.
      choices = { "&Yes, put them back", "&No, keep them" },
      default = false,
    }, function(choice, confirm_ctx)
      if choice == 1 then
        return confirm_ctx.ipc.request("RedoRestore", {
          session_id = confirm_ctx.session_id,
        })
      end
    end)
    return nil
  end
  return ctx.ipc.request("RedoRestore", { session_id = ctx.session_id })
end

local function plural(n)
  return n == 1 and "" or "s"
end

local function age(created_at)
  local diff = os.time() - (tonumber(created_at) or 0)
  if diff < 60 then
    return "just now"
  elseif diff < 3600 then
    return string.format("%dm ago", diff // 60)
  elseif diff < 86400 then
    return string.format("%dh ago", diff // 3600)
  end
  return string.format("%dd ago", diff // 86400)
end

local function visible(s)
  return rb.ui.visible((tostring(s or ""):gsub("%s+", " ")))
end

-- The selected prompt is excluded, so a branch which copied prompt N
-- belongs immediately below N. Unverified splits (old logs or a rewind)
-- have no edge: matching a turn number alone could point at a new prompt.
local function history_rows(turns, branches, session_id)
  local by_turn, rows = {}, {}
  local guide_width = 4 + math.max(2, #tostring(#turns))
  for _, branch in ipairs(branches or {}) do
    local at = branch.after_turn or 0
    by_turn[at] = by_turn[at] or {}
    table.insert(by_turn[at], branch)
  end

  -- Keep the full prompt searchable without putting it on screen or
  -- sending its images back through Lua for every cursor move.
  local function add(guide, label, search, hint, value, style)
    rows[#rows + 1] = {
      label = label, detail = search, hint = hint, value = value,
      columns = {
        { text = guide, width = guide_width, style = style or "ui.muted" },
        { text = label, label_from = 0 },
      },
    }
  end

  local function links(at)
    for _, branch in ipairs(by_turn[at] or {}) do
      local label = branch.relation .. "  " .. visible(branch.title)
      add(at == 0 and "  ◇" or "├────◆", label, branch.session_id,
        branch.session_id:sub(1, 8), { branch = branch }, "ui.accent")
    end
  end

  links(0)
  local latest
  for i, turn in ipairs(turns) do
    local hint = age(turn.created_at)
    local files = turn.files_changed or 0
    if files > 0 then
      hint = string.format("%d file%s · %s", files, plural(files), hint)
    end
    local label = visible(turn.preview)
    if label == "" then label = "(attachment)" end
    local guide = string.format("%s─○ %02d", i == 1 and "╭" or "├", turn.index)
    add(guide, label, turn.prompt, hint, { index = i })
    latest = #rows
    links(turn.index)
  end
  add("╰─●", "HEAD  ·  the whole conversation", session_id, "current", { whole = true }, "ui.accent")
  return rows, latest
end

local function preview(value, turns, mode, session_id)
  local lines = {}
  local function line(label, body)
    lines[#lines + 1] = { kind = "line", spans = {
      { text = label .. "  ", style = "ui.accent" },
      { text = body },
    } }
  end
  if value.branch then
    local branch = value.branch
    local at = branch.after_turn
    line("Enter", "Resume " .. visible(branch.title))
    line("Split", at and ("After turn " .. at) or "Outside the visible history")
    line("ID", branch.session_id)
  elseif value.whole then
    line("HEAD", string.format("%d turn%s  ·  %s", #turns, plural(#turns), session_id:sub(1, 8)))
    if mode == "fork" then
      line("Enter", "Fork all turns into a new session")
    else
      line("↑", "Select a prompt to rewind")
    end
    line("Files", "Forks share the current folder")
  else
    local turn = turns[value.index]
    local n = turn.index - 1
    local heading = "Before turn " .. turn.index
    if mode == "fork" then
      line(heading, n > 0 and string.format("Copy %d turn%s", n, plural(n)) or "No earlier prompt to copy")
      line("Files", "Forks share the current folder")
    else
      line(heading, string.format("Remove %d message%s", turn.removed_messages, plural(turn.removed_messages)))
      local paths = {}
      for _, path in ipairs(turn.snapshot_paths or {}) do paths[#paths + 1] = visible(path) end
      local extra = (turn.files_changed or 0) - #paths
      if extra > 0 then paths[#paths + 1] = "+" .. extra .. " more" end
      line("Files", #paths > 0 and table.concat(paths, " · ") or "Conversation only")
    end
    line("Prompt", visible(turn.prompt))
  end
  return { kind = "vstack", children = lines }
end

-- Both history views insist on a deliberate choice before a restore.
function M.confirm_rewind(turn, revision, session_id)
  local removed = tonumber(turn.removed_messages) or 0
  local files = tonumber(turn.files_changed) or 0
  local function rewind(restore, ctx)
    if session_id ~= ctx.session_id then
      rb.ui.notify({ text = "Session changed. Reopen the history.", level = "warn" })
      return nil
    end
    return ctx.ipc.request("RewindSession", {
      session_id = ctx.session_id,
      message_id = turn.message_id,
      expected_revision = revision,
      restore = restore,
    })
  end
  if files == 0 then
    local workspace = "Workspace files and shell effects stay as they are."
    rb.ui.confirm({
      title = "Rewind",
      message = string.format(
        "Rewind to before turn %s? %d message%s leave the conversation. " .. workspace,
        tostring(turn.index), removed, plural(removed)
      ),
      choices = { "&Yes, rewind", "&No, keep" },
      default = false,
    }, function(choice, ctx)
      if choice == 1 then
        return rewind("conversation", ctx)
      end
    end)
    return
  end
  local question = string.format(
    "Rewind to before turn %s? %d message%s leave the conversation and %d file%s changed since.",
    tostring(turn.index), removed, plural(removed), files, plural(files)
  )
  question = question .. " A code restore also replaces newer edits in the shared folder. Shell effects stay."
  rb.ui.confirm({
    title = "Rewind",
    message = question,
    default = 0,
    -- Distinct hotkeys: `c` is the conversation, so code takes `e` and the
    -- way out `n` (Esc closes too). The four buttons are wider than a
    -- dialog's usual cap, so the row is given room.
    width = 92,
    choices = {
      "&Restore code and conversation",
      "&Conversation only",
      "Cod&e only",
      "Do&n't rewind",
    },
  }, function(choice, ctx)
    if choice == 1 then
      return rewind("both", ctx)
    elseif choice == 2 then
      return rewind("conversation", ctx)
    elseif choice == 3 then
      return rewind("code", ctx)
    end
  end)
end

local function open_picker(mode, payload, turns)
  local session_id, revision = payload.session_id, payload.revision
  local rewind = mode == "rewind"
  local rows, latest = history_rows(turns, payload.branches, session_id)
  rb.ui.kit.pick.open({
    title = rewind and "Rewind to · History" or "Fork from · History",
    preset = "vertical",
    win = { min_width = 24, max_width = 104, max_height = math.max(14, #rows + 10) },
    items = rows,
    selected = rewind and latest or #rows,
    match = "words",
    preview = function(item) return preview(item.value, turns, mode, session_id) end,
    on_select = function(item, ctx)
      local value = item.value
      if session_id ~= ctx.session_id then
        rb.ui.notify({ text = "Session changed. Reopen the history.", level = "warn" })
      elseif value.branch then
        rb.ui.session.resume(value.branch.session_id)
      elseif rewind then
        if value.index then
          M.confirm_rewind(turns[value.index], revision, session_id)
        else
          rb.ui.notify({ text = "Already at HEAD. Choose an earlier prompt to rewind." })
        end
      elseif value.index == 1 then
        rb.ui.notify({ text = "No earlier prompt to copy. Use /new for a fresh session.", level = "warn" })
      else
        local turn = turns[value.index]
        return ctx.ipc.request("ForkSession", {
          session_id = session_id,
          message_id = turn and turn.message_id or nil,
          expected_revision = revision,
        })
      end
    end,
  })
end

-- Ask the daemon for the turns. The picker opens when the list arrives,
-- unless the mode is one that acts on the list itself.
function M.request(mode, ctx)
  pending = { mode = mode, session_id = ctx.session_id }
  return ctx.ipc.request("ListTurns", { session_id = ctx.session_id })
end

-- /undo: step back one prompt. The same list, but no picker and no
-- question: the cut goes to the newest turn of yours as soon as the daemon
-- answers, and the prompt returns to the input box as a rewind's does.
function M.undo(ctx)
  return M.request("undo", ctx)
end

rb.ui.on("server.event", function(ctx)
  local payload = ctx.payload or {}
  local wanted = pending
  -- A list for another session is not the answer to this request.
  if not wanted or (wanted.session_id and payload.session_id ~= wanted.session_id) then
    return
  end
  local mode = wanted.mode
  pending = nil
  -- A workspace the store refuses has no snapshots at all: every turn would
  -- show zero files changed and no rewind could restore any, so say why
  -- before the picker misleads.
  if payload.snapshot_refusal then
    rb.ui.msg.notify({
      text = "No file snapshots for this workspace: a rewind cuts the conversation only.",
      detail = tostring(payload.snapshot_refusal),
      level = "warn",
    })
  end
  local turns = payload.turns or {}
  if mode == "undo" then
    if #turns == 0 then
      rb.ui.notify({ text = "Nothing to undo", level = "warn" })
      return
    end
    -- The list is oldest first, so the last turn is the newest prompt.
    undo_cut = {
      session_id = wanted.session_id,
      message_id = turns[#turns].message_id,
      revision = payload.revision,
    }
    rb.ui.action.run("rb.ui.turns.undo")
    return
  end
  if #turns == 0 then
    rb.ui.notify({ text = "No turns yet. Talk to the model first.", level = "warn" })
    return
  end
  open_picker(mode, payload, turns)
end, { types = { "TurnList" } })

return M
