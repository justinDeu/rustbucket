-- The daemon supplies the current session's catalog and validates changes.
-- Settings apply to the user layer. A project or session entry stays local.
local kit = rb.ui.kit
local class = require("rb.ui.kit.class")
local text = kit.text
local Catalog = kit.Component:extend("PluginSettings")

local function select_item(title, items, choose)
  rb.ui.select(items, {
    prompt = title,
    format_item = function(item) return { text = item.label, detail = item.detail } end,
  }, function(item)
    if item then choose(item) end
  end)
end

local function edit(p, field, save)
  local value = field.value
  if type(field.saved) == field.kind then value = field.saved end
  if field.editor == "model" then
    local title = p.name .. " · " .. field.key
    select_item(title, {
      { label = "Small model", value = "small" },
      { label = "Current session model", value = "session" },
      { label = "Choose provider and model…" },
    }, function(choice)
      if choice.value then save(choice.value) else
        rb.ui.pickers.open("model", {
          title = title, chosen = value,
          on_choose = function(model) save(model.provider .. "/" .. model.name) end,
        })
      end
    end)
  elseif field.kind == "boolean" then
    save(value ~= true)
  elseif type(field.choices) == "table" and #field.choices > 0 then
    rb.ui.select(field.choices, { prompt = field.key }, function(v) if v then save(v) end end)
  else
    rb.ui.prompt({ prompt = p.name .. " · " .. field.key,
      default = type(value) == field.kind and tostring(value) or "",
    }, function(v)
      if not v then return end
      if field.kind == "number" then
        v = tonumber(v)
        if not v then rb.ui.notify({ level = "warn", text = "Enter a number" }) return end
      end
      save(v)
    end)
  end
end

