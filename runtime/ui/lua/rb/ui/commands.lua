-- Slash commands / command palette.
--
-- `during_turn` says what typing the command while a turn runs does. "run"
-- runs it at once: it opens local UI, answers from what the client has, or
-- asks the daemon for something it applies without the turn's slot or at the
-- next turn (a setting, a read, a reload that waits for the turn on its own).
-- "queue", the default, waits for the turn to end and shows a queued card:
-- the command needs the session's record, which a turn holds. A function
-- gets `{ args, input }` and answers "run" or "queue". Every command here
-- says which it is, so the rule never rests on the default.

-- The answers of these commands share one look: `{ kind = "notice", ... }`
-- with title, status (ok, warn, err, info), lines, table (rows of key, desc,
-- current) and sections. A change that only the UI shows, such as a theme,
-- is a toast instead. See rb.ui.renderers.command.
-- A toast stays short: the msg layer holds it as long as its length asks.
local function toast(text, level)
  rb.ui.notify({ text = text, level = level })
end

-- A toast with something to read or copy later: `detail` stays in the
-- message history (`/messages`), and the toast points there.
local function toast_with_detail(text, detail)
  rb.ui.msg.notify({ text = text, detail = detail })
end

-- Items for a picker over `ids`, the one in use marked and chosen at open.
local function id_items(ids, active, describe)
  local items, selected = {}, nil
  for i, id in ipairs(ids) do
    items[i] = {
      label = id,
      detail = id == active and "in use" or (describe and describe(id) or nil),
      value = id,
    }
    if id == active then selected = i end
  end
  return items, selected
end

-- A compact picker at the top edge for a choice that shows on the screen
-- while it is made: the highlight applies `preview(id)`, Enter keeps it,
-- cancelling puts `restore` back.
local function preview_picker(title, ids, active, preview, restore, chosen)
  local items, selected = id_items(ids, active)
  rb.ui.kit.pick.open({
    preset = "select",
    title = title,
    items = items,
    selected = selected,
    on_highlight = function(item) preview(item.value) end,
    on_cancel = function() restore(active) end,
    on_select = function(item) return chosen(item.value) end,
  })
end

local function unknown_choice(what, name, ids, command)
  local rows = {}
  for i, id in ipairs(ids) do rows[i] = { key = id } end
  return {
    kind = "notice",
    command = command,
    status = "err",
    title = "No " .. what .. " named " .. name,
    table = rows,
  }
end

rb.ui.command.register("help", {
  group       = "Tools",
  description = "Show help overlay",
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = {},
  run = function(ctx)
    require("rb.ui.palette").help(ctx)
  end,
})

rb.ui.command.register("model", {
  -- It changes the attached session: refused in a child's view.
  session     = true,
  group       = "Model & mode",
  -- No arg opens the picker over ALL registered providers, each entry
  -- provider-qualified (e.g. `zai/glm-5`). A bare `<model>` switches within
  -- the active provider; a qualified `<provider>/<model>` switches provider
  -- and model together.
  description = "Show or switch the model (spans all providers)",
  palette     = true,
  -- The daemon applies a switch from the next turn on: the turn that runs
  -- keeps the provider it started with.
  during_turn = "run",
  slash       = true,
  aliases     = { "models" },
  -- The name arg completes inline as `provider/model` from the daemon's
  -- list, the session's own model marked. Enter on a bare `/model` (or
  -- `/model ` with nothing typed) still runs the command and opens the
  -- picker: the popup takes Enter only for an argument being typed.
  args        = { { name = "name", required = false, complete = "models" } },
  run = function(ctx)
    local model_name = ctx.args[1]
    if model_name and model_name ~= "" then
      return ctx.ipc.request("SetModel", {
        session_id = ctx.session_id,
        model      = model_name,
      })
    else
      -- No arg: open the model picker through the surface machinery (a
      -- replacement of `picker.model` takes it over; the built-in is a
      -- type-to-filter over provider-qualified models).
      rb.ui.pickers.open("model")
    end
  end,
})

local model_choices = require("rb.ui.model_choices")
local EFFORT_LEVELS = model_choices.levels

