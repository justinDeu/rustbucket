-- Presentation only; core run state works without teams-ui.
local M = {}
local function clean(value)
  return type(value) == 'string' and value:gsub('%c', ' ') or ''
end
local function line(text, width, style)
  return { kind = 'line', spans = {
    { text = rb.ui.text.ellipsize(clean(text), math.max(0, width)), style = style or 'body.dim' },
  } }
end
local function hidden(ctx)
  -- Approval expands upward across the activity row. Never paint over it.
  return ctx.mode == 'approval'
end
function M.hints(mode)
  local parts = {}
  for _, hint in ipairs({ { 'command_palette', 'commands' }, { 'input.clear_or_cancel', 'stop' } }) do
    local key = rb.ui.keymap.lookup(mode or 'insert', hint[1])[1]
    if key then parts[#parts + 1] = key .. ' ' .. hint[2] end
  end
  return table.concat(parts, ' · ')
end
function M.footer(ctx)
  if hidden(ctx) then return { kind = 'spacer', height = 0 } end
  local state, area = ctx.state or {}, ctx.area or {}
  local width, height = area.width or 80, area.height or 3
  state.ui = state.ui or {}
  state.ui.mode = ctx.mode or state.ui.mode or 'insert'
  local children = { rb.ui.statusline.render('default', state, width) }
  local entries = {}
  for id, run in pairs((state.runs or {}).by_id or {}) do
    -- The core enum has no queued state. Never resurrect finished runs.
    if type(run) == 'table' and run.status == 'running' then
      entries[#entries + 1] = { id = tostring(id), run = run }
    end
  end
  table.sort(entries, function(a, b) return a.id < b.id end)
  local room = math.min(2, math.max(0, height - 1))
  for i = 1, math.min(room, #entries) do
    if i == room and #entries > room then
      children[#children + 1] = line('… ' .. (#entries - i + 1) .. ' more running agents', width)
    else
      local run = entries[i].run
      local name = ''
      for _, field in ipairs({ 'focus', 'label', 'agent_id', 'run_id' }) do
        name = clean(run[field])
        if name ~= '' then break end
      end
      if name == '' then name = entries[i].id end
      children[#children + 1] = line('▶ running · ' .. name, width, 'status.info')
    end
  end
  return { kind = 'vstack', children = children }
end
function M.activity(ctx)
  if hidden(ctx) then return { kind = 'spacer', height = 0 } end
  return rb.ui.statusline.render('quiet-activity', ctx.state or {}, (ctx.area or {}).width)
end
function M.welcome(ctx)
  local state, width = ctx.state or {}, (ctx.area or {}).width or 80
  local session = state.session or {}
  local provider = (state.provider or {}).current or session.provider or 'provider unknown'
  local model = (state.model or {}).current or session.model or 'model unknown'
  local cwd = state.working_dir or session.cwd or 'directory unknown'
  return { kind = 'vstack', children = {
    line('rustbucket', width, 'body.em'),
    line(provider .. ' · ' .. model, width),
    line(cwd, width),
    line(M.hints('insert'), width),
  } }
end
function M.setup()
  rb.ui.statusline.segment('quiet_hints', { render = function(state)
    return { text = M.hints((state.ui or {}).mode), style = 'body.dim' }
  end })
  rb.ui.statusline.patch('default', { left = { 'permission_mode', 'quiet_hints', 'connection' },
    center = {}, right = {}, separator = ' · ' })
  rb.ui.statusline.register('quiet-activity', { left = { 'status' }, center = {},
    right = { 'model' }, separator = ' · ' })
  -- patch replaces the entire panel spec, not just the supplied fields.
  rb.ui.panel.patch('statusline', { description = 'Permissions, shortcuts and live agents', render = M.footer })
  rb.ui.panel.register('quiet_activity', { description = 'Activity and model', render = M.activity })
  require('rb.ui.welcome').render = M.welcome
end
return M
