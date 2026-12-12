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

-- Every word of the query must be in the whole prompt, not only the row.
local function matches(turn, words)
  local haystack = tostring(turn.prompt or turn.preview or ""):lower()
  for _, word in ipairs(words) do
    if not haystack:find(word, 1, true) then
      return false
    end
  end
  return true
end

local function items_for(mode, turns)
  return function(query)
    local words = {}
    for word in tostring(query or ""):lower():gmatch("%S+") do
      words[#words + 1] = word
    end
    local items = {}
    if mode == "fork" and #words == 0 then
      items[#items + 1] = { label = "(the whole conversation)", value = { whole = true } }
    end
    -- Newest first: the turn a rewind most often wants.
    for i = #turns, 1, -1 do
      local turn = turns[i]
      if matches(turn, words) then
        local detail = age(turn.created_at)
        local files = tonumber(turn.files_changed) or 0
        if files > 0 then
          detail = string.format("%s, %d file%s", detail, files, plural(files))
        end
        items[#items + 1] = {
          label = string.format("%3d  %s", turn.index or i, turn.preview or ""),
          detail = detail,
          value = { turn = turn },
        }
      end
    end
    return items
  end
end

-- A rewind asks again before it cuts. Only `y` cuts, so a habitual Enter is
-- safe. When files changed since the turn, the question says what happens
-- to them: the default brings them back with the conversation.
function M.confirm_rewind(turn, revision, tree_session)
  local removed = tonumber(turn.removed_messages) or 0
  local files = tonumber(turn.files_changed) or 0
  local function rewind(restore, ctx)
    if tree_session and tree_session ~= ctx.session_id then
      rb.ui.notify({ text = "Session changed. Open /tree again.", level = "warn" })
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
    local workspace = "No workspace files changed since, and shell effects stay as they are."
    if tree_session then
      workspace = "Workspace files and shell effects stay as they are."
    end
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
  if tree_session then
    question = question .. " A code restore also replaces newer edits in the shared folder. Shell effects stay."
  end
  rb.ui.confirm({
    title = "Rewind",
    message = question,
    default = tree_session and 0 or 1,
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

local function open_picker(mode, revision, turns)
  local rewind = mode == "rewind"
  rb.ui.kit.pick.open({
    title = rewind and "Rewind to" or "Fork from",
    items = items_for(mode, turns),
    on_select = function(item, ctx)
      local value = item.value or {}
      if rewind then
        if value.turn then
          M.confirm_rewind(value.turn, revision)
        end
        return nil
      end
      -- A fork changes nothing, so it goes at once.
      local turn = value.turn
      return ctx.ipc.request("ForkSession", {
        session_id = ctx.session_id,
        message_id = turn and turn.message_id or nil,
        expected_revision = turn and revision or nil,
      })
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
  open_picker(mode, payload.revision, turns)
end, { types = { "TurnList" } })

return M
