-- Operator Mono Dark theme.
-- Matches the Ghostty "Operator Mono Dark" terminal palette.

rb.ui.theme.register("operator-mono-dark", {
  palette = {
    -- ground
    bg_dim       = "#0b0b0b",
    bg_alt       = "#1e1e1e",
    bg           = "#191919",
    bg_raised    = "#242424",
    bg_highlight = "#2a2a2a",
    selection_bg = "#19273b",
    selection_fg = "#dde5dc",
    border_dim   = "#373837",
    border       = "#4a4a4a",
    fg_dim       = "#9a9b99",
    fg_alt       = "#ced4cd",
    fg           = "#c3cac2",
    cursor       = "#fcdc08",
    -- hues
    red          = "#ca372d",
    orange       = "#d98e48",
    yellow       = "#d4d697",
    green        = "#83d0a2",
    teal         = "#72d5c6",
    cyan         = "#82eada",
    blue         = "#4387cf",
    purple       = "#b86cb4",
    -- roles
    accent       = "blue",
    ok           = "green",
    warn         = "yellow",
    err          = "red",
    info         = "teal",
    -- tints
    ok_bg        = "#1f2b22",
    warn_bg      = "#2b2a1f",
    err_bg       = "#2e1f1f",
    info_bg      = "#1d2b29",
  },
})
