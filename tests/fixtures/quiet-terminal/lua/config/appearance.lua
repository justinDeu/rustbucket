-- UI-only executable hooks. Keep the shipped input/approval and tool renderers:
-- they carry review completeness, diffs, folding and streaming semantics.
local M = {}
local chrome = require('config.quiet_chrome')
function M.setup()
  local fg, dim, bg, edge, accent = '#e6e2dc', '#99948c', '#202020', '#57534e', '#d99a78'
  local styles = {
    body = { fg = fg }, ['body.dim'] = { fg = dim }, ['body.em'] = { fg = fg, bold = true },
    ['panel.transcript'] = { bg = bg, fg = fg },
    ['panel.empty'] = { bg = bg, fg = dim },
    ['panel.sidebar'] = { bg = bg, fg = dim },
    ['ui.transcript.user'] = { fg = fg, bold = true },
    ['ui.transcript.user.band'] = { bg = '#292724' },
    ['ui.transcript.assistant'] = { fg = accent, bold = true },
    ['ui.transcript.glyph'] = { fg = dim },
    ['ui.transcript.thinking'] = { fg = dim, italic = true },
    ['ui.transcript.gutter.cursor'] = { bg = fg, fg = bg },
    ['ui.transcript.cursor.line'] = { bg = '#302d29' },
    ['ui.input.border'] = { fg = edge }, ['ui.input.text'] = { fg = fg },
    ['ui.input.prompt'] = { fg = accent, bold = true },
    ['ui.input.cursor'] = { bg = fg, fg = bg },
    ['ui.tool.output'] = { bg = bg, border = edge },
    ['ui.tool.label']     = { fg = fg, bold = true },
    ['ui.tool.cmd']     = { fg = fg }, ['ui.tool.prompt'] = { fg = dim },
    ['ui.statusline.bg'] = { bg = bg, fg = dim },
    ['ui.statusline.sep'] = { fg = edge }, ['status.dim'] = { fg = dim },
    ['status.info'] = { fg = accent },
    ['ui.approval.border'] = { fg = '#d4b77a' },
    ['ui.approval.title'] = { fg = '#d4b77a', bold = true },
    ['ui.approval.summary'] = { fg = fg },
    ['ui.approval.command'] = { fg = fg, bold = true },
    ['ui.approval.body'] = { fg = dim }, ['ui.approval.path'] = { fg = accent },
    ['welcome.key'] = { fg = accent },
    ['ui.autocomplete.border'] = { fg = edge, bg = bg },
    ['ui.autocomplete.item'] = { fg = fg, bg = bg },
    ['ui.autocomplete.selected'] = { fg = fg, bg = '#40372f', bold = true },
    ['ui.autocomplete.description'] = { fg = dim, bg = bg },
    ['ui.autocomplete.selected.description'] = { fg = fg, bg = '#40372f' },
    ['ui.autocomplete.match'] = { fg = accent, bold = true },
    ['ui.autocomplete.selected.match'] = { fg = accent, bg = '#40372f', bold = true },
    ['markdown.code.inline'] = { fg = fg, bg = '#292724' },
    ['markdown.code.block'] = { bg = '#292724' },
    ['markdown.code'] = { fg = fg, bg = '#292724' },
    ['markdown.heading'] = { fg = accent, bold = true },
  }
  for _, mode in ipairs({ 'insert', 'normal', 'search', 'picker', 'visual' }) do
    styles['ui.statusline.mode.' .. mode] = { fg = dim, bg = bg, bold = true }
  end
  styles['ui.statusline.mode.approval'] = { fg = '#d4b77a', bg = bg, bold = true }
  for n = 1, 3 do styles['markdown.heading.' .. n] = { fg = accent, bold = true } end
  rb.ui.theme.register('quiet-terminal', {
    extends = 'rustbucket', palette = { bg = bg, fg = fg, bg_alt = bg, fg_dim = dim,
      border = edge, cursor = fg, selection_bg = '#40372f', selection_fg = fg },
    styles = styles,
  })
  rb.ui.layout.register('quiet-terminal', { root = { direction = 'vertical', children = {
    { panel = 'transcript', grow = 1, min_height = 5 },
    { panel = 'quiet_activity', height = 1 },
    { panel = 'input', height = 4 },
    -- Approval grows upward; the runtime suppresses this exact panel id.
    { panel = 'statusline', height = 3 },
  } } })
  rb.ui.layout.activate('quiet-terminal')
  chrome.setup()
  rb.ui.keymap.set('insert', '<C-l>', 'mouse.toggle', { desc = 'Toggle terminal selection / mouse capture' })
  rb.ui.keymap.set('insert', '<C-a>', 'input.move_start', { desc = 'Start of input line' })
  rb.ui.keymap.set('insert', '<C-e>', 'input.move_end', { desc = 'End of input line' })
  require('rb.ui.welcome').keys = {
    { 'enter', 'send / steer', action = 'input.submit' },
    { 'ctrl-j', 'new line', action = 'input.insert_newline' },
    { '/', 'commands' }, { '@', 'mention file' },
    { 'ctrl-p', 'command palette', action = 'command_palette' },
    { '/mode plan', 'plan first' }, { '/help', 'all commands' },
  }
end
return M
