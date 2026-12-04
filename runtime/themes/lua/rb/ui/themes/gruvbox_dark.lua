-- Gruvbox Dark theme.
-- Palette: Gruvbox Dark, medium contrast, https://github.com/morhetz/gruvbox

rb.ui.theme.register("gruvbox-dark", {
  palette = {
    -- ground
    bg_dim       = "#121212",
    bg_alt       = "#1d2021",
    bg           = "#282828",
    bg_raised    = "#1d2021",
    bg_highlight = "#3c3836",
    selection_bg = "#504945",
    selection_fg = "#ebdbb2",
    border_dim   = "#3c3c37",
    border       = "#504945",
    fg_dim       = "#a89984",
    fg_alt       = "#d5c4a1",
    fg           = "#ebdbb2",
    cursor       = "#ebdbb2",
    -- hues
    red          = "#fb4934",
    orange       = "#fe8019",
    yellow       = "#fabd2f",
    green        = "#b8bb26",
    teal         = "#8ec07c",
    cyan         = "#8ec07c",
    blue         = "#83a598",
    purple       = "#d3869b",
    -- roles
    accent       = "blue",
    ok           = "green",
    warn         = "yellow",
    err          = "red",
    info         = "teal",
    -- tints
    ok_bg        = "#393a28",
    warn_bg      = "#524624",
    err_bg       = "#412c29",
    info_bg      = "#384637",
  },
})