-- A disabled plugin can be configured before the user opts in. In the
-- spec, naming it with just an option would turn it on.
function Catalog:save_option(p, field, value)
  local base = "plugins." .. p.name
  local changes = { { path = base .. ".opts." .. field.key, value = value } }
  if not p.enabled and type(p.saved) ~= "boolean" then
    changes[#changes + 1] = { path = base .. ".enabled", value = false }
  end
  self.save(changes)
end

function Catalog:edit(item)
  local p = self.plugin
  if not p or not p.editable then return end
  local base = "plugins." .. p.name
  if not item.field then
    self.save({ { path = base .. ".enabled", value = not item.value } })
    return
  end
  edit(p, item.field, function(value) self:save_option(p, item.field, value) end)
end

function Catalog:reset()
  local p = self.plugin
  if not p or not p.editable then return end
  if self.in_options then
    local item = self.options:selected()
    if item and item.field and item.saved then self:save_option(p, item.field, nil) end
    return
  end
  if not p.configured then return end
  rb.ui.confirm({
    title = "Reset " .. p.name,
    message = "Remove all saved overrides for this plugin? Your Lua settings and defaults will apply again. This may change whether it is enabled.",
    choices = { "&Reset", "&Cancel" }, default = 2,
  }, function(choice)
    if choice == 1 then self.save({ { path = "plugins." .. p.name } }) end
  end)
end

local function option_row(item, ctx, focused)
  local selected = ctx.selected and focused
  local base = selected and "ui.settings.row.selected" or "ui.settings.row"
  local function style(name)
    return selected and name .. "+ui.settings.row.selected" or name
  end
  local line = text.line()
  line:append(selected and "▌ " or "  ", selected and "ui.list.marker" or base)
  local label_width = ctx.width >= 60 and item.label_width or math.min(26, ctx.width // 2)
  line:append(text.pad(item.label, label_width), style("ui.settings.label"))
  line:append("  " .. item.display, style(item.unset and "ui.settings.unset" or "ui.settings.value"))
  if item.saved then line:append("  · saved", style("ui.settings.source")) end
  -- Keep the help column aligned, but give a long value priority. The
  -- focused option also has room for its description below the list.
  if item.field and ctx.width >= 60 and type(item.help) == "string" and item.help ~= "" then
    local start = math.max(label_width + 19, line:width() + 3)
    if ctx.width - start >= 16 then
      line = line:pad(start, base):append(item.help:gsub("%s+", " "), style("ui.settings.source"))
    end
  end
  return line:truncate(ctx.width):pad(ctx.width, base)
end

function Catalog:show(item)
  local p = item and item.plugin
  local changed = not p or not self.plugin or self.plugin.name ~= p.name
  self.plugin = p
  if changed then self.in_options = false end
  local rows = {}
  if p then
    local enabled = p.enabled
    if type(p.saved) == "boolean" then enabled = p.saved end
    rows[1] = {
      id = "activation", label = "Plugin", display = enabled and "On" or "Off",
      value = enabled, saved = type(p.saved) == "boolean",
      help = not p.editable and "Read only in user settings."
        or p.name == "suggestions" and "Uses one extra model request per eligible reply."
        or "Changes apply to all sessions between turns.",
    }
    local label_width = 14
    for _, field in ipairs(p.options or {}) do
      label_width = math.min(26, math.max(label_width, text.width(field.key)))
      local value = field.value
      local saved = type(field.saved) == field.kind
      if saved then value = field.saved end
      rows[#rows + 1] = {
        id = "opts." .. field.key, label = field.key, field = field, saved = saved,
        display = type(value) == field.kind and tostring(value) or "unset",
        unset = type(value) ~= field.kind,
        help = field.description,
      }
    end
    for _, row in ipairs(rows) do row.label_width = label_width end
  end
  self.options:set_items(rows, changed and 1 or nil)
end

function Catalog:set_items(catalog)
  local rows = {}
  self.available = type(catalog) == "table"
  for _, p in ipairs(self.available and catalog or {}) do
    -- Older servers can include internal components in the catalog.
    if p.origin.kind ~= "runtime" then
      rows[#rows + 1] = {
        id = p.name, text = (p.enabled and "On   " or "Off  ") .. p.name, plugin = p,
        hint = not p.editable and "view" or nil,
      }
    end
  end
  table.sort(rows, function(a, b) return a.id < b.id end)
  self.sidebar:set_items(rows)
  self:show(self.sidebar:selected())
end

-- A plugin change can rebuild this entire Lua VM. Recover the position
-- from the path that was just saved, even after the rebuild.
function Catalog:restore(path)
  local name, option = path:match("^plugins%.([^.]+)%.?(.*)$")
  if not name or not self.sidebar:select(name) then return end
  self.in_options = option ~= ""
  self.options:select(option == "enabled" and "activation" or option, true)
end

function Catalog:enter()
  if not self.plugin then return end
  self.in_options = true
  self:redraw()
end

function Catalog:init(save)
  Catalog.super.init(self)
  self.save = save
  self.sidebar = self:adopt(kit.List.new({ items = {}, empty = "No plugins" }))
  self.options = self:adopt(kit.List.new({
    items = {},
    render_item = function(item, ctx) return option_row(item, ctx, self.in_options) end,
  }))
  self.sidebar:on("change", function(_, item) self:show(item) end)
  self.sidebar:on("submit", function() self:enter() end)
  self.options:on("submit", function(_, item) self:edit(item) end)
end

function Catalog:children()
  return { self.sidebar, self.options }
end

function Catalog:focused_child()
  return self.in_options and self.options or self.sidebar
end

function Catalog:keys()
  return { ["<Right>"] = "focus_next", ["<Left>"] = "focus_prev" }
end

Catalog.ACTIONS = {
  focus_next = function(self) self:enter() end,
  focus_prev = function(self) self.in_options = false self:redraw() end,
}

local function lines(rows, value, style, width, limit)
  if type(value) ~= "string" or value == "" then return end
  for i, line in ipairs(text.wrap({ text.span(value, style) }, width)) do
    if i > limit then break end
    rows[#rows + 1] = line
  end
end

function Catalog:details(ctx, width, height)
  local p = self.plugin
  if not p then
    local hint = self.available and "No optional plugins found." or "Update the server to manage plugins here."
    return { kind = "text", text = hint, style = "ui.muted" }
  end
  local header, footer = {}, {}
  if height >= 3 then
    header[1] = text.line():append(p.name, "ui.accent")
      :append("  " .. p.version .. "  ·  " .. p.origin.kind, "ui.muted"):truncate(width)
  end
  if height >= 7 then
    lines(header, p.description, "ui.settings.row", width, 2)
    if type(p.reason) == "string" and not p.reason:match("^not enabled:") then
      lines(header, p.reason, "ui.warn", width, 1)
    end
    header[#header + 1] = text.rule(width)
  end
  local selected = self.options:selected()
  if selected and height >= 9 then
    lines(footer, selected.help, "ui.muted", width, 2)
  end
  if height >= 4 then
    local hint = "Enter or →  View options"
    if self.in_options then
      hint = p.editable and "← Plugins   Enter Change" or "← Plugins"
      if p.editable and selected and selected.field and selected.saved then
        hint = hint .. "   x Reset option"
      end
    elseif p.editable and p.configured then
      hint = hint .. "   x Reset plugin"
    end
    footer[#footer + 1] = text.line():append(hint, "ui.accent"):truncate(width)
  end
  local room = math.min(#self.options:items(), math.max(1, height - #header - #footer))
  return {
    kind = "vstack",
    children = {
      text.stack(header), self.options:render(class.with_area(ctx, width, room)), text.stack(footer),
    },
    constraints = { "fixed:" .. #header, "fixed:" .. room, "fixed:" .. #footer },
  }
end

function Catalog:render(ctx)
  local width, height = ctx.area.width, ctx.area.height
  if width < 56 then
    if self.in_options then return self:details(ctx, width, height) end
    return self.sidebar:render(ctx)
  end
  local left = math.min(30, math.max(26, width // 4))
  local split = {}
  for i = 1, height do split[i] = text.line():append("│", "ui.rule") end
  return {
    kind = "hstack",
    children = {
      self.sidebar:render(class.with_area(ctx, left, height)),
      text.stack(split), self:details(ctx, width - left - 3, height),
    },
    constraints = { "fixed:" .. left, "fixed:3", "grow:1" },
  }
end

return Catalog
