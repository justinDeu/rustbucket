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
  -- Approval expands upward. Never paint over it.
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
function M.identity(state, width)
  local status, session = state.status or {}, state.session or {}
  local model = clean((state.model or {}).current or session.model or status.model)
  local cwd = clean(status.cwd or state.working_dir or session.cwd)
  local home = os.getenv('HOME') or ''
  if home ~= '' and (cwd == home or cwd:sub(1, #home + 1) == home .. '/') then
    cwd = '~' .. cwd:sub(#home + 1)
  end
  local git = ((state.plugins or {}).git or {}).status or {}
  local branch = git.repo and clean(git.branch) or ''
  if branch == '' and git.repo and clean(git.commit) ~= '' then branch = '@' .. clean(git.commit) end
  local pct = tonumber((status.context or {}).percent)
  local spans = { { text = '   ', style = 'body.dim' } }
  local function part(text, style)
    if #spans > 1 then spans[#spans + 1] = { text = ' | ', style = 'quiet.separator' } end
    spans[#spans + 1] = { text = text, style = style }
  end
  if model ~= '' then part('  ' .. model, 'quiet.model') end
  if cwd ~= '' then
    local budget = math.max(18, width - rb.ui.text.width(model) - rb.ui.text.width(branch) - 22)
    part('   ' .. rb.ui.text.ellipsize(cwd, budget), 'quiet.path')
  end
  if branch ~= '' then part(' ' .. branch, 'quiet.branch') end
  if pct then part('ctx:' .. math.floor(pct + 0.5) .. '%', 'quiet.branch') end
  -- Native cell clipping keeps the left-to-right reference order and colors.
  return { kind = 'line', spans = spans }
end
function M.footer(ctx)
  if hidden(ctx) then return { kind = 'spacer', height = 0 } end
  local state, area = ctx.state or {}, ctx.area or {}
  local width, height = area.width or 80, area.height or 3
  state.ui = state.ui or {}
  state.ui.mode = ctx.mode or state.ui.mode or 'insert'
  local permission = (state.permission or {}).current_mode or (state.session or {}).permission_mode or '—'
  local hints = rb.ui.statusline.segment_render('quiet_hints', state)
  local connection = rb.ui.statusline.segment_render('connection', state)
  local children = { M.identity(state, width), { kind = 'line', spans = {
    { text = '  ⏵⏵ ' .. clean(permission) .. ' mode' .. (permission == 'auto' and ' on' or ''), style = 'quiet.permission' },
    { text = hints and (' ' .. hints.text) or '', style = 'body.dim' },
    { text = connection and (' · ' .. connection.text) or '', style = 'status.err' },
  } } }
  local entries = {}
  for id, run in pairs((state.runs or {}).by_id or {}) do
    -- The core enum has no queued state. Never resurrect finished runs.
    if type(run) == 'table' and run.status == 'running' then
      entries[#entries + 1] = { id = tostring(id), run = run }
    end
  end
  table.sort(entries, function(a, b) return a.id < b.id end)
  local room = math.min(4, math.max(0, height - 2))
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
      local details = { '▶ running', name }
      if type(run.elapsed_ms) == 'number' then
        details[#details + 1] = math.floor(run.elapsed_ms / 1000) .. 's'
      end
      if type(run.usage) == 'table' then
        local tokens = (tonumber(run.usage.input_tokens) or 0)
          + (tonumber(run.usage.output_tokens) or 0)
        details[#details + 1] = tokens .. ' tokens'
      end
      if clean(run.activity) ~= '' then details[#details + 1] = clean(run.activity) end
      children[#children + 1] = line(table.concat(details, ' · '), width, 'status.info')
    end
  end
  return { kind = 'vstack', children = children }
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
  rb.ui.action.register('quiet.agents', function(ctx)
    local items = {}
    for id, run in pairs((ctx.state.runs or {}).by_id or {}) do
      if run.status == 'running' then
        items[#items + 1] = { label = clean(run.focus or run.label or run.agent_id or id),
          detail = 'Observe read-only · ' .. id, value = id }
      end
    end
    table.sort(items, function(a, b) return a.value < b.value end)
    if #items == 0 then return { kind = 'notice', text = 'No running agents' } end
    rb.ui.picker.open({ title = 'Observe agent', items = items, on_select = function(item)
      return { kind = 'ui_action', action = 'agent.observe.' .. item.value }
    end })
  end)
  rb.ui.action.register('quiet.mode_cycle', function(ctx)
    local permission = ctx.state.permission or {}
    local modes = permission.modes or {}
    for i, mode in ipairs(modes) do
      if mode.name == permission.current_mode then
        return ctx.ipc.request('SetPermissionMode', {
          session_id = ctx.session_id, mode = modes[i % #modes + 1].name,
        })
      end
    end
    -- Never guess the daemon's available modes or bypass its restrictions.
    return ctx.ipc.request('ListPermissionModes', { session_id = ctx.session_id })
  end)
  rb.ui.statusline.segment('quiet_hints', { render = function(state)
    local mode = (state.ui or {}).mode or 'insert'
    local parts = {}
    local cycle = rb.ui.keymap.lookup(mode, 'quiet.mode_cycle')[1]
    local agents = rb.ui.keymap.lookup(mode, 'quiet.agents')[1]
    if cycle then
      local permission = state.permission or {}
      local known = false
      for _, item in ipairs(permission.modes or {}) do
        if item.name == permission.current_mode then known = true end
      end
      parts[#parts + 1] = '(shift+tab' .. (known and ' to cycle)' or ' modes)')
    end
    if agents then parts[#parts + 1] = agents .. ' for agents' end
    return { text = table.concat(parts, ' · '), style = 'body.dim' }
  end })
  rb.ui.statusline.register('quiet-footer', { left = { 'permission_mode', 'quiet_hints', 'connection' },
    center = {}, right = {}, separator = ' · ' })
  -- patch replaces the entire panel spec, not just the supplied fields.
  rb.ui.panel.patch('statusline', { description = 'Permissions, shortcuts and live agents', render = M.footer })
  require('rb.ui.welcome').render = M.welcome
end
return M
