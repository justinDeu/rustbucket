require('config.options')
require('config.runtime')
-- Every lua/plugins/*.lua returns a spec or a list of specs.
rb.plugins.setup('plugins')

rb.providers.register('zai-coding')
rb.ui.keymap.set('insert', '<C-l>', 'mouse.toggle', { desc = 'Toggle mouse capture' })
