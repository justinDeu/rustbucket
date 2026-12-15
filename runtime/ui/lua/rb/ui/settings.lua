-- `/settings`: the values the UI saves in the user's `settings.json`, a
-- section per subject, each value with where it comes from. A change goes to
-- the file at once (`SetSettings`) and wins over `init.lua`; `x` drops the
-- file's value, so what `init.lua` or the default says shows again. The
-- daemon reads the files and writes the one; this window only shows and
-- asks.
--
-- General groups preferences by subject. Models pairs each model with
-- its reasoning effort. The Plugins sidebar keeps the list in view while
-- inspecting one manifest.
--
-- A later setting is a field in a section of `M.sections`: its `rb.opt`
-- paths and how it is changed. No command of its own.

local M = {}

local SETTINGS = "settings.json"

-- The width of the label column.
M.label_width = 15

-- How a value reads: strings bare, the rest as JSON.
local function shown(value)
  if value == nil or value == rb.json.null then
    return "—"
  end
  if type(value) == "string" then
    return value
  end
  return rb.json.encode(value)
end

-- A source as the user reads it: the config dir's files by their name in
-- it, a project's from its `.rustbucket/`.
function M.short_source(source)
  source = tostring(source or "")
  -- The load names a file by the owner of its code: `user:/…/init.lua:14`.
  source = source:gsub("^user:", ""):gsub("^project:", "")
  local dir = rb.ui.config_dir and rb.ui.config_dir() or nil
  if dir and source:sub(1, #dir + 1) == dir .. "/" then
    return source:sub(#dir + 2)
  end
  local project = source:find("/.rustbucket/", 1, true)
  if project then
    return source:sub(project + 1)
  end
  return source
end

-- Where the value of `field` comes from, as one tag: `settings.json`,
-- `settings.json (overrides init.lua:14: dusk)`, `init.lua:14`, `default`.
function M.tag(field)
  local sources = field and field.sources or {}
  local last = sources[#sources]
  if not last then
    return field and field.value ~= nil and "default" or "not set"
  end
  local name = last.source == SETTINGS and SETTINGS or M.short_source(last.source)
  if last.layer == "project" then
    name = name .. " (project)"
  end
  if last.source == SETTINGS then
    -- The value the file hides: the last one before it that differs.
    for at = #sources - 1, 1, -1 do
      local earlier = sources[at]
      if earlier.source ~= SETTINGS then
        if rb.json.encode(earlier.value) ~= rb.json.encode(last.value) then
          return string.format("%s (overrides %s: %s)", name, M.short_source(earlier.source), shown(earlier.value))
        end
        break
      end
    end
  end
  return name
end

---The shipped sections. A field: `id`, `label`, `paths` (the `rb.opt`
---paths it shows; the first is the one it reads), `edit` (`choice`,
---`model` or `theme`), and for `choice` a `choices` list or the daemon's.
M.sections = {
  {
    id = "permissions",
    title = "Permissions",
    fields = {
      { id = "default_mode", label = "Default mode", paths = { "permissions.default_mode" }, edit = "choice" },
    },
  },
  {
    id = "auto_review",
    title = "Auto review",
    -- The note under the title: what the section's values add up to.
    note = function(values)
      local provider = values["permissions.modes.auto.reviewer.provider"]
      local model = values["permissions.modes.auto.reviewer.model"]
      if provider and model then
        return { "✓ ", "Auto reviewer: " .. shown(provider) .. " / " .. shown(model), "ok" }
      end
      return { "✗ ", "Auto is off until a reviewer model is named", "warn" }
    end,
    fields = {
      {
        id = "reviewer",
        label = "Model",
        paths = { "permissions.modes.auto.reviewer.model", "permissions.modes.auto.reviewer.provider" },
        edit = "model",
        show = function(values)
          local provider = values["permissions.modes.auto.reviewer.provider"]
          local model = values["permissions.modes.auto.reviewer.model"]
          if provider == nil and model == nil then
            return nil
          end
          return shown(provider) .. " / " .. shown(model)
        end,
      },
      {
        id = "effort",
        label = "Effort",
        paths = { "permissions.modes.auto.reviewer.effort" },
        edit = "choice",
      },
    },
  },
  {
    id = "appearance",
    title = "Appearance",
    fields = {
      { id = "theme", label = "Theme", paths = { "themes.default" }, edit = "theme" },
    },
  },
}

-- Every path the sections show.
function M.paths()
  local out = {}
  for _, section in ipairs(M.sections) do
    for _, field in ipairs(section.fields) do
      for _, path in ipairs(field.paths) do
        out[#out + 1] = path
      end
    end
  end
  for _, path in ipairs(require("rb.ui.model_settings").paths) do out[#out + 1] = path end
  out[#out + 1] = "plugins"
  return out
end

-- ---------------------------------------------------------------------------
-- The window
-- ---------------------------------------------------------------------------

-- The value a field shows, from the answer's values by path.
-- The answer's field of `path`, or an empty one.
local function answered(state, path)
  return state.fields[path] or { path = path, sources = {} }
end

-- The value a field shows: a choice by its label.
local function field_value(field, state)
  if field.show then
    return field.show(state.values)
  end
  local value = state.values[field.paths[1]]
  if value == nil then
    return nil
  end
  for _, choice in ipairs(answered(state, field.paths[1]).choices or {}) do
    if choice.value == value and choice.label ~= "" then
      return choice.label
    end
  end
  return shown(value)
end

-- The list's items: per section a note when it has one, then its fields,
-- then where the values are saved.
function M.items(state)
  local items = {}
  for _, section in ipairs(M.sections) do
    if section.note and state.loaded then
      local glyph, words, level = table.unpack(section.note(state.values))
      items[#items + 1] = {
        id = section.id .. ".note",
        section = section.title,
        disabled = true,
        note = { glyph = glyph, text = words, level = level },
      }
    end
    for _, field in ipairs(section.fields) do
      items[#items + 1] = { id = field.id, section = section.title, field = field }
    end
  end
  if state.file then
    items[#items + 1] = { separator = true }
    items[#items + 1] = { id = "file", disabled = true, file = state.file }
  end
  if state.error then
    items[#items + 1] = { id = "error", disabled = true, error = state.error }
  end
  return items
end

local function span(text, style)
  return { text = text, style = style }
end

-- One row of the window, as wide as `ctx.width`.
function M.render_item(item, ctx, state)
  local kit = rb.ui.kit
  local line = kit.text.line()
  if item.separator then
    return kit.text.rule(ctx.width, { style = "ui.rule" })
  end
  -- Rows that are not fields line up with the fields' labels.
  local indent = ctx.width < 72 and "  " or "   "
  if item.note then
    local style = "ui.settings.note." .. item.note.level
    line:append(indent, "ui.settings.row")
    line:append(item.note.glyph, style)
    line:append(item.note.text, "ui.settings.note")
    return line:truncate(ctx.width)
  end
  if item.file then
    local lead = indent .. "Saved in "
    line:append(lead, "ui.settings.source")
    -- A long path keeps its end, the file's name.
    line:append(kit.text.ellipsize(item.file, ctx.width - kit.text.width(lead), true), "ui.settings.path")
    return line
  end
  if item.error then
    line:append(indent .. "! " .. item.error, "ui.settings.error")
    return line:truncate(ctx.width)
  end
  local field = item.field
  local base = ctx.selected and "ui.settings.row.selected" or "ui.settings.row"
  -- A part's own style, on the selected row's background when it is.
  local function st(name)
    return ctx.selected and (name .. "+ui.settings.row.selected") or name
  end
  line:append(ctx.selected and "▌" or " ", ctx.selected and "ui.list.marker" or base)
  -- A narrow window gives the columns no room to spare.
  local narrow = indent == "  "
  local label_width = narrow and 13 or M.label_width
  line:append((narrow and " " or "  ") .. kit.text.pad(field.label, label_width), st("ui.settings.label"))
  local value, tag = nil, ""
  if state.loaded then
    value = field_value(field, state)
    tag = M.tag(answered(state, field.paths[1]))
  end
  local value_text = value or (state.loaded and "—" or "…")
  -- In a narrow window keep room for the source, then use the cells
  -- left over to show as much of the model or theme as fits.
  local dot = narrow and " · " or "  · "
  local value_width = math.max(14, math.min(28, kit.text.width(value_text)))
  if narrow then
    local room = ctx.width - line:width() - kit.text.width(dot .. tag)
    value_width = math.max(8, math.min(room, value_width))
  end
  line:append(kit.text.pad(value_text, value_width), st(value and "ui.settings.value" or "ui.settings.unset"))
  -- A narrow window keeps what the saved value hides, in fewer words, over
  -- the file's name.
  local hides = tag:match(" %(overrides (.*)%)$")
  if hides and kit.text.width(dot .. tag) > ctx.width - line:width() then
    line:append(dot, st("ui.settings.source"))
    line:append("hides " .. hides, st("ui.settings.override"))
  elseif tag ~= "" then
    local overrides = tag:find(" (overrides ", 1, true)
    line:append(dot, st("ui.settings.source"))
    if overrides then
      line:append(tag:sub(1, overrides - 1), st("ui.settings.source"))
      line:append(tag:sub(overrides), st("ui.settings.override"))
    else
      line:append(tag, st(value and "ui.settings.source" or "ui.settings.unset"))
    end
  end
  return line:truncate(ctx.width):pad(ctx.width, base)
end

-- The window that is up, so a second /settings does not open another.
local current, current_tabs, receive

---Open the window for the session `session_id`.
---@param session_id string?
function M.open(session_id, tab, initial, restore)
  if not session_id then
    rb.ui.notify({ text = "/settings: no session is open", level = "warn" })
    return
  end
  if current and current:is_mounted() then
    current_tabs:select(tab or "general")
    current:focus()
    return
  end
  local kit = rb.ui.kit
  local state = { fields = {}, values = {}, loaded = false }
  local list
  list = kit.List.new({
    items = M.items(state),
    render_item = function(item, ctx)
      return M.render_item(item, ctx, state)
    end,
  })

  local function send(changes, after)
    state.after = after
    rb.ui.ipc.send("SetSettings", { session_id = session_id, changes = changes, paths = M.paths() })
  end

  local function edit(item)
    local field = item and item.field
    if not field or not state.loaded then
      return
    end
    local path = field.paths[1]
    if field.edit == "choice" then
      local choices = answered(state, path).choices or {}
      local current_value = state.values[path]
      local selected
      for at, choice in ipairs(choices) do
        if choice.value == current_value then selected = at end
      end
      rb.ui.select(choices, {
        prompt = field.label,
        selected = selected,
        format_item = function(choice)
          return { text = choice.label, detail = choice.description }
        end,
      }, function(choice)
        if choice then
          send({ { path = path, value = choice.value } })
        end
      end)
    elseif field.edit == "model" then
      local provider_path = field.paths[2]
      rb.ui.pickers.open("model", {
        title = "Reviewer model",
        chosen = state.values[provider_path] and state.values[path]
          and (state.values[provider_path] .. "/" .. state.values[path]) or nil,
        on_choose = function(model)
          send({
            { path = provider_path, value = model.provider },
            { path = path, value = model.name },
          })
        end,
      })
    elseif field.edit == "theme" then
      local active = rb.ui.theme.active()
      local items, selected = {}, nil
      for at, id in ipairs(rb.ui.theme.list()) do
        items[at] = { label = id, detail = id == active and "in use" or nil, value = id }
        if id == active then selected = at end
      end
      rb.ui.kit.pick.open({
        preset = "select",
        title = field.label,
        items = items,
        selected = selected,
        on_highlight = function(choice) pcall(rb.ui.theme.set_theme, choice.value) end,
        on_cancel = function() pcall(rb.ui.theme.set_theme, active) end,
        on_select = function(choice)
          send({ { path = path, value = choice.value } }, "theme")
        end,
      })
    end
  end

  local function reset(item)
    local field = item and item.field
    if not field or not state.loaded then
      return
    end
    local changes = {}
    for _, path in ipairs(field.paths) do
      if answered(state, path).saved ~= nil then
        changes[#changes + 1] = { path = path }
      end
    end
    if #changes == 0 then
      rb.ui.notify({ text = field.label .. " has no saved value", level = "info" })
      return
    end
    send(changes, field.edit == "theme" and "theme" or nil)
  end

  list:on("submit", function(_, item)
    edit(item)
  end)

  local models = require("rb.ui.model_settings").new(send)
  local catalog = require("rb.ui.plugin_manager").new(function(changes) send(changes, "plugins") end)
  local tabs = kit.Tabs.new({ active = tab or "general", tabs = {
    { id = "general", label = "General", component = list },
    { id = "models", label = "Models", component = models },
    { id = "plugins", label = "Plugins", component = catalog },
  } })
  local win = kit.Win.new({
    style = "float",
    title = "Settings",
    width = "96%",
    height = "92%",
    child = tabs,
    keys = {
      ["<CR>"] = { "submit", desc = "change" },
      -- Short lists: the top and bottom keys work, unlisted.
      gg = "first",
      G = "last",
      ["?"] = "toggle_help",
      x = { function()
        if tabs:active().id == "general" then
          reset(list:selected())
        elseif tabs:active().id == "models" then
          models:reset()
        else
          catalog:reset()
        end
      end, desc = "reset" },
    },
  })
  current, current_tabs = win, tabs
  receive = function(answer)
    if answer.session_id ~= session_id then
      return
    end
    state.loaded = true
    state.fields, state.values = {}, {}
    for _, field in ipairs(answer.fields or {}) do
      state.fields[field.path] = field
      if field.value ~= nil and field.value ~= rb.json.null then
        state.values[field.path] = field.value
      end
    end
    state.file = answer.file
    state.error = answer.error
    -- A theme takes effect here: the UI is what reads it. A refused save
    -- puts back the theme in effect, which the preview left.
    if state.after == "theme" then
      local theme = state.values["themes.default"]
      if theme and theme ~= rb.ui.theme.active() then
        pcall(rb.ui.theme.set_theme, theme)
      end
    end
    state.after = nil
    list:set_items(M.items(state))
    models:update(state)
    catalog:set_items(state.values.plugins)
    if answer.error and tabs:active().id ~= "general" then
      rb.ui.notify({ text = answer.error, level = "error" })
    end
    win:redraw()
  end
  win:on("close", function()
    if current == win then
      current, current_tabs, receive = nil, nil, nil
    end
  end)
  win:mount()
  if initial then
    receive(initial)
    if restore then catalog:restore(restore) end
  else
    rb.ui.ipc.send("GetSettings", { session_id = session_id, paths = M.paths() })
  end
  return win
end

rb.ui.on("server.event", function(ctx)
  local answer = ctx.payload or {}
  if receive then
    receive(answer)
    return
  end
  for _, field in ipairs(answer.fields or {}) do
    if field.path == "plugins" and type(field.value) == "table" then
      for _, plugin in ipairs(field.value) do
        if type(plugin.changed) == "string" then
          M.open(answer.session_id, "plugins", answer, plugin.changed)
          return
        end
      end
    end
  end
end, { types = { "Settings" } })

return M
