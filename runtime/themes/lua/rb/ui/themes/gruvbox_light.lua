-- Gruvbox Light: the light gruvbox palette, its faded accents.

rb.ui.theme.register("gruvbox-light", {
  palette = {
    -- ground
    bg_dim       = "#ebdbb2",
    bg_alt       = "#f2e5bc",
    bg           = "#fbf1c7",
    bg_raised    = "#f2e5bc",
    bg_highlight = "#ebdbb2",
    selection_bg = "#d5c4a1",
    selection_fg = "#3c3836",
    border_dim   = "#e5d5ac",
    border       = "#d5c4a1",
    fg_dim       = "#928374",
    fg_alt       = "#504945",
    fg           = "#3c3836",
    cursor       = "#3c3836",
    -- hues
    red          = "#9d0006",
    orange       = "#af3a03",
    yellow       = "#b57614",
    green        = "#79740e",
    teal         = "#427b58",
    cyan         = "#427b58",
    blue         = "#076678",
    purple       = "#8f3f71",
    -- roles
    accent       = "blue",
    ok           = "green",
    warn         = "yellow",
    err          = "red",
    info         = "teal",
    -- tints
    ok_bg        = "#ebe5b8",
    warn_bg      = "#f4e1b0",
    err_bg       = "#f2d7c3",
    info_bg      = "#dde3d1",
  },
})
