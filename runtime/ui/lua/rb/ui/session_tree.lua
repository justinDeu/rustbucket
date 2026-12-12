-- /tree: the sessions in this folder and where their conversations
-- branched. Only the current session asks for turn details. Opening a
-- different branch uses the usual resume flow, including its leave check.

local kit = rb.ui.kit
local text = kit.text
local show_controls = require("rb.ui.visible")
local M = {}

local function visible(s)
  return show_controls((tostring(s or ""):gsub("%s+", " ")))
end

local function title(session)
  local name = session.title and session.title.text or session.first_prompt
  return name and name ~= "" and visible(name) or "Untitled session"
end

local function count(n, noun)
  return string.format("%d %s%s", n, noun, n == 1 and "" or "s")
end

-- Leave a branch whose parent was deleted at the top level. Old records
-- have no fork position, so do not infer it from today's message count.
local function branch(session, active)
  local fork = session.forked_from
  local at = session.copied_turns
  return {
    id = session.id,
    icon = active and "●" or nil,
    text = title(session),
    detail = fork and (at and ("after turn " .. at) or "fork") or nil,
    hint = active and "current" or count(session.message_count or 0, "msg"),
    open = true,
    children = {},
    value = { session = session },
  }
end

-- Index first. A newly edited fork can be listed before its parent. Keep
-- broken or cyclic parent links from hiding the branch or recursing forever.
local function forest(sessions, current, dir, turns)
  local nodes, roots = {}, {}
  for _, session in ipairs(sessions) do
    nodes[session.id] = branch(session, session.id == current)
  end
  if not nodes[current] then
    -- The session list leaves out sessions that have no messages.
    nodes[current] = branch({ id = current, working_dir = dir, first_prompt = "New session" }, true)
    roots[1] = nodes[current]
  end
  for _, session in ipairs(sessions) do
    local node = nodes[session.id]
    local parent = nodes[session.forked_from]
    local ancestor = parent
    while ancestor and ancestor ~= node do
      ancestor = ancestor.parent
    end
    if parent and not ancestor then
      node.parent = parent
      table.insert(parent.children, node)
    else
      roots[#roots + 1] = node
    end
  end
  -- Keep the branch containing the open session first.
  local active = nodes[current]
  local root = active
  while root.parent do root = root.parent end
  for i, node in ipairs(roots) do
    if node == root then
      table.insert(roots, 1, table.remove(roots, i))
      break
    end
  end
  -- The daemon lists legal cut points oldest first. Keep the latest one
  -- next to the current session, above its child branches.
  local children = {}
  for i = #turns, 1, -1 do
    local turn = turns[i]
    local files = tonumber(turn.files_changed) or 0
    children[#children + 1] = {
      id = "turn:" .. turn.message_id,
      text = string.format("%02d  %s", turn.index, visible(turn.preview)),
      hint = files > 0 and count(files, "file") or nil,
      value = { session = active.value.session, turn = turn },
    }
  end
  for _, node in ipairs(active.children) do
    children[#children + 1] = node
  end
  active.children = children
  return roots
end

local function detail(boxes, node, width, active, git)
  local function line(name, value, style)
    local row = text.line()
    row:append("  " .. text.pad(name, 9), "ui.muted")
    row:append(text.ellipsize(value, math.max(1, width - 11)), style)
    boxes[#boxes + 1] = row
  end
  local session, turn = node.value.session, node.value.turn
  if turn then
    boxes[#boxes + 1] = text.rule(width, { text = "Before turn " .. turn.index })
    line("Fork", turn.index == 1 and "No earlier prompt to copy" or "Keep earlier messages in a new session")
    line("Rewind", "Remove " .. count(turn.removed_messages, "message") .. " from this session")
    local files = turn.files_changed or 0
    local changes = "No matching snapshot • conversation only"
    if turn.snapshot_paths then
      changes = count(files, "file") .. " changed through the last snapshot"
    end
    line("Files", changes)
    if turn.snapshot_paths and #turn.snapshot_paths > 0 then
      local paths = {}
      for _, path in ipairs(turn.snapshot_paths) do
        paths[#paths + 1] = visible(path)
      end
      if files > #paths then paths[#paths + 1] = "+" .. (files - #paths) .. " more" end
      line("", table.concat(paths, "  ·  "), "ui.accent")
    end
  else
    boxes[#boxes + 1] = text.rule(width, { text = "Session " .. visible(session.id):sub(1, 8) })
    if session.forked_from then
      line("From", node.parent and node.parent.text or ("Unavailable parent " .. visible(session.forked_from):sub(1, 8)))
    end
    if session.preview and session.preview ~= "" then
      line("Reply", visible(session.preview))
    end
    if session.checkout then
      local start = session.checkout
      line("Started", visible(start.branch or "detached") .. "  " .. visible(start.revision):sub(1, 10))
    end
    line("Folder", text.ellipsize(visible(session.working_dir), math.max(1, width - 11), true))
    line("Enter", active and "Go to the latest prompt" or "Resume this session", "ui.accent")
  end
  local head = git and git.head
  local branch = head and (head.name or head.commit)
  local shared = "Forks share files"
  if branch and not git.stale then
    shared = shared .. "  ·  " .. visible(branch)
  else
    shared = shared .. " in this folder"
  end
  line("Checkout", shared, "ui.muted")
end

function M.open(session_id, dir)
  local tree = kit.Tree.new({ empty = "Loading sessions…", styles = { guide = "ui.muted" } })
  local sessions, turns, revision, failure
  local win
  local function refresh()
    if sessions then
      local first = not tree:node()
      tree:set_nodes(forest(sessions, session_id, dir, turns or {}))
      if first then tree:select(session_id) end
      -- Leave room for checkout and file details without stretching a
      -- short history across the whole terminal.
      win:update({ max_height = math.max(14, #sessions + #(turns or {}) + 10) })
    end
    win:redraw()
  end

  local function fork(ctx)
    local node = tree:node()
    if not node or ctx.session_id ~= session_id then return nil end
    local turn = node.value.turn
    if (turn and turn.index == 1) or (not turn and not node.value.session.message_count) then
      rb.ui.notify({ text = "No earlier prompt to copy. Use /new for a fresh session.", level = "warn" })
      return nil
    end
    local source = node.value.session.id
    win:unmount()
    return ctx.ipc.request("ForkSession", {
      session_id = source,
      message_id = turn and turn.message_id or nil,
      expected_revision = source == session_id and revision or nil,
    })
  end

  local function enter(ctx)
    local node = tree:node()
    if not node then return nil end
    if node.value.turn then
      return fork(ctx)
    elseif node.id ~= session_id then
      win:unmount()
      rb.ui.session.resume(node.value.session.id)
    elseif turns and #turns > 0 then
      tree:toggle(session_id, true)
      tree:select("turn:" .. turns[#turns].message_id)
      win:redraw()
    else
      rb.ui.notify({ text = turns and "No prompts in this session yet." or "Loading prompts…" })
    end
  end

  local function rewind(ctx)
    local node = tree:node()
    if not node or ctx.session_id ~= session_id then return nil end
    if not node.value.turn then
      rb.ui.notify({ text = "Select a numbered prompt in the current session first." })
      return nil
    end
    win:unmount()
    require("rb.ui.turns").confirm_rewind(node.value.turn, revision, session_id)
  end

  win = kit.Win.new({
    name = "session_tree",
    style = "float",
    width = "90%",
    max_width = 104,
    max_height = 14,
    title = "Session tree",
    redraw = "manual",
    child = tree,
    keys = {
      ["<CR>"] = { enter, desc = "open" },
      f = { fork, desc = "fork" },
      r = { rewind, desc = "rewind" },
      gg = "first", G = "last",
    },
    ---@param ctx { area: { width: integer }?, state: table }
    render = function(_, ctx)
      local width = ctx.area and ctx.area.width or 80
      local boxes = { { child = tree, size = { grow = 1 } } }
      local node = tree:node()
      if node then
        detail(boxes, node, width, node.id == session_id, ctx.state.status and ctx.state.status.git)
      end
      if failure then
        boxes[#boxes + 1] = text.line({ { text = text.ellipsize(failure, width), style = "ui.warn" } })
      end
      return kit.layout.col(boxes)
    end,
  }):mount()

  local listener = rb.ui.on("server.event", function(ctx)
    local event = ctx.payload or {}
    if ctx.type == "SessionList" and not sessions then
      sessions = event.sessions or {}
    elseif ctx.type == "TurnList" and event.session_id == session_id and not turns then
      turns, revision = event.turns or {}, event.revision
    else
      return
    end
    refresh()
  end, { types = { "SessionList", "TurnList" } })
  win:on("close", function() listener:remove() end)
  local function failed(message)
    if win:is_mounted() then
      failure = visible(message)
      win:redraw()
    end
  end
  rb.ui.ipc.send("ListSessions", { directory = dir }, { claim_error = failed })
  rb.ui.ipc.send("ListTurns", { session_id = session_id }, { claim_error = failed })
end

return M
