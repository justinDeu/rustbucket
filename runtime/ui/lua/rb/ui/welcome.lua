-- The first screen: where you are and the few keys and commands that matter.
-- The transcript panel shows it while the conversation is empty.
--
-- Restyle it from `after/init.lua`, or from init.lua inside
-- `if rb.vm.kind == "ui" then`: change `require("rb.ui.welcome").keys`, or replace
-- `require("rb.ui.welcome").render`.

local welcome = {}

-- { key, what it does }, read two to a row when the panel is wide enough. A
-- row with an `action` shows the key the keymap binds to it now, so a rebind
-- in init.lua shows here, and drops out when the action has no key. The key
-- written first is what shows for a row typed by hand, such as "/".
welcome.keys = {
  { "enter", "send", action = "input.submit" },
  { "shift-enter", "new line", action = "input.insert_newline" },
  { "/", "commands" },
  { "@", "mention a file" },
  { "ctrl-p", "command palette", action = "command_palette" },
  { "esc", "browse the transcript", action = "mode.normal_enter" },
  { "ctrl-c", "stop a turn", action = "input.clear_or_cancel" },
  { "/help", "all commands" },
}

local MODE_NOTES = {
  regular = "Edits and shell commands ask first. /mode changes that.",
  auto = "Auto mode: routine work is reviewed; explicit checkpoints still ask.",
  plan = "Plan mode: nothing is changed. /mode changes that.",
  dangerous = "Dangerous mode: nothing asks first. /mode changes that.",
}

local function home_relative(path)
  local home = os.getenv("HOME") or ""
  if home ~= "" and path:sub(1, #home) == home then
    return "~" .. path:sub(#home + 1)
  end
  return path
end

local text_width = rb.ui.text.width

-- The keys to show: each row's key as the keymap has it now.
local function current_keys(keys)
  local shown = {}
  for _, pair in ipairs(keys) do
    local key = pair[1]
    if pair.action then
      key = rb.ui.keymap.lookup("insert", pair.action)[1]
    end
    if key then
      shown[#shown + 1] = { key, pair[2] }
    end
  end
  return shown
end

local SEP = " · "

-- Where you are: model, provider and directory, as far as they are known,
-- cut to `room` cells. The directory gives way first, from its left, so its
-- last folders stay.
local function whereabouts(state, room)
  local parts = {}
  local model = state.model and state.model.current
  local provider = state.provider and state.provider.current
  local cwd = state.working_dir
  if model and model ~= "" then
    parts[#parts + 1] = model
  end
  if provider and provider ~= "" then
    parts[#parts + 1] = provider
  end
  local head = table.concat(parts, SEP)
  if cwd and cwd ~= "" then
    local path = home_relative(cwd)
    local used = text_width(head) + (head ~= "" and text_width(SEP) or 0)
    if used < room then
      head = head .. (head ~= "" and SEP or "") .. rb.ui.text.ellipsize(path, room - used, true)
    end
  end
  return rb.ui.text.ellipsize(head, room)
end

-- The key rows: pairs side by side when two columns fit, else one by one.
local function key_rows(keys, width, indent)
  local key_w, desc_w = 0, 0
  for _, pair in ipairs(keys) do
    key_w = math.max(key_w, text_width(pair[1]))
    desc_w = math.max(desc_w, text_width(pair[2]))
  end
  local cell_w = key_w + 2 + desc_w
  local gap = 4
  local per_row = (indent + cell_w * 2 + gap <= width) and 2 or 1
  local rows = {}
  for first = 1, #keys, per_row do
    local spans = { { text = string.rep(" ", indent), style = "body" } }
    for offset = 0, per_row - 1 do
      local pair = keys[first + offset]
      if pair then
        local pad_key = string.rep(" ", key_w - text_width(pair[1]) + 2)
        spans[#spans + 1] = { text = pair[1], style = "welcome.key" }
        spans[#spans + 1] = { text = pad_key, style = "body" }
        spans[#spans + 1] = { text = pair[2], style = "body.dim" }
        if offset < per_row - 1 and keys[first + offset + 1] then
          local pad_desc = string.rep(" ", desc_w - text_width(pair[2]) + gap)
          spans[#spans + 1] = { text = pad_desc, style = "body" }
        end
      end
    end
    rows[#rows + 1] = { kind = "line", spans = spans }
  end
  return rows
end

-- The panel's node for an empty conversation. `ctx.area` is the panel,
-- `ctx.state` the session as the daemon reported it.
function welcome.render(ctx)
  local state = ctx.state or {}
  local area = ctx.area or {}
  local width = tonumber(area.width) or 80
  local height = tonumber(area.height) or 24
  local indent = 3

  local function line(spans)
    return { kind = "line", spans = spans }
  end
  local function plain(text, style)
    return line({ { text = string.rep(" ", indent), style = "body" }, { text = text, style = style } })
  end
  local function gap()
    return { kind = "spacer", height = 1 }
  end

  local children = {
    gap(),
    line({
      { text = " ● ", style = "ui.transcript.assistant" },
      { text = "rustbucket", style = "body.em" },
    }),
  }
  local where = whereabouts(state, width - indent - 1)
  if where ~= "" then
    children[#children + 1] = plain(where, "body.dim")
  end
  children[#children + 1] = gap()
  local provider = state.provider and state.provider.current
  if not provider or provider == "" then
    children[#children + 1] = plain("No provider is active. Run /providers to configure one.", "body")
  else
    children[#children + 1] = plain("Ask for a change, a fix or an explanation.", "body")
  end
  local note = MODE_NOTES[(state.permission or {}).current_mode or ""]
  if note then
    children[#children + 1] = plain(note, "body.dim")
  end
  children[#children + 1] = gap()

  -- Keys last, and as many as the panel's height leaves room for.
  local keys = current_keys(welcome.keys)
  local rows = key_rows(keys, width, indent)
  local room = height - #children - 1
  -- The last key says where the rest is, so it stays.
  while #rows > math.max(room, 1) and #keys > 2 do
    local fewer = { table.unpack(keys) }
    table.remove(fewer, #fewer - 1)
    keys = fewer
    rows = key_rows(keys, width, indent)
  end
  for _, row in ipairs(rows) do
    children[#children + 1] = row
  end
  return { kind = "vstack", children = children }
end

rb.ui.welcome = welcome
return welcome
