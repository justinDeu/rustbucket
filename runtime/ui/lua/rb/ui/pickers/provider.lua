-- The provider picker built-in (`/providers`): every provider the daemon
-- reports, each row with its auth status, the session's provider marked.
-- Registering an env-key provider (a pasted key) and signing in to ChatGPT
-- run in the picker's own window, so no secret ever touches the query: the
-- key prompt is a masked input field, and the key leaves the client only
-- inside `RegisterProvider`. Enter on a registered entry switches nothing
-- (issue #88): it says so in the status line and points at `/model`.
--
-- The list is a `render = "nodes"` picker the window paints while nothing
-- else runs; a flow (a sign-in waiting for its URL, a key prompt) takes
-- the window instead, so the picker's query keys never race the flow's.
-- The window comes back to the list when the flow ends. The two URL keys
-- (`o` open, `c` copy) are registered actions, so a keymap in the
-- `win:providers` context can rebind or add to them.

local Pick = require("rb.ui.kit.pick")
local shared = require("rb.ui.pickers.shared")
local text = require("rb.ui.kit.text")
local styles = require("rb.ui.kit.styles")
local presets = require("rb.ui.kit.pick.presets")

-- The auth status words, as `rb.opt.ui.picker.text.auth` replaces them.
-- `%s` takes the env var or the register hint.
local AUTH_WORDS = {
  missing_env = "missing $%s",
  key_verified = "key verified",
  key_rejected = "key rejected by endpoint",
  verifying = "verifying…",
  key_unverified = "key set, unverified",
  env_set = "env %s set",
  no_stored_key = "no stored key",
  stored_verified = "stored key verified",
  stored_rejected = "stored key rejected by endpoint",
  stored_present = "stored key present",
  signin_stale = "sign-in stale → enter to log in again",
  signed_in = "signed in → enter to log in again",
  not_signed_in = "not signed in → enter to log in",
  not_registered = "not registered → add %s",
  no_auth = "no auth",
}

-- One auth status as the `auth` column draws it: its word and its group,
-- one of `ui.picker.auth.{ok,warn,err,dim}`. `verifying` is the pass the
-- daemon runs while the picker is open, which turns an unverified key into
-- "verifying…" until `ProviderVerificationDone`.
local function auth_view(auth, verifying, words)
  words = words or {}
  local function say(level, key, ...)
    local pattern = words[key] or AUTH_WORDS[key]
    local word
    if select("#", ...) > 0 then
      word = pattern:format(...)
    else
      word = pattern
    end
    return word, "ui.picker.auth." .. level
  end
  local kind = type(auth) == "table" and auth.kind or nil
  if kind == "env_key" then
    if not auth.present then
      return say("err", "missing_env", auth.var)
    end
    local check = auth.check
    if check == "verified" then
      return say("ok", "key_verified")
    elseif check == "rejected" then
      return say("err", "key_rejected")
    elseif check == "unverified" and verifying then
      return say("warn", "verifying")
    elseif check == "unverified" then
      return say("warn", "key_unverified")
    end
    return say("ok", "env_set", auth.var)
  elseif kind == "stored_key" then
    if not auth.present then
      return say("err", "no_stored_key")
    elseif auth.check == "verified" then
      return say("ok", "stored_verified")
    elseif auth.check == "rejected" then
      return say("err", "stored_rejected")
    elseif auth.check == "unverified" and verifying then
      return say("warn", "verifying")
    end
    return say("ok", "stored_present")
  elseif kind == "oauth" then
    if auth.logged_in then
      if auth.stale then
        return say("warn", "signin_stale")
      end
      return say("ok", "signed_in")
    end
    return say("warn", "not_signed_in")
  elseif kind == "not_registered" then
    return say("dim", "not_registered", auth.register_hint or "")
  end
  return say("dim", "no_auth")
end

-- The rows of a provider list. Per-item data lives in the item's `value`,
-- so a `picker.row` hook reads `vm.value.name` and its kin; the columns
-- come from the column names the option names, in that order, and a name
-- the builder does not know draws an empty cell.
local function build_items(state)
  local items, at_current = {}, 1
  local mark = state.glyphs.current or "●"
  for i, info in ipairs(state.providers) do
    info = info or {}
    local auth = info.auth or {}
    local kind = auth.kind
    local is_current = state.current ~= nil and state.current == info.name
    local auth_kind = "none"
    if kind == "env_key" or kind == "stored_key" then
      auth_kind = "key"
    elseif kind == "oauth" then
      auth_kind = "oauth"
    end
    local value = {
      id = info.name,
      name = info.name,
      kind = info.kind,
      registered = kind ~= nil and kind ~= "not_registered",
      auth = auth_kind,
      auth_status = auth,
      logged_in = kind == "oauth" and auth.logged_in == true,
      current = is_current,
      env_var = info.register_env_var,
      -- No IPC carries a provider's model count: the `models` column stays
      -- empty (and `drop_empty_columns` leaves it out) until one does.
    }
    local status_word, status_style = auth_view(auth, state.verifying, state.words)
    local cells = {}
    for _, cname in ipairs(state.columns) do
      local cell, style
      if cname == "name" then
        cell = info.name or ""
        if is_current then
          cell = mark .. " " .. cell
        end
      elseif cname == "kind" then
        cell, style = info.kind or "", "ui.picker.dim"
      elseif cname == "auth" then
        cell, style = status_word, status_style
      end
      cells[#cells + 1] = { text = cell or "", style = style }
    end
    if is_current then
      at_current = i
    end
    items[#items + 1] = {
      label = info.name or "",
      detail = info.description ~= nil and info.description ~= "" and info.description or nil,
      style = is_current and "ui.picker.current" or nil,
      value = value,
      columns = cells,
    }
  end
  return items, at_current
end

local function rebuild(state)
  local items, at_current = build_items(state)
  shared.drop_empty_columns(items, #state.columns)
  return items, at_current
end

local function index_of(state, name)
  for i, item in ipairs(state.items or {}) do
    if item.value and item.value.name == name then
      return i
    end
  end
  return 1
end

-- The window: a Pick whose list shares the window with a status line, and
-- whose flows (a sign-in URL, a key prompt) take it over.
local ProviderPick = Pick:extend("ProviderPick")

-- The key-hint footer of one state.
local function footer_line(state)
  if state.hints == false then
    return nil
  end
  local line = text.line()
  if state.flow == "key" then
    line:append("enter", "ui.key"):append(" store  ", "ui.key.desc")
    if state.key_env then
      line:append("blank", "ui.key"):append(" use $" .. state.key_env .. "  ", "ui.key.desc")
    end
    line:append("esc", "ui.key"):append(" cancel", "ui.key.desc")
  elseif state.flow == "login" then
    line:append("o", "ui.key"):append(" open browser  ", "ui.key.desc")
    line:append("c", "ui.key"):append(" copy full URL  ", "ui.key.desc")
    line:append("↑↓", "ui.key"):append(" scroll  ", "ui.key.desc")
    line:append("esc", "ui.key"):append(" close", "ui.key.desc")
  else
    line:append("enter", "ui.key"):append(" register or log in again  ", "ui.key.desc")
    line:append("↑↓", "ui.key"):append(" move  ", "ui.key.desc")
    line:append("esc", "ui.key"):append(" cancel", "ui.key.desc")
  end
  return line
end

local function stop_listening(state)
  if state.handle then
    state.handle:remove()
    state.handle = nil
  end
end

local function open_list(state, selected)
  local items, at_current = rebuild(state)
  state.items = items
  state.listed = true
  local win = state.win
  if win == nil then
    return
  end
  win.picker_id = rb.ui.picker.open({
    id = "provider",
    title = state.title,
    items = items,
    selected = selected or at_current,
    -- A pasted key must never land in the query line.
    paste = false,
    render = "nodes",
    on_select = function(item)
      state.listed = false
      return win:chose(item)
    end,
    on_cancel = function()
      state.listed = false
      win:close()
    end,
  })
  win:redraw()
end

-- The wrapped URL as rows, drawn not launched: the bidi controls show as
-- their code points, and copy and open always take the raw string.
local function url_rows(state, width)
  if not state.login_url then
    return {}
  end
  return text.wrap(rb.ui.visible(state.login_url), math.max(1, width), { mode = "char" })
end

function ProviderPick:init(opts)
  opts = opts or {}
  local state = opts.state
  self.state = state
  self.preview_on = false
  self.preview_at = "right"
  self.toggle_key = "<C-t>"
  local spec = {
    name = "providers",
    title = state.title,
    footer = footer_line(state),
    default_keys = false,
    keys = {
      ["<Esc>"] = { function()
        self:escape()
      end, desc = "cancel" },
      q = "close",
      o = { "provider_url.open", desc = "open browser" },
      c = { "provider_url.copy", desc = "copy full URL" },
      ["<Up>"] = { function()
        self:scroll_url(-1)
      end, desc = "scroll" },
      ["<Down>"] = { function()
        self:scroll_url(1)
      end, desc = "scroll" },
    },
    zindex = styles.zindex(),
    redraw = "manual",
    render = function()
      return self:_nodes()
    end,
    on_input = function(_ctx, ev)
      return self:input_event(ev)
    end,
    on_close = function()
      state.win = nil
      state.listed = false
      -- A login goes on without the window; its result arrives as an
      -- event, and with no window to draw it, as a notice.
      if not state.logging_in then
        state.done = true
        stop_listening(state)
      end
    end,
  }
  for key, value in pairs(presets.resolve(shared.opt("provider", "preset"))) do
    if key ~= "preview" then
      spec[key] = value
    end
  end
  ProviderPick.super.super.init(self, spec)
end

function ProviderPick:_nodes()
  local state = self.state
  local area = self.ctx and self.ctx.area or {}
  local width = area.width or 60
  local height = area.height or 20
  if state.flow == "key" then
    return {
      kind = "input",
      id = "key",
      secret = true,
      focus = true,
      prompt = "API key for " .. rb.ui.visible(state.key_name or "") .. ": ",
      style = "ui.picker.query",
      prompt_style = "ui.picker.prompt",
    }
  end
  if state.flow == "login" then
    local rows = url_rows(state, width)
    local room = math.max(1, height - 1)
    local max_scroll = math.max(0, #rows - room)
    if state.url_scroll > max_scroll then
      state.url_scroll = max_scroll
    end
    local shown = {}
    for i = state.url_scroll + 1, math.min(#rows, state.url_scroll + room) do
      shown[#shown + 1] = rows[i]:text()
    end
    return {
      kind = "vstack",
      gap = 0,
      constraints = { "fixed:1", "grow:1" },
      children = {
        {
          kind = "text",
          text = state.status or "",
          style = state.err and "ui.picker.auth.err" or "ui.picker.auth.warn",
        },
        {
          kind = "text",
          text = table.concat(shown, "\n"),
          style = "ui.picker.match",
        },
      },
    }
  end
  local children = {
    { kind = "picker_query", picker = self.picker_id },
    { kind = "picker_list", picker = self.picker_id },
  }
  local constraints = { "fixed:1", "grow:1" }
  if state.status then
    children[#children + 1] = {
      kind = "text",
      text = state.status,
      style = state.err and "ui.picker.auth.err" or "ui.picker.auth.warn",
    }
    constraints[#constraints + 1] = "fixed:1"
  end
  return { kind = "vstack", gap = 1, constraints = constraints, children = children }
end

local function retune(state)
  local win = state.win
  if win == nil then
    return
  end
  win:update({ footer = footer_line(state) })
  win:redraw()
end

-- Open the list again after a flow or a status, on the entry that was
-- chosen, with an empty query: typed keystrokes are never carried over.
local function back_to_list(state)
  state.flow = nil
  open_list(state, index_of(state, state.last_name))
  retune(state)
end

-- What Enter chose. The picker is closed before this runs; the window
-- stays, and every path either takes it over (a flow) or brings the list
-- back with something to say.
function ProviderPick:chose(item)
  local state = self.state
  local value = item.value or {}
  state.last_name = value.name
  if not state.session_id then
    -- Nothing to register or sign in to without a session. The old picker
    -- ignored Enter; the list comes back exactly as it was.
    state.status = nil
    -- The picker's id is still parked while this callback runs: the list
    -- reopens once it returns.
    rb.ui.schedule(function()
      back_to_list(state)
    end)
    return nil
  end
  local kind = value.auth_status and value.auth_status.kind
  if kind == "not_registered" then
    if value.kind == "openai-codex" then
      state.flow = "login"
      state.logging_in = true
      state.login_url = nil
      state.url_scroll = 0
      state.status = "Registering → starting ChatGPT sign-in…"
      state.err = false
      rb.ui.ipc.send("RegisterProvider", {
        session_id = state.session_id,
        provider = value.name,
        auth = { method = "o_auth" },
      })
      rb.ui.ipc.send("ProviderLogin", { session_id = state.session_id })
      retune(state)
    else
      state.flow = "key"
      state.status = nil
      state.err = false
      state.key_name = value.name
      state.key_env = value.env_var
      rb.ui.field.set(self.id, "key", "")
      retune(state)
    end
    return nil
  end
  if kind == "oauth" then
    state.flow = "login"
    state.logging_in = true
    state.login_url = nil
    state.url_scroll = 0
    state.status = "Starting ChatGPT sign-in…"
    state.err = false
    rb.ui.ipc.send("ProviderLogin", {})
    retune(state)
    return nil
  end
  -- Registered: /providers no longer switches (issue #88). Show the
  -- entry's status in-place and point at /model for switching.
  local active = state.current ~= nil and state.current == value.name
  state.err = false
  if active then
    state.status = ("%s is registered and active. Use /model to switch."):format(
      rb.ui.visible(value.name or "")
    )
  else
    state.status = ("%s is registered. Use /model to switch."):format(
      rb.ui.visible(value.name or "")
    )
  end
  rb.ui.schedule(function()
    if state.win ~= nil then
      back_to_list(state)
    end
  end)
  return nil
end

-- Esc while the window holds the keys (a flow): a key prompt cancels back
-- to the list, everything else closes the window. A sign-in goes on.
function ProviderPick:escape()
  local state = self.state
  if state.flow == "key" then
    rb.ui.field.set(self.id, "key", "")
    state.status = "Registration cancelled"
    state.err = false
    back_to_list(state)
    return
  end
  self:unmount()
end

function ProviderPick:scroll_url(delta)
  local state = self.state
  if state.flow ~= "login" or not state.login_url then
    return
  end
  state.url_scroll = math.max(0, state.url_scroll + delta)
  self:redraw()
end

-- The key prompt's submit: a pasted key registers with a stored key, a
-- blank submit with the catalog env var, and neither with an error. The
-- key never leaves this call except inside `RegisterProvider`.
function ProviderPick:input_event(ev)
  local state = self.state
  if state.flow ~= "key" or ev.id ~= "key" or ev.kind ~= "submit" then
    return nil
  end
  local key = tostring(ev.value or ""):match("^%s*(.-)%s*$")
  rb.ui.field.set(self.id, "key", "")
  state.err = false
  if key == "" then
    if state.key_env then
      state.status = ("Registering %s using $%s…"):format(state.key_name, state.key_env)
      rb.ui.ipc.send("RegisterProvider", {
        session_id = state.session_id,
        provider = state.key_name,
        auth = { method = "env" },
      })
    else
      state.status = "A key is required to register this provider"
      state.err = true
    end
  else
    state.status = ("Registering %s with a stored key…"):format(state.key_name)
    rb.ui.ipc.send("RegisterProvider", {
      session_id = state.session_id,
      provider = state.key_name,
      auth = { method = "stored", key = key },
    })
  end
  back_to_list(state)
  return nil
end

-- The one provider picker alive at a time, for the registered URL actions.
local current = nil

-- The status line an explicit URL action drew, in the flow's window.
local function url_action_status(state, open)
  if state.win == nil or state.flow ~= "login" or not state.login_url then
    return
  end
  if open then
    state.status = rb.ui.open_url(state.login_url)
  else
    local ok = rb.ui.clipboard.copy(state.login_url)
    state.status = ok and "Full sign-in URL copied" or "Could not copy URL"
  end
  state.err = false
  state.win:redraw()
end

rb.ui.action.register("provider_url.open", function()
  if current then
    url_action_status(current, true)
  end
end, { description = "open the sign-in URL in the browser (the /providers flow)" })

rb.ui.action.register("provider_url.copy", function()
  if current then
    url_action_status(current, false)
  end
end, { description = "copy the full sign-in URL (the /providers flow)" })

-- Open the picker. `opts` is what `rb.ui.pickers.open` carried, its session
-- and provider context filled by the host: `session_id`, `providers` (the
-- cached list) and `current`.
local function open(opts)
  opts = opts or {}
  if current ~= nil and not current.done then
    if current.win ~= nil then
      current.win:unmount()
    end
    current.done = true
    stop_listening(current)
  end
  local state = {
    session_id = opts.session_id,
    providers = opts.providers or {},
    current = opts.current,
    verifying = true,
    columns = shared.opt("provider", "columns") or { "name", "auth", "models" },
    glyphs = rb.ui.surface.opt("picker", "glyphs", {}).provider or {},
    words = rb.ui.surface.opt("picker", "text", { id = "provider" }).auth or {},
    title = shared.opt("provider", "titles") or "Providers",
    hints = shared.opt("provider", "hints"),
    flow = nil,
    status = nil,
    err = false,
    login_url = nil,
    url_scroll = 0,
    logging_in = false,
    listed = false,
    done = false,
    last_name = nil,
    items = {},
  }
  current = state

  state.win = ProviderPick.new({ state = state }):mount()
  open_list(state)

  -- The window is up, so the listener is registered after it: a mount that
  -- fails raises out of `open` before this, and no handler stays behind
  -- with a picker that never opened.
  state.handle = rb.ui.on("server.event", function(ctx)
    if state.done then
      return
    end
    local payload = ctx.payload or {}
    if ctx.type == "ProviderList" then
      state.providers = payload.providers or {}
      state.current = payload.current
      if state.listed then
        local items = rebuild(state)
        state.items = items
        if not pcall(rb.ui.picker.refresh, "provider", items) then
          state.listed = false
        end
      end
    elseif ctx.type == "ProviderVerificationDone" then
      state.verifying = false
      if state.listed then
        local items = rebuild(state)
        state.items = items
        if not pcall(rb.ui.picker.refresh, "provider", items) then
          state.listed = false
        end
      end
    elseif ctx.type == "ProviderLoginUrl" then
      if state.flow == "login" then
        state.login_url = payload.url
        state.url_scroll = 0
        state.status = "ChatGPT sign-in: open the browser or copy the URL"
        state.err = false
        retune(state)
      end
    elseif ctx.type == "ProviderLoginResult" then
      local name = payload.provider or state.last_name or "provider"
      state.logging_in = false
      if payload.ok then
        state.done = true
        stop_listening(state)
        if state.win ~= nil then
          state.win:unmount()
        end
        rb.ui.notify({ text = ("provider: %s (signed in)"):format(name) })
      else
        state.login_url = nil
        state.status = payload.message or "ChatGPT sign-in failed"
        state.err = true
        if state.win ~= nil then
          back_to_list(state)
        else
          state.done = true
          stop_listening(state)
          rb.ui.notify({ text = state.status, level = "warn" })
        end
      end
    end
  end, {
    types = { "ProviderList", "ProviderVerificationDone", "ProviderLoginUrl", "ProviderLoginResult" },
  })

  -- The fresh list, and the endpoint-verification pass whose results turn
  -- "verifying…" into a verdict.
  rb.ui.ipc.send("ListProviders")
  rb.ui.ipc.send("VerifyProviders")
  return true
end

require("rb.ui.pickers.shipped").provider = open
