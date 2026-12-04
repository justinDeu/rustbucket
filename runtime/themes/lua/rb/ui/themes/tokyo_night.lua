-- Tokyo Night theme.
-- Palette: Tokyo Night Storm, folke/tokyonight.nvim colors/storm.lua.

rb.ui.theme.register("tokyo-night", {
  palette = {
    -- ground
    bg_dim       = "#10121b",
    bg_alt       = "#1f2335",
    bg           = "#24283b",
    bg_raised    = "#1f2335",
    bg_highlight = "#292e42",
    selection_bg = "#2e3c64",
    selection_fg = "#c0caf5",
    border_dim   = "#373c52",
    border       = "#414868",
    fg_dim       = "#9199bd",
    fg_alt       = "#a9b1d6",
    fg           = "#c0caf5",
    cursor       = "#c0caf5",
    -- hues
    red          = "#f7768e",
    orange       = "#ff9e64",
    yellow       = "#e0af68",
    green        = "#9ece6a",
    teal         = "#73daca",
    cyan         = "#7dcfff",
    blue         = "#7aa2f7",
    purple       = "#bb9af7",
    -- roles
    accent       = "blue",
    ok           = "green",
    warn         = "yellow",
    err          = "red",
    info         = "cyan",
    -- tints
    ok_bg        = "#313a40",
    warn_bg      = "#4d4541",
    err_bg       = "#3b3144",
    info_bg      = "#364c65",
  },
})
