-- Monokai theme.
-- Classic Monokai palette with Operator Mono Dark accents.

rb.ui.theme.register("monokai", {
  palette = {
    -- ground
    bg_dim       = "#12120f",
    bg_alt       = "#1e1f1c",
    bg           = "#272822",
    bg_raised    = "#31322b",
    bg_highlight = "#3e3d32",
    selection_bg = "#49483e",
    selection_fg = "#f8f8f2",
    border_dim   = "#3f403c",
    border       = "#3e3d32",
    fg_dim       = "#75715e",
    fg_alt       = "#f8f8f2",
    fg           = "#f8f8f2",
    cursor       = "#f8f8f0",
    -- hues
    red          = "#f92672",
    orange       = "#fd971f",
    yellow       = "#e6db74",
    green        = "#a6e22e",
    teal         = "#72d5c6",
    cyan         = "#66d9ef",
    blue         = "#66d9ef",
    purple       = "#ae81ff",
    -- roles
    accent       = "cyan",
    ok           = "green",
    warn         = "yellow",
    err          = "red",
    info         = "cyan",
    -- tints
    ok_bg        = "#2f3a1d",
    warn_bg      = "#4e4c31",
    err_bg       = "#3d1f2a",
    info_bg      = "#2f4c4f",
  },
})
