-- Providers and the startup permission mode are deliberately left unchanged.
require('opencode.options')
rb.permissions.register_mode('build', {
  label = 'Build',
  description = 'Implement the requested change; inspect first, verify the affected tests. '
    .. 'Shell and writes require approval; never widen scope without asking',
  default = 'ask', standing_allows = false,
  rules = { 'rule.allow-read-file', 'rule.allow-grep', 'rule.allow-glob',
    'rule.ask-path-scope', 'rule.ask-shell', 'rule.allow-exit-plan',
    'rule.allow-job-output', 'rule.allow-mcp-read-only', 'rule.ask-mcp-requires-user' },
})
-- The UI's own setup reads UI state, so it runs in the UI VM only.
if rb.vm.kind == 'ui' then
  require('opencode.theme').setup()
  require('opencode.chrome').setup()
  require('opencode.tools').setup()
  require('opencode.keys').setup()
end
