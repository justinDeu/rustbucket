-- Colors from OpenCode v1.19.3 packages/tui/src/theme/assets/opencode.json (dark).
local M = {}
function M.setup()
  local bg, panel, element = '#0a0a0a', '#141414', '#1e1e1e'
  local fg, muted, edge, primary = '#eeeeee', '#808080', '#484848', '#fab283'
  local styles = {
    body = { fg = fg }, ['body.dim'] = { fg = muted },
    ['body.em'] = { fg = fg, bold = true },
    ['panel.transcript'] = { fg = fg, bg = bg },
    ['panel.empty'] = { fg = muted, bg = bg },
    ['panel.sidebar'] = { fg = fg, bg = panel },
    ['ui.transcript.user'] = { fg = fg }, ['ui.transcript.user.band'] = { bg = panel },
    ['ui.transcript.assistant'] = { fg = primary }, ['ui.transcript.glyph'] = { fg = muted },
    ['ui.transcript.thinking'] = { fg = muted, italic = true },
    ['ui.input.border'] = { fg = primary, bg = panel },
    ['ui.input.text'] = { fg = fg, bg = panel }, ['ui.input.prompt'] = { fg = primary, bg = panel },
    ['ui.input.cursor'] = { fg = bg, bg = primary },
    ['ui.statusline.bg'] = { fg = muted, bg = panel },
    ['status.info'] = { fg = '#56b6c2' }, ['status.err'] = { fg = '#e06c75' },
    ['oc.mode'] = { fg = primary, bg = panel, bold = true },
    ['oc.model'] = { fg = fg, bg = panel }, ['oc.muted'] = { fg = muted, bg = panel },
    ['oc.heading'] = { fg = fg, bold = true, bg = panel },
    ['oc.picker'] = { fg = fg, bg = panel },
    ['oc.selected'] = { fg = bg, bg = primary },
    ['ui.tool.output'] = { bg = panel, border = edge },
    ['ui.tool.label']     = { fg = fg, bold = true }, ['ui.tool.cmd'] = { fg = fg },
    ['ui.tool.prompt']     = { fg = muted },
    ['diff.ins'] = { fg = '#4fd6be' }, ['diff.del'] = { fg = '#c53b53' },
    ['diff.ins.gutter'] = { fg = '#4fd6be' }, ['diff.del.gutter'] = { fg = '#c53b53' },
    ['ui.approval.border'] = { fg = '#f5a742', bg = panel },
    ['ui.approval.title'] = { fg = '#f5a742', bold = true },
    ['ui.approval.summary'] = { fg = fg }, ['ui.approval.command'] = { fg = fg },
    ['ui.approval.body'] = { fg = muted }, ['ui.approval.path'] = { fg = fg },
    ['ui.autocomplete.border'] = { bg = element, fg = edge },
    ['ui.autocomplete.item'] = { bg = element, fg = fg },
    ['ui.autocomplete.description'] = { bg = element, fg = muted },
    ['ui.autocomplete.selected'] = { bg = primary, fg = bg },
    ['ui.autocomplete.selected.description'] = { bg = primary, fg = bg },
    ['ui.autocomplete.match'] = { fg = primary },
    ['ui.autocomplete.selected.match'] = { bg = primary, fg = bg, bold = true },
    ['markdown.heading'] = { fg = '#9d7cd8', bold = true },
    ['markdown.code.inline'] = { fg = '#7fd88f', bg = panel },
    ['markdown.code.block'] = { bg = panel }, ['markdown.code'] = { fg = fg, bg = panel },
    ['markdown.link'] = { fg = primary }, ['welcome.key'] = { fg = primary },
  }
  for n = 1, 3 do styles['markdown.heading.' .. n] = styles['markdown.heading'] end
  rb.ui.theme.register('opencode-dark', {
    extends = 'rustbucket', palette = { bg = bg, fg = fg, bg_alt = panel, fg_dim = muted,
      border = edge, cursor = primary, selection_bg = primary, selection_fg = bg },
    styles = styles,
  })
  local light = {
    [bg] = '#ffffff', [panel] = '#fafafa', [element] = '#f5f5f5',
    [fg] = '#1a1a1a', [muted] = '#8a8a8a', [edge] = '#b8b8b8', [primary] = '#3b7dd8',
    ['#5c9cf5'] = '#7b5bb6', ['#9d7cd8'] = '#d68c27', ['#e06c75'] = '#d1383d',
    ['#f5a742'] = '#d68c27', ['#7fd88f'] = '#3d9a57', ['#56b6c2'] = '#318795',
    ['#4fd6be'] = '#1e725c',
  }
  local light_styles = {}
  for name, style in pairs(styles) do
    local copy = {}
    for key, value in pairs(style) do copy[key] = light[value] or value end
    light_styles[name] = copy
  end
  rb.ui.theme.register('opencode-light', {
    extends = 'one-light', palette = { bg = light[bg], fg = light[fg], bg_alt = light[panel],
      fg_dim = light[muted], border = light[edge], cursor = light[primary],
      selection_bg = light[primary], selection_fg = light[bg] }, styles = light_styles,
  })
end
return M
