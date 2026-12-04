local M = {}
function M.setup()
  rb.ui.picker.configure({ border = 'none', padding = 2, title = 'row',
    width = 60, top = 25, margin = 1, dim_backdrop = true,
    query_prefix = '', query_border = 'none', show_help = true, show_icons = true, show_details = true,
    styles = { background = 'oc.picker', query = 'oc.picker', title = 'oc.heading', item = 'oc.picker',
      dim = 'oc.muted', selected = 'oc.selected', prompt = 'oc.mode', matched = 'oc.mode' },
  })
  -- Narrow viewports keep the layout's tile and float the sidebar as a
  -- window over the right edge instead.
  local SIDEBAR_FLOAT = 'opencode_sidebar_float'
  local function float_id()
    for _, w in ipairs(rb.ui.win.list()) do
      if w.name == SIDEBAR_FLOAT then return w.id end
    end
  end
  rb.ui.action.register('opencode.sidebar', function(ctx)
    local chrome = require('opencode.chrome')
    if ctx.state.observation then return end
    if chrome.viewport_width > 120 and not chrome.conversation_empty then
      chrome.sidebar_visible = not chrome.sidebar_visible
      return
    end
    local open = float_id()
    if open then rb.ui.win.close(open) return end
    rb.ui.win.open({ name = SIDEBAR_FLOAT, relative = 'editor', anchor = 'NE',
      width = 42, height = '100%', border = 'none', padding = 0, backdrop = 100,
      render = require('opencode.chrome').sidebar })
  end)
  local function child(ctx)
    local ids = {}
    for id, run in pairs((ctx.state.runs or {}).by_id or {}) do
      if run.status == 'running' then ids[#ids + 1] = id end
    end
    table.sort(ids)
    if ids[1] then return { kind = 'ui_action', action = 'agent.observe.' .. ids[1] } end
    return { kind = 'notice', text = 'No live child to observe.' }
  end
  rb.ui.action.register('opencode.child', function(ctx) return child(ctx) end)
  rb.ui.action.register('opencode.modes', function(ctx)
    rb.ui.picker.open({ title = 'Permission mode', items = {
      { label = 'Build', detail = 'Implement · shell and writes ask', value = 'build' },
      { label = 'Plan', detail = 'Read-only investigation · native plan workflow', value = 'plan' },
    }, on_select = function(item)
      return ctx.ipc.request('SetPermissionMode', { session_id = ctx.session_id, mode = item.value })
    end })
  end)
  rb.ui.action.register('opencode.themes', function()
    local items = {}
    for _, id in ipairs(rb.ui.theme.list()) do
      items[#items + 1] = { label = id, value = id }
    end
    rb.ui.picker.open({ title = 'Themes', items = items, on_select = function(item)
      rb.ui.theme.set_theme(item.value)
    end })
  end)
  local function cycle(ctx, reverse)
    local current = (ctx.state.permission or {}).current_mode
    local next_mode = current == 'build' and 'plan' or 'build'
    if current ~= 'build' and current ~= 'plan' and reverse then next_mode = 'plan' end
    -- Only the daemon acknowledgment changes the displayed mode. A rejected
    -- request leaves the editor, profile and grants untouched.
    return ctx.ipc.request('SetPermissionMode', { session_id = ctx.session_id, mode = next_mode })
  end
  rb.ui.action.register('opencode.mode-next', function(ctx) return cycle(ctx, false) end)
  rb.ui.action.register('opencode.mode-prev', function(ctx) return cycle(ctx, true) end)
  -- Only insert mode: never shadow approval, picker, search or editor controls.
  for key, action in pairs({
    ['<C-x> m'] = '/model', ['<C-x> t'] = 'opencode.themes',
    ['<C-x> l'] = 'open_session_picker', ['<C-x> n'] = 'open_new_session',
    ['<C-x> g'] = '/rewind',
    ['<C-x> e'] = 'input.edit', ['<C-x> b'] = 'opencode.sidebar',
    ['<C-x> a'] = 'opencode.modes', ['<C-x> s'] = '/usage',
    ['<C-x> <Down>'] = 'opencode.child', ['<C-x> <Up>'] = 'agents.leave',
    ['<C-x> <Right>'] = 'observation.next', ['<C-x> <Left>'] = 'observation.previous',
    ['<C-x> c'] = '/compact', ['<C-a>'] = 'input.move_start',
    ['<C-e>'] = 'input.move_end',
    ['<Tab>'] = 'opencode.mode-next', ['<S-BackTab>'] = 'opencode.mode-prev',
  }) do rb.ui.keymap.set('insert', key, action) end
  for key, action in pairs({
    ['<C-x> <Right>'] = 'observation.next', ['<C-x> <Left>'] = 'observation.previous',
    ['<C-x> <Up>'] = 'observation.parent',
  }) do rb.ui.keymap.set('observation', key, action) end
  -- Native completion consumes Tab/BackTab before this insert fallback.
  -- Ctrl-C remains cancellation, rather than making a pending approval exit.
end
return M
