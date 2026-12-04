-- Every bundled theme registers at load. `rustbucket` goes first: the first
-- theme registered is the one in use until another is chosen.
require("rb.ui.themes.rustbucket")
require("rb.ui.themes.one_light")
require("rb.ui.themes.monokai")
require("rb.ui.themes.operator_mono_dark")
require("rb.ui.themes.catppuccin_mocha")
require("rb.ui.themes.tokyo_night")
require("rb.ui.themes.gruvbox_dark")
require("rb.ui.themes.rose_pine")
require("rb.ui.themes.nord")
require("rb.ui.themes.solarized_light")
require("rb.ui.themes.one_dark")
require("rb.ui.themes.monokai_spectrum")
require("rb.ui.themes.ayu_dark")
require("rb.ui.themes.ayu_mirage")
require("rb.ui.themes.github_dark")
require("rb.ui.themes.tomorrow_night")
require("rb.ui.themes.dark_plus")
require("rb.ui.themes.kanagawa_dragon")
require("rb.ui.themes.cobalt2")
require("rb.ui.themes.night_owl")
require("rb.ui.themes.oceanic_next")
require("rb.ui.themes.material_palenight")
require("rb.ui.themes.dracula")
require("rb.ui.themes.solarized_dark")
require("rb.ui.themes.everforest_dark")
require("rb.ui.themes.github_light")
require("rb.ui.themes.ayu_light")
require("rb.ui.themes.gruvbox_light")
require("rb.ui.themes.catppuccin_latte")

-- Setup uses init.lua plugin declarations. UI callbacks can choose another
-- theme afterward; explicit rb.opt.ui.theme fields apply last.
rb.plugin.setup(function(opts)
  if opts.default and rb.ui.theme.active() == "rustbucket" then
    rb.ui.theme.set_theme(opts.default)
  end
end)
