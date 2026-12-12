local M = { sidebar_visible = true, viewport_width = 0, conversation_empty = true }
local function clean(value)
  return type(value) == 'string' and value:gsub('%c', ' ') or ''
end
local function line(text, width, style, align)
  return { kind = 'line', align = align or 'left', spans = {
    { text = rb.ui.text.ellipsize(clean(text), math.max(0, width)), style = style or 'body.dim' },
  } }
end
function M.footer(ctx)
  if ctx.mode == 'approval' then return { kind = 'spacer', height = 0 } end
  local s, width = ctx.state or {}, ctx.area.width
  local permission = (s.permission or {}).current_mode or 'mode unknown'
  local model = (s.model or {}).current or (s.status or {}).model
  local provider = (s.provider or {}).current or (s.status or {}).provider
  local spans = { { text = '  ' .. clean(permission), style = 'oc.mode' } }
  if model then spans[#spans + 1] = { text = ' · ' .. clean(model), style = 'oc.model' } end
  if provider then spans[#spans + 1] = { text = ' ' .. clean(provider), style = 'oc.muted' } end
  local connection = rb.ui.statusline.segment_render('connection', s)
  if connection then spans[#spans + 1] = { text = ' · ' .. connection.text, style = 'status.err' } end
  return { kind = 'vstack', children = {
    { kind = 'line', spans = spans, style = 'ui.statusline.bg' },
    line('ctrl+x m models  ctrl+p commands', width, 'body.dim', 'right'),
  } }
end
function M.welcome(ctx)
  local width = ctx.area.width
  local rows = {}
  for _, text in ipairs({
    '█     █         █     █     █         █    ',
    '█▄▄   █   █  █  █▄▄   █▄▄   █   █  █  █▄▄  ',
    '█  █  █   █  █  █  █  █  █  █   █  █  █  █ ',
    '▀▀▀   ▀▀  ▀▀▀▀  ▀▀▀   ▀▀▀   ▀▀  ▀▀▀▀  ▀▀▀  ',
  }) do rows[#rows + 1] = line(text, width, 'body.em', 'center') end
  rows[#rows + 1] = { kind = 'spacer', height = 2 }
  return { kind = 'vstack', children = rows }
end
function M.sidebar(ctx)
  local s, width = ctx.state or {}, math.max(0, ctx.area.width - 4)
  local rows = { { kind = 'spacer', height = 1 } }
  local function add(text, style) rows[#rows + 1] = line('  ' .. clean(text), width + 2, style or 'oc.muted') end
  local session = s.session or {}
  local title = type(session.title) == 'table' and session.title.text or session.title
  add(title or 'Session', 'oc.heading')
  add('')
  add('Context', 'oc.heading')
  local usage = s.usage or {}
  if (usage.last_context_tokens or 0) > 0 then add(tostring(usage.last_context_tokens) .. ' tokens') end
  local context = (s.status or {}).context or {}
  if type(context.percent) == 'number' then add(string.format('%.0f%% used', context.percent)) end
  local cost = (s.status or {}).session_cost
  if type(cost) == 'number' then add(string.format('$%.4f spent', cost)) end
  -- Zero counters before the first response are not evidence of measured usage.
  if (usage.session_total_tokens or 0) > 0 then add(tostring(usage.session_total_tokens) .. ' session tokens') end
  add('')
  add('Permissions', 'oc.heading')
  add((s.permission or {}).current_mode or 'Unknown')
  local count = (s.runs or {}).active_count or 0
  if count > 0 then
    add('')
    add('Agents', 'oc.heading')
    add(tostring(count) .. ' running · /agents')
  end
  local servers = (s.mcp or {}).servers or {}
  if #servers > 0 then
    add('')
    add('MCP', 'oc.heading')
    for i = 1, math.min(#servers, 4) do
      local server = servers[i]
      add((server.name or server.id or 'Server') .. ' · ' .. (server.state or 'unknown'))
    end
    if #servers > 4 then add('… ' .. (#servers - 4) .. ' more · /mcp') end
  end
  local plugins = s.plugins or {}
  local todos = (plugins.todo or {}).items or {}
  if #todos > 0 then
    add('')
    add('Todo', 'oc.heading')
    for i = 1, math.min(#todos, 4) do
      local item = todos[i]
      local mark = item.status == 'completed' and '✓ ' or (item.status == 'in_progress' and '▶ ' or '○ ')
      add(mark .. (item.content or ''))
    end
    if #todos > 4 then add('… ' .. (#todos - 4) .. ' more') end
  end
  local git = (s.status or {}).git
  if type(git) == 'table' then
    add('')
    add('Repository', 'oc.heading')
    local head = git.head or {}
    add(head.name or head.commit or '')
    local changes = git.changes or {}
    for _, field in ipairs({ 'staged', 'unstaged', 'untracked', 'conflicts' }) do
      if type(changes[field]) == 'number' and changes[field] > 0 then
        add(tostring(changes[field]) .. ' ' .. field)
      end
    end
  end
  add('')
  add(s.working_dir or session.cwd or '', 'oc.muted')
  add('rustbucket', 'oc.heading')
  return { kind = 'card', border = 'none', style = 'panel.sidebar', children = rows }
end
function M.setup()
  rb.ui.panel.patch('statusline', { description = 'Model, real permissions and shortcuts', render = M.footer })
  rb.ui.panel.register('opencode_sidebar', { description = 'Session context', group = 'sidebar', render = M.sidebar })
  rb.ui.panel.register('opencode_home', { render = M.welcome })
  rb.ui.panel.register('opencode_home_above', {
    render = function() return { kind = 'spacer', height = 0 } end,
  })
  rb.ui.panel.register('opencode_home_below', { render = function(ctx)
    local s = ctx.state or {}
    local cwd = s.working_dir or (s.session or {}).cwd or ''
    return { kind = 'vstack', children = {
      { kind = 'spacer', height = math.max(0, ctx.area.height - 2) },
      line('Tip  /help lists commands', ctx.area.width, 'body.dim', 'center'),
      line(clean(cwd) .. '  rustbucket', ctx.area.width, 'body.dim', 'right'),
    } }
  end })
  local function composer()
    return { panel = 'input', height = 3, measure = [[function(s)
      return math.min(math.max(6, math.floor(s.viewport.height / 3)), s.input.visual_rows)
        + s.input.frame_rows
    end]] }
  end
  local function home()
    return { container = { direction = 'vertical', children = {
      { panel = 'opencode_home_above', grow = 1 },
      { panel = 'opencode_home', height = 7 }, composer(),
      { panel = 'statusline', height = 2 },
      { panel = 'opencode_home_below', grow = 1 },
    } }, max_width = 75, align_x = 'center' }
  end
  local function session()
    return { direction = 'horizontal', children = {
      { container = { direction = 'vertical', children = {
        -- Preserve the incremental renderer and its native anchor/fold state.
        { panel = 'transcript', grow = 1 }, composer(),
        { panel = 'statusline', height = 2 },
      } }, padding = 2, grow = 1 },
      { container = { panel = 'opencode_sidebar' }, width = 42,
        when = function(s)
          return s.viewport.width > 120 and M.sidebar_visible and not s.observation
        end },
    } }
  end
  rb.ui.layout.register('opencode', { root = { direction = 'vertical', children = {
    { container = home(), padding = 2, grow = 1,
      when = function(s)
        M.viewport_width, M.conversation_empty = s.viewport.width, s.conversation_empty
        return s.conversation_empty
      end },
    { container = session(), grow = 1,
      when = function(s) return not s.conversation_empty end },
  } } })
  rb.opt.ui.approval = {
    layout = 'horizontal', compact = true,
    labels = { once = 'Once', always = 'Always', deny = 'Reject' },
  }
  rb.ui.layout.activate('opencode')
  require('rb.ui.welcome').render = M.welcome
end
return M