rb.ui.command.register("effort", {
  -- It changes the attached session: refused in a child's view.
  session     = true,
  group       = "Model & mode",
  -- The daemon applies the change from the next turn: a turn keeps one
  -- reasoning setting from start to end. The status line shows the value
  -- next to the model.
  description = "Pick the reasoning effort (off, low, medium, high, xhigh, max)",
  palette     = true,
  slash       = true,
  aliases     = { "reasoning", "think" },
  during_turn = "run",
  args        = {
    { name = "level", required = false, complete = EFFORT_LEVELS },
  },
  run = function(ctx)
    local level = string.lower(ctx.args[1] or "")
    if level == "" then
      local current = ctx.state.model and ctx.state.model.reasoning_effort
      model_choices.effort("Reasoning effort", current, function(effort, pick)
        return pick.ipc.request("SetReasoningEffort", {
          session_id = pick.session_id,
          effort     = effort,
        })
      end)
      return nil
    end
    local known = false
    for _, name in ipairs(EFFORT_LEVELS) do known = known or name == level end
    if not known then
      return unknown_choice("effort level", level, EFFORT_LEVELS, "/effort " .. level)
    end
    return ctx.ipc.request("SetReasoningEffort", {
      session_id = ctx.session_id,
      effort     = level,
    })
  end,
})

local next_usage_request = 0
local function usage_request_id()
  next_usage_request = next_usage_request + 1
  return tostring(next_usage_request)
end

-- Account limits are provider-wide; session token totals are in /status.
-- The view is rb.ui.usage: replace it from an init.lua UI callback.
rb.ui.command.register("usage", {
  group       = "Model & mode",
  description = "Show account-wide provider limits",
  palette = true, slash = true, during_turn = "run", args = {},
  run = function(ctx)
    require("rb.ui.usage").open()
    return ctx.ipc.request("ListProviderUsage", { session_id = ctx.session_id, request_id = usage_request_id() })
  end,
})

