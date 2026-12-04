-- Solarized Light theme.
-- Palette: Solarized, https://ethanschoonover.com/solarized/
-- Body text is base01, the emphasized tone: base00 is 4.1 to 1 on base3.
-- The accents are 3 to 4.3 to 1 on base3, which the palette fixes.

rb.ui.theme.register("solarized-light", {
  palette = {
    -- ground
    bg_dim       = "#dfd8c8",
    bg_alt       = "#f4eedb",
    bg           = "#fdf6e3",
    bg_raised    = "#f4eedb",
    bg_highlight = "#eee8d5",
    selection_bg = "#eee8d5",
    selection_fg = "#073642",
    border_dim   = "#dddbcc",
    border       = "#bdc3bb",
    fg_dim       = "#657b83",
    fg_alt       = "#586e75",
    fg           = "#586e75",
    cursor       = "#586e75",
    -- hues
    red          = "#dc322f",
    orange       = "#cb4b16",
    yellow       = "#b58900",
    green        = "#859900",
    teal         = "#2aa198",
    cyan         = "#2aa198",
    blue         = "#268bd2",
    purple       = "#6c71c4",
    -- roles
    accent       = "blue",
    ok           = "green",
    warn         = "yellow",
    err          = "red",
    info         = "teal",
    -- tints
    ok_bg        = "#f0ecca",
    warn_bg      = "#e9dcb4",
    err_bg       = "#fae4d3",
    info_bg      = "#d0e0cf",
  },
})
