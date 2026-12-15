-- The Models tab. A route is a pair of independent settings. Editing or
-- resetting one cell leaves the other (and the live session) alone.
local kit = rb.ui.kit
local class = require("rb.ui.kit.class")
local pick = require("rb.ui.model_choices")
local text = kit.text
local Models = kit.Component:extend("ModelSettings")

Models.paths = {
  "models.reasoning_effort", "models.delegation", "models.cross_provider",
  "models.child", "models.aliases", "models.agents",
}
local builtin = { small = true, medium = true, large = true }

local function alias_names(aliases)
  local names = {}
  for name in pairs(aliases) do
    if not builtin[name] then names[#names + 1] = name end
  end
  table.sort(names)
  return { "small", "medium", "large", table.unpack(names) }
end

local function route(group, name, value, help)
  return {
    section = group == "aliases" and "Model aliases" or "Agent overrides",
    id = "models." .. group .. "." .. name,
    label = name, route = value or {}, help = help, alias = group == "aliases", agent = group == "agents",
  }
end

local function cell_value(item, column)
  local value = item.route[column]
  if type(value) == "string" then return value end
  if item.agent and column == "model" then return "(default)" end
  return "inherit"
end

function Models:update(state)
  local fields, values = state.fields, state.values
  if not fields["models.reasoning_effort"] then
    self.list:set_items({})
    return
  end
  self.aliases = values["models.aliases"] or {}
  self.names = alias_names(self.aliases)
  self.delegation = (fields["models.delegation"] or {}).choices or {}
  local rows = {
    { section = "Main agent", id = "models.reasoning_effort", label = "Default effort",
      value = values["models.reasoning_effort"], help = "Applies when /effort, the agent and the model leave effort unset." },
    { section = "Subagents", id = "models.delegation", label = "Delegation",
      value = values["models.delegation"] or "balanced", help = "How often to delegate work to subagents.",
      disabled = #self.delegation == 0 },
    { id = "models.cross_provider", label = "Cross provider", value = values["models.cross_provider"] == true,
      help = "Allow automatic selection to use a different provider." },
    { id = "columns", label = "Name", route = { model = "Model", effort = "Effort" }, disabled = true },
    { id = "models.child", label = "Defaults", route = values["models.child"] or {},
      help = "Use auto to choose a tier for each task, or inherit the parent model." },
  }
  for _, name in ipairs(self.names) do
    rows[#rows + 1] = route("aliases", name, self.aliases[name],
      builtin[name] and "Tier for automatic model selection." or "Custom alias for subagents.")
  end
  rows[#rows + 1] = { id = "add", label = "+ Add alias", help = "Give a model a short name." }
  local agents = values["models.agents"] or {}
  for _, agent in ipairs((fields["models.agents"] or {}).choices or {}) do
    rows[#rows + 1] = route("agents", agent.value, agents[agent.value], agent.description)
  end
  self.list:set_items(rows)
end

function Models:change(path, value)
  self.save({ { path = path, value = value } })
end

function Models:reset()
  local item = self.list:selected()
  if not item or item.id == "add" then return end
  self:change(item.route and (item.id .. "." .. self.column) or item.id)
end

function Models:pick_model(item)
  local choices = {
    { label = "Inherit", value = "inherit", detail = "Use the parent model" },
    { label = "Choose provider and model…" },
  }
  if item.id == "models.child" then
    choices[#choices + 1] = { label = "Auto", value = "auto", detail = "Choose a tier per task" }
  end
  if not item.alias then
    for _, name in ipairs(self.names) do
      local alias = self.aliases[name] or {}
      local detail = type(alias.model) == "string" and alias.model or "inherit"
      if type(alias.effort) == "string" then detail = detail .. " · " .. alias.effort end
      choices[#choices + 1] = { label = name, value = name, detail = detail }
    end
    if item.agent then
      choices[#choices + 1] = { label = "Default", value = "(default)", detail = "Reset this model override",
        action = function() self:change(item.id .. ".model") end }
    end
  elseif self.aliases[item.label] and not builtin[item.label] then
    choices[#choices + 1] = { label = "Reset alias…", action = function()
      rb.ui.confirm({
        title = "Reset " .. item.label,
        message = "Remove the saved model and effort for this alias?",
        choices = { "&Reset", "&Cancel" }, default = 2,
      }, function(choice)
        if choice == 1 then self:change(item.id) end
      end)
    end }
  end
  pick.model(item.label .. " · Model", cell_value(item, "model"), choices,
    function(value) self:change(item.id .. ".model", value) end)
end

function Models:add_alias()
  rb.ui.prompt({ prompt = "New alias name" }, function(name)
    if not name then return end
    if not name:match("^[A-Za-z0-9_-]+$") then
      rb.ui.notify({ level = "warn", text = "Use letters, numbers, hyphens or underscores." })
    elseif builtin[name] or self.aliases[name] or name == "inherit" or name == "auto" then
      rb.ui.notify({ level = "warn", text = "This alias name is already in use." })
    else
      self:pick_model(route("aliases", name))
    end
  end)
end

function Models:edit(item)
  if item.id == "add" then
    self:add_alias()
  elseif item.id == "models.cross_provider" then
    self:change(item.id, not item.value)
  elseif item.id == "models.delegation" then
    local choices = self.delegation
    local selected
    for i, choice in ipairs(choices) do
      if choice.value == item.value then selected = i end
    end
    rb.ui.select(choices, {
      prompt = item.label, selected = selected,
      format_item = function(choice) return { text = choice.value, detail = choice.description } end,
    }, function(choice)
      if choice then self:change(item.id, choice.value) end
    end)
  elseif item.route and self.column == "model" then
    self:pick_model(item)
  else
    local title = item.route and (item.label .. " · Effort") or item.label
    local path = item.route and (item.id .. ".effort") or item.id
    pick.effort(title, item.route and item.route.effort or item.value,
      function(value) self:change(path, value) end, item.route ~= nil)
  end
end

function Models:row(item, ctx)
  local base = ctx.selected and "ui.settings.row.selected" or "ui.settings.row"
  local function style(name)
    if item.disabled then return "ui.settings.source" end
    return ctx.selected and (name .. "+" .. base) or name
  end
  local label_width = math.min(22, math.max(12, ctx.width // 3))
  local model_width = math.max(4, math.min(40, ctx.width - label_width - 16))
  local line = text.line():append(ctx.selected and "▌ " or "  ", ctx.selected and "ui.list.marker" or base)
  line:append(text.pad(item.label, label_width), style("ui.settings.label"))
  local function cell(column, width)
    local value = cell_value(item, column)
    local unset = value == "inherit" or value == "(default)"
    local active = ctx.selected and self.column == column
    line:append(active and "▸ " or "  ", active and "ui.list.marker" or base)
    line:append(text.pad(value, width),
      style(active and "ui.accent" or unset and "ui.settings.unset" or "ui.settings.value"))
  end
  if item.route then
    cell("model", model_width)
    cell("effort", 7)
  elseif item.id ~= "add" then
    local value = item.value
    if type(value) == "boolean" then value = value and "On" or "Off" end
    line:append("  " .. (value or "default"), style("ui.settings.value"))
  end
  if type(item.help) == "string" then
    local at = math.max(line:width() + 3, label_width + 20)
    if ctx.width - at >= 16 then
      line = line:pad(at, base):append(item.help:gsub("%s+", " "), style("ui.settings.source"))
    end
  end
  return line:truncate(ctx.width):pad(ctx.width, base)
end

function Models:init(save)
  Models.super.init(self)
  self.column, self.save = "model", save
  self.list = self:adopt(kit.List.new({
    empty = "Model settings unavailable",
    render_item = function(item, ctx) return self:row(item, ctx) end,
  }))
  self.list:on("submit", function(_, item) self:edit(item) end)
end

function Models:children() return { self.list } end
function Models:focused_child() return self.list end
function Models:keys() return { ["<Right>"] = "focus_next", ["<Left>"] = "focus_prev" } end

Models.ACTIONS = {
  focus_next = function(self) self.column = "effort" self:redraw() end,
  focus_prev = function(self) self.column = "model" self:redraw() end,
}

function Models:render(ctx)
  local width, height = ctx.area.width, ctx.area.height
  local model = (ctx.state or {}).model or {}
  local head, foot = {}, {}
  if height >= 6 then
    head[1] = text.line():append("  Current session   ", "ui.list.section")
      :append(model.current or "default", "ui.settings.value")
      :append("  ·  " .. (model.reasoning_effort or "default"), "ui.settings.value")
      :append("    /model   /effort", "ui.muted"):truncate(width)
  end
  local item = self.list:selected()
  if item and height >= 8 then
    local detail = item.help or ""
    if item.route then
      detail = item.label .. " · " .. self.column .. "   " .. cell_value(item, self.column)
    end
    foot[1] = text.line():append("  " .. detail, "ui.muted"):truncate(width)
    foot[2] = text.line():append("  ← Model   → Effort    Enter Change   x Reset", "ui.accent"):truncate(width)
  end
  local room = math.max(1, height - #head - #foot)
  return {
    kind = "vstack",
    children = {
      text.stack(head), self.list:render(class.with_area(ctx, width, room)), text.stack(foot),
    },
    constraints = { "fixed:" .. #head, "fixed:" .. room, "fixed:" .. #foot },
  }
end

return Models