rb.ui.command.register("providers", {
  group       = "Model & mode",
  -- Registration/auth surface only. Switching the active provider/model
  -- lives on /model (issue #88) — selecting a registered provider here
  -- shows its status, it does not switch the session.
  description = "Register or log in to providers (use /model to switch)",
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = {},
  run = function(ctx)
    rb.ui.pickers.open("provider")
  end,
})

rb.ui.command.register("mode", {
  -- It changes the attached session: refused in a child's view.
  session     = true,
  group       = "Model & mode",
  description = "Show or switch the permission mode",
  palette     = true,
  -- Mode changes control the active turn; never queue them as chat input.
  during_turn = "run",
  slash       = true,
  aliases     = { "modes" },
  args        = { { name = "name", required = false, complete = "modes" } },
  run = function(ctx)
    -- ctx.args is a positional array from parse_slash; use index 1.
    if ctx.modes then
      local items = {}
      for _, mode in ipairs(ctx.modes) do
        items[#items + 1] = {
          label = mode.label ~= "" and mode.label or mode.name,
          detail = (mode.name == ctx.current and "Current mode" or nil),
          value = mode.name,
        }
        if mode.description then
          items[#items].detail = (mode.name == ctx.current and "Current mode · " or "") .. mode.description
        end
        if ctx.restriction then
          items[#items].detail = ctx.restriction .. " · " .. (items[#items].detail or "")
        end
      end
      local selected
      for i, mode in ipairs(ctx.modes) do
        if mode.name == ctx.current then selected = i end
      end
      rb.ui.picker.open({
        title = ctx.title or "Permission mode",
        items = items,
        selected = selected,
        on_select = function(item)
          return ctx.ipc.request("SetPermissionMode", {
            session_id = ctx.session_id,
            mode = item.value,
          })
        end,
      })
      return
    end
    local mode_name = ctx.args[1]
    if mode_name and mode_name ~= "" then
      return ctx.ipc.request("SetPermissionMode", {
        session_id = ctx.session_id,
        mode       = mode_name,
      })
    else
      return ctx.ipc.request("ListPermissionModes", { session_id = ctx.session_id })
    end
  end,
})

rb.ui.command.register("permissions", {
  group       = "Model & mode",
  -- Every rule in effect, with its source and whether another rule makes it
  -- redundant. Pick one to print its Lua line or to prune a card answer.
  description = "Rules in effect and where each came from; prune an answer or print its Lua",
  palette     = true,
  during_turn = "run",
  slash       = true,
  aliases     = { "allows" },
  args        = {},
  run = function(ctx)
    require("rb.ui.permissions").open()
    return nil
  end,
})

rb.ui.command.register("add-dir", {
  -- It changes the attached session: refused in a child's view.
  session     = true,
  group       = "Session",
  -- The file tools work in the working directory and the directories added
  -- here. With no path this lists them. A path may be absolute, relative to
  -- the working directory, or start with ~/.
  description = "Add a directory to the workspace, or list the workspace",
  palette     = true,
  slash       = true,
  -- The daemon reads and writes the session's record, which a turn holds for
  -- its whole length: the answer would wait for the turn either way.
  during_turn = "queue",
  aliases     = { "dirs" },
  args        = { { name = "path", required = false } },
  run = function(ctx)
    local path = ctx.args[1] or ""
    if path ~= "" then
      return ctx.ipc.request("AddDir", {
        session_id = ctx.session_id,
        path       = path,
      })
    end
    return ctx.ipc.request("ListDirs", { session_id = ctx.session_id })
  end,
})

rb.ui.command.register("reload", {
  group       = "Config & health",
  -- The daemon builds the session's runtime again and answers with a notice
  -- naming the files it read. Problems it found follow as their own notices.
  description = "Reload config, plugins and permissions from init.lua",
  palette     = true,
  slash       = true,
  -- The daemon reloads the daemon's scripts at once, and a session in a turn
  -- reloads when the turn ends, with a notice that says so.
  during_turn = "run",
  args        = {},
  run = function(ctx)
    return ctx.ipc.request("ReloadPermissions", { session_id = ctx.session_id })
  end,
})

rb.ui.command.register("config", {
  group       = "Config & health",
  -- Opens the file in place in $VISUAL / $EDITOR: the terminal goes to the
  -- editor and this client repaints when it exits. The file is never
  -- written by this program, and nothing reloads on its own.
  description = "Open the user's init.lua in $EDITOR",
  palette     = true,
  slash       = true,
  during_turn = "run",
  args        = {},
  run = function()
    local path = rb.ui.config_dir() .. "/init.lua"
    if not rb.ui.edit_file(path) then
      return {
        kind   = "notice",
        status = "warn",
        title  = "No init.lua at " .. path,
        lines  = { "Create it there to configure rustbucket; nothing is written for you." },
      }
    end
  end,
})

rb.ui.command.register("plugins", {
  group = "Config & health",
  description = "Inspect plugins, enable or disable them and edit options",
  palette = true, slash = true, during_turn = "queue", args = {},
  run = function(ctx) require("rb.ui.settings").open(ctx.session_id, "plugins") end,
})

rb.ui.command.register("settings", {
  group       = "Config & health",
  -- A window of the values the UI saves in settings.json, each with where it
  -- comes from. A change is saved at once and wins over init.lua; `x` brings
  -- what init.lua says back. Nothing writes init.lua.
  description = "Change the default mode, auto review, theme and plugins",
  palette     = true,
  slash       = true,
  during_turn = "run",
  args        = {},
  run = function(ctx)
    require("rb.ui.settings").open(ctx.session_id)
  end,
})

rb.ui.command.register("trust", {
  group       = "Config & health",
  description = "Trust this workspace's project code as it is now and load it",
  palette     = true,
  slash       = true,
  -- The question is local, and queued it would open after the turn and take
  -- the keys typed meanwhile. The daemon records the trust at once and the
  -- session loads the project code when its turn ends.
  during_turn = "run",
  args        = {},
  run = function(ctx)
    local dir = ctx.state and ctx.state.working_dir
    -- Only y trusts: Enter starts on no choice, so a habitual Enter is safe.
    rb.ui.confirm({
      title = "Trust this workspace",
      width = 76,
      message = {
        { text = "Trust the project code in " .. tostring(dir or "this workspace") .. " as it is now?", style = "ui.warn" },
        "That is its .rustbucket/init.lua and Lua files, plugins, MCP servers, command hooks and prompt files.",
        "They run with your permissions. Files that change later need trust again.",
      },
      choices = { "&Yes, trust and reload", "&No" },
      default = false,
    }, function(choice, pick)
      if choice == 1 then
        return pick.ipc.request("TrustProject", { session_id = pick.session_id })
      end
    end)
    return nil
  end,
})

-- Owner-only commands. The host runs them in Rust for the line the owner
-- typed, so no Lua (a plugin's included) can grant self-dev rights or stop a
-- swap. These entries give them their help, palette rows and completion.
rb.ui.command.register("selfdev", {
  -- It changes the attached session: refused in a child's view.
  session     = true,
  group       = "Session",
  description = "Give or take this session's self-dev rights (selfdev_reload)",
  palette     = true,
  slash       = true,
  during_turn = "run",
  args        = { { name = "state", required = false, complete = { "on", "off" } } },
  run = function()
    rb.ui.notify({ text = "type /selfdev on|off in the input box", level = "info" })
  end,
})

rb.ui.command.register("monitor", {
  -- It changes the attached session: refused in a child's view.
  session     = true,
  group       = "Session",
  description = "Cancel an armed monitor of this session by its id (a swap's wait list shows it)",
  palette     = false,
  slash       = true,
  during_turn = "run",
  args        = {
    { name = "action", required = true, complete = { "cancel" } },
    { name = "id", required = true },
  },
  run = function()
    rb.ui.notify({ text = "type /monitor cancel <id> in the input box", level = "info" })
  end,
})

rb.ui.command.register("swap", {
  group       = "Session",
  description = "Stop waiting for the daemon swap that drains now",
  palette     = true,
  slash       = true,
  during_turn = "run",
  args        = { { name = "action", required = true, complete = { "cancel" } } },
  run = function()
    rb.ui.notify({ text = "type /swap cancel in the input box", level = "info" })
  end,
})

rb.ui.command.register("agents", {
  -- The children of this session in a window: enter opens one, `s` steers a
  -- running one, `x` cancels one, `m` changes its permission mode. `/agents
  -- types` lists the definitions.
  description = "The session's agents: open, steer, cancel, mode; `types` lists the definitions",
  group       = "Agents",
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = { { name = "what", required = false, complete = { "types" } } },
  run = function(ctx)
    local what = ctx.args[1]
    if what == "types" then
      return ctx.ipc.request("ListAgents", { session_id = ctx.session_id })
    elseif what and what ~= "" then
      return {
        kind   = "notice",
        status = "err",
        title  = "usage: /agents [types]",
      }
    end
    require("rb.ui.agents_view").open()
    return nil
  end,
})

rb.ui.action.register("agents.control", function(ctx)
  return require("rb.ui.agents_view").control(ctx)
end, { description = "Pick a running agent and change its live permission mode" })

rb.ui.command.register("prompt", {
  group       = "Tools",
  -- The system prompt's sections with their owners, bands and sizes, and
  -- what changed since the last session. With an agent name, the prompt a
  -- child of that agent gets.
  description = "Show the system prompt's sections, or an agent's",
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = { { name = "agent", required = false } },
  run = function(ctx)
    local agent = ctx.args[1]
    if agent == "" then
      agent = nil
    end
    return ctx.ipc.request("GetPrompt", {
      session_id = ctx.session_id,
      agent      = agent,
    })
  end,
})

rb.ui.command.register("theme", {
  group       = "View",
  -- The choice is saved in settings.json (never in the user's Lua), which
  -- wins over init.lua, so it lasts past this client.
  description = "Pick a theme (live preview) or switch to a named theme",
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = { { name = "name", required = false, complete = "themes" } },
  run = function(ctx)
    local name = ctx.args[1]
    local ids = rb.ui.theme.list()
    -- The choice is saved in settings.json, which wins over init.lua, so
    -- it lasts past this client.
    local function switched(id)
      if not ctx.session_id then
        toast_with_detail(
          string.format("Theme set to %s for this client", id),
          "No session is open to save it with: it lasts until the client exits."
        )
        return
      end
      -- The answer says whether it was saved: a settings.json that does
      -- not parse is left for the user to fix, and the theme holds for
      -- this client only.
      local handle
      handle = rb.ui.on("server.event", function(event)
        local answer = event.payload or {}
        if event.type ~= "Settings" or answer.session_id ~= ctx.session_id then
          return
        end
        handle:remove()
        if answer.error then
          rb.ui.notify({ text = "Theme not saved: " .. tostring(answer.error), level = "error" })
        end
      end, { types = { "Settings" } })
      rb.ui.ipc.send("SetSettings", {
        session_id = ctx.session_id,
        changes = { { path = "themes.default", value = id } },
        paths = { "themes.default" },
      })
      toast_with_detail(
        string.format("Theme set to %s", id),
        "See /settings for the theme saved in settings.json."
      )
    end
    if name and name ~= "" then
      if pcall(rb.ui.theme.set_theme, name) then
        switched(name)
        return nil
      end
      return unknown_choice("theme", name, ids, "/theme " .. name)
    end
    preview_picker("Theme", ids, rb.ui.theme.active(),
      function(id) pcall(rb.ui.theme.set_theme, id) end,
      function(id) pcall(rb.ui.theme.set_theme, id) end,
      function(id) switched(id) end)
    return nil
  end,
})

-- `/highlight <name>` as a notice: the layer that wins, the names the
-- resolution walks and the resolved spec.
local function highlight_notice(name)
  local info = rb.ui.hl.inspect(name)
  if info.layer == "none" then
    return {
      kind    = "notice",
      command = "/highlight " .. name,
      status  = "err",
      title   = "No highlight group named " .. name,
      lines   = { "Browse what every layer defines with /highlight." },
    }
  end
  local lines = {}
  if #info.link_chain > 1 then
    lines[#lines + 1] = "link: " .. table.concat(info.link_chain, " -> ")
  end
  local rows = {}
  for _, key in ipairs({
    "fg", "bg", "sp", "bold", "italic", "underline", "undercurl",
    "strikethrough", "reverse", "dim",
  }) do
    local value = info.resolved[key]
    if value ~= nil then
      rows[#rows + 1] = { key = key, desc = tostring(value) }
    end
  end
  if #rows == 0 then
    lines[#lines + 1] = "No attributes: the group draws as the plain style."
  end
  return {
    kind    = "notice",
    command = "/highlight " .. name,
    status  = "info",
    title   = string.format("%s — %s layer", name, info.layer),
    lines   = lines,
    table   = rows,
  }
end

-- The highlight groups at a glance: a picker whose rows draw as the groups
-- themselves do, with the layer that wins and the link target beside.
rb.ui.command.register("highlight", {
  group       = "View",
  description = "Browse the highlight groups, or inspect one by name",
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = { { name = "name", required = false, complete = "highlights" } },
  run = function(ctx)
    local name = ctx.args[1]
    if name and name ~= "" then
      return highlight_notice(name)
    end
    local items = {}
    for i, group in ipairs(rb.ui.hl.list()) do
      local entry = rb.ui.hl.get(group, { link = true })
      local detail = rb.ui.hl.inspect(group).layer
      if type(entry) == "table" and entry.link then
        detail = detail .. " -> " .. entry.link
      end
      items[i] = { label = group, detail = detail, value = group, style = group }
    end
    rb.ui.kit.pick.open({
      title = "Highlight groups",
      items = items,
      on_select = function(item)
        return { kind = "ui_action", action = "/highlight " .. item.value }
      end,
    })
    return nil
  end,
})

-- The session at a glance: model, folder, context, cost, limits, daemon.
rb.ui.command.register("status", {
  group       = "Config & health",
  description = "Show the session at a glance: model, context, cost, limits and the daemon",
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = {},
  run = function()
    require("rb.ui.status").open()
  end,
})

-- Window occupancy and a chart of the last request's estimated inputs.
-- The view is rb.ui.context: replace it from an
-- init.lua UI callback.
rb.ui.command.register("context", {
  group       = "Config & health",
  description = "Chart model context usage, capacity and estimated request inputs",
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = {},
  run = function()
    require("rb.ui.context").open()
  end,
})

-- What the session has spent, by turn and by model. The view is rb.ui.cost:
-- replace it from an init.lua UI callback.
rb.ui.command.register("cost", {
  group       = "Config & health",
  description = "Show spend by turn and model",
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = {},
  run = function(ctx)
    require("rb.ui.cost").open()
    return ctx.ipc.request("CostReport", { session_id = ctx.session_id })
  end,
})

-- Every key somebody claimed, by mode, with the holder and who lost it, in a
-- window that filters as you type. A bound key shows the action; a key a
-- file left empty shows `(unset)`. rb.ui.keys_view.notice gives the listing
-- as a notice instead.
rb.ui.command.register("keys", {
  group       = "Config & health",
  description = "List key bindings with their owner and the claimants they shadow",
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = { { name = "mode", required = false } },
  run = function(ctx)
    local view = require("rb.ui.keys_view")
    local wanted = ctx.args[1]
    if wanted == "" then wanted = nil end
    local _, modes = view.rows(wanted)
    if #modes == 0 then
      return view.notice(wanted)
    end
    view.open(wanted)
    return nil
  end,
})

-- The message history of the UI itself (rb.ui.msg, runtime/doc/msg.md):
-- everything the UI wanted to say, newest first, a tab each for the errors
-- and the warnings with their counts. Enter reads a whole message, y copies
-- one, and `clear` empties the ring.
rb.ui.command.register("messages", {
  group       = "Config & health",
  description = "Show the messages the UI raised, or /messages clear to empty them",
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = {
    { name = "action", required = false, complete = { "clear" } },
  },
  run = function(ctx)
    if ctx.args[1] == "clear" then
      rb.ui.msg.clear()
      -- Kept out of the ring it just emptied.
      rb.ui.msg.notify({ text = "message history cleared", timeout_ms = 8000, history = false })
      return nil
    end
    require("rb.ui.messages_view").open()
    return nil
  end,
})

-- The last reply and its fenced code blocks, to the clipboard: a picker that
-- previews what it would copy (rb.ui.copy), or `/copy <n>` for the n-th block
-- at once.
rb.ui.command.register("copy", {
  group       = "Tools",
  description = "Copy the last reply, or one of its code blocks, to the clipboard",
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = { { name = "block", required = false } },
  run = function(ctx)
    return require("rb.ui.copy").run(ctx)
  end,
})

rb.ui.command.register("reconnect", {
  group       = "Config & health",
  description = "Reconnect to the daemon after it went away",
  offline_only = true,
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = {},
  run = function(ctx)
    return { kind = "ui_action", action = "reconnect" }
  end,
})

rb.ui.command.register("restart", {
  session     = true,
  group       = "Session",
  description = "Restart this client and return to the live session",
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = {},
  run = function(ctx)
    local permission = ctx.state and ctx.state.permission
    if not permission or permission.current_mode ~= "dangerous" then
      return { kind = "ui_action", action = "restart_client" }
    end
    rb.ui.confirm({
      title = "Restart this client",
      message = { { text = "Restart in dangerous mode?", style = "ui.warn" } },
      choices = { "&Yes, keep dangerous", "&No, use regular" },
      layout = "column",
      cancel = "Cancel",
      default = false,
    }, function(choice)
      if choice == 1 then
        return { kind = "ui_action", action = "restart_client.keep" }
      elseif choice == 2 then
        return { kind = "ui_action", action = "restart_client.regular" }
      end
    end)
  end,
})

rb.ui.command.register("restart-daemon", {
  group       = "Config & health",
  description = "Force a daemon restart (interrupts running turns for every client)",
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = {},
  run = function(ctx)
    -- This client knows its own session only: turns of other clients are the
    -- daemon's to count.
    ---@type (string|table)[]
    local lines = { { text = "Restart the daemon? A turn in progress ends for every client.", style = "ui.warn" } }
    lines[#lines + 1] = "For a graceful restart, run rustbucket server restart in a terminal."
    local state = ctx.state or {}
    local streaming = state.transcript and state.transcript.streaming
    if streaming and (streaming.waiting or streaming.tools_executing
      or (streaming.text or "") ~= "" or (streaming.thinking or "") ~= "") then
      lines[#lines + 1] = "This session has a turn running now."
    else
      lines[#lines + 1] = "This session has no turn running. Turns of other clients are not shown here."
    end
    local running = 0
    for _, run in pairs(state.runs and state.runs.by_id or {}) do
      if run.status == "running" then running = running + 1 end
    end
    if running > 0 then
      lines[#lines + 1] = string.format("%d agent run%s in this session will stop.", running, running == 1 and "" or "s")
    end
    rb.ui.confirm({
      title = "Restart the daemon",
      message = lines,
      choices = { "&Yes, restart", "&No, keep it" },
      default = false,
    }, function(choice)
      if choice == 1 then
        return { kind = "ui_action", action = "restart_daemon" }
      end
    end)
    return nil
  end,
})

rb.ui.command.register("layout", {
  group       = "View",
  description = "Pick a layout (live preview) or activate one by id",
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = { { name = "id", required = false, complete = "layouts" } },
  run = function(ctx)
    local ids = {}
    for _, layout in ipairs(rb.ui.layout.list()) do ids[#ids + 1] = layout.id end
    local function switched(id) toast("layout: " .. id) end
    local id = ctx.args[1]
    if id == nil or id == "" then
      local function apply(layout) pcall(rb.ui.layout.activate, layout) end
      preview_picker("Layout", ids, rb.ui.layout.active(), apply, apply, switched)
      return nil
    end
    if pcall(rb.ui.layout.activate, id) then
      switched(id)
      return nil
    end
    return unknown_choice("layout", id, ids, "/layout " .. id)
  end,
})

rb.ui.command.register("mouse", {
  group       = "View",
  -- Mouse capture makes the wheel scroll the transcript, at the price of
  -- needing Shift held to select text. Off, the terminal owns the mouse.
  -- `rb.opt.ui.mouse = { enabled = false }` in marked init.lua sets the default.
  description = "Toggle mouse capture (off: select text without Shift)",
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = { { name = "state", required = false, complete = { "on", "off" } } },
  run = function(ctx)
    -- No argument toggles. The runtime owns the terminal, so the switch
    -- itself stays a Rust action; the argument check is policy.
    local state = ctx.args[1] or "toggle"
    if state ~= "on" and state ~= "off" and state ~= "toggle" then
      return {
        kind   = "notice",
        status = "err",
        title  = "usage: /mouse [on|off]",
      }
    end
    return { kind = "ui_action", action = "mouse." .. state }
  end,
})

rb.ui.command.register("exit", {
  group       = "Session",
  description = "Quit rustbucket",
  aliases     = { "quit" },
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = {},
  run = function(ctx)
    return { kind = "ui_action", action = "quit" }
  end,
})

-- Commands of the daemon: `/compact`, each user-invocable skill, the prompts
-- of MCP servers and the commands plugins register. The daemon lists them
-- and the TUI registers a `/<name>` for each (register_daemon_commands in
-- the runtime), so the palette shows them with these. `/skills` lists the
-- skills.
rb.ui.command.register("skills", {
  group       = "Tools",
  description = "List available skills",
  palette     = true,
  slash       = true,
  -- A read of the roster; it takes no turn slot.
  during_turn = "run",
  args        = {},
  run = function(ctx)
    return ctx.ipc.request("ListCommands", { session_id = ctx.session_id })
  end,
})


rb.ui.command.register("sessions", {
  group       = "Session",
  description = "Resume a previous session",
  aliases     = { "resume" },
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = {},
  run = function(ctx)
    rb.ui.pickers.open("session")
  end,
})

rb.ui.command.register("rename", {
  -- It changes the attached session: refused in a child's view.
  session     = true,
  group       = "Session",
  description = "Name this session",
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = { { name = "title", required = true } },
  run = function(ctx)
    -- The title is the rest of the line as typed.
    return ctx.ipc.request("RenameSession", {
      session_id = ctx.session_id,
      title      = ctx.args[1],
    })
  end,
})

local function export_request(ctx, session_id, format, path)
  return ctx.ipc.request("ExportSession", {
    session_id = session_id,
    path       = path,
    format     = format,
  })
end

rb.ui.command.register("export", {
  -- It changes the attached session: refused in a child's view.
  session     = true,
  group       = "Session",
  -- With no path the daemon writes a file named after the session in an
  -- exports folder under the data directory, so a repository stays clean.
  -- A directory gets that file name inside it. `jsonl` first writes JSON
  -- lines for a program to read, `markdown` a document. A path that ends in
  -- .jsonl also means JSON lines. With nothing typed, a picker asks for the
  -- format.
  description = "Write this session as Markdown, or as JSON lines with `jsonl`",
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = { { name = "path", required = false, complete = { "markdown", "jsonl" } } },
  run = function(ctx)
    -- One argument: the rest of the line as typed. A leading format word
    -- is cut off it, and what is left is the path, spaces and all.
    local rest = ctx.args[1] or ""
    local first, tail = rest:match("^(%S+)%s*(.*)$")
    if rest == "" then
      rb.ui.picker.open({
        title = "Export format",
        items = {
          { label = "markdown", detail = "a document to read", value = "markdown" },
          { label = "jsonl", detail = "JSON lines for a program", value = "jsonl" },
        },
        presentation = { width = 50 },
        placement = "top",
        max_height = 10,
        on_select = function(item, pick)
          return export_request(pick, pick.session_id, item.value, nil)
        end,
      })
      return nil
    end
    local format, path = nil, rest
    if first == "jsonl" or first == "markdown" then
      format, path = first, tail
    end
    if path == "" then path = nil end
    if format == nil then
      format = (path and path:match("%.jsonl$")) and "jsonl" or "markdown"
    end
    return export_request(ctx, ctx.session_id, format, path)
  end,
})

rb.ui.command.register("new", {
  -- The old session is saved and can be resumed. It ends when no other
  -- client holds it, so the runtime refuses the switch while its turn runs
  -- and asks first while other work runs for it. The new one starts on the
  -- model in use now.
  group       = "Session",
  description = "Start a fresh session on the same model",
  aliases     = { "clear" },
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = {},
  run = function(ctx)
    return { kind = "ui_action", action = "open_new_session" }
  end,
})

rb.ui.command.register("search", {
  session     = true,
  group       = "Session",
  description = "Search saved conversations in this directory (--all, --tools)",
  during_turn = "run",
  palette     = true,
  slash       = true,
  args        = { { name = "text", required = false } },
  run = function(ctx)
    require("rb.ui.transcript_search").open(ctx.args[1] or "", ctx.state and ctx.state.working_dir)
  end,
})

rb.ui.command.register("tree", {
  session     = true,
  group       = "Session",
  description = "Browse session branches, fork or rewind at a prompt",
  during_turn = "run",
  palette     = true,
  slash       = true,
  args        = {},
  run = function(ctx)
    require("rb.ui.session_tree").open(ctx.session_id, ctx.state and ctx.state.working_dir)
  end,
})

rb.ui.command.register("rewind", {
  -- It changes the attached session: refused in a child's view.
  session     = true,
  group       = "Session",
  -- Cut the conversation back to before a turn of yours. The turn and all
  -- after it leave the transcript, the model, effort and mode go back to what
  -- the turns before it ran under, and your prompt returns to the input box.
  -- The picker marks how many workspace files changed after each turn, and
  -- the question says whether they go back too. Shell effects are not undone.
  description = "Browse history and rewind before a prompt, optionally restoring files",
  -- The daemon refuses the rewind itself while a turn
  -- runs and the notice says so. Queued, the picker would open after the
  -- turn and take the keys typed meanwhile.
  during_turn = "run",
  palette     = true,
  slash       = true,
  args        = {},
  run = function(ctx)
    return require("rb.ui.turns").request("rewind", ctx)
  end,
})

rb.ui.command.register("undo", {
  -- It changes the attached session: refused in a child's view.
  session     = true,
  group       = "Session",
  -- /rewind's cut, one prompt back and without the picker or the question:
  -- the newest turn of yours and all after it leave the transcript, the
  -- model, effort and mode go back, the prompt returns to the input box ready
  -- to edit and send again, and the workspace files of that turn come back
  -- with it. Shell effects are not undone.
  description = "Step back one prompt and restore its files",
  -- The daemon refuses the rewind itself while a turn runs and the notice
  -- says so, as for /rewind.
  during_turn = "run",
  palette     = true,
  slash       = true,
  args        = {},
  run = function(ctx)
    return require("rb.ui.turns").undo(ctx)
  end,
})

rb.ui.command.register("redo", {
  -- It changes the attached session: refused in a child's view.
  session     = true,
  group       = "Session",
  -- /undo's counterweight, for files only: the workspace goes back the way
  -- it was right before the last code restore (/undo, /rewind with files,
  -- or a redo of its own), hand edits made after the last turn included.
  -- The transcript is not touched, and shell effects are not undone.
  description = "Put the workspace files back as they were before the last restore",
  -- The daemon refuses it while a turn runs or another session works in the
  -- same workspace, and the notice says so.
  during_turn = "run",
  palette     = true,
  slash       = true,
  args        = {},
  run = function(ctx)
    return require("rb.ui.turns").redo(ctx)
  end,
})

rb.ui.command.register("fork", {
  -- It changes the attached session: refused in a child's view.
  session     = true,
  group       = "Session",
  -- Copy the conversation into a new session and open it. Pick a turn to copy
  -- only what came before it, or HEAD for all of it. The original is
  -- not changed.
  description = "Fork the conversation at a prompt or HEAD in the history tree",
  during_turn = "run",
  palette     = true,
  slash       = true,
  aliases     = { "branch" },
  args        = {},
  run = function(ctx)
    return require("rb.ui.turns").request("fork", ctx)
  end,
})

rb.ui.command.register("diagrams", {
  description = "Browse, copy and export diagrams in the loaded conversation",
  group = "Tools",
  palette = true,
  during_turn = "run",
  slash = true,
  args = {},
  run = function() return { kind = "ui_action", action = "diagrams" } end,
})
