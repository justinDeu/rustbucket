-- Catppuccin Mocha theme.
-- Palette: Catppuccin Mocha, https://github.com/catppuccin/palette

rb.ui.theme.register("catppuccin-mocha", {
  palette = {
    -- ground
    bg_dim       = "#0e0e15",
    bg_alt       = "#181825",
    bg           = "#1e1e2e",
    bg_raised    = "#181825",
    bg_highlight = "#313244",
    selection_bg = "#45475a",
    selection_fg = "#cdd6f4",
    border_dim   = "#333444",
    border       = "#45475a",
    fg_dim       = "#9399b2",
    fg_alt       = "#bac2de",
    fg           = "#cdd6f4",
    cursor       = "#f5e0dc",
    -- hues
    red          = "#f38ba8",
    orange       = "#fab387",
    yellow       = "#f9e2af",
    green        = "#a6e3a1",
    teal         = "#94e2d5",
    cyan         = "#89dceb",
    blue         = "#89b4fa",
    purple       = "#cba6f7",
    -- roles
    accent       = "blue",
    ok           = "green",
    warn         = "yellow",
    err          = "red",
    info         = "cyan",
    -- tints
    ok_bg        = "#2d343b",
    warn_bg      = "#4e4846",
    err_bg       = "#352a3b",
    info_bg      = "#334755",
  },
})
