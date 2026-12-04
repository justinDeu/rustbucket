-- Rose Pine theme.
-- Palette: Rose Pine main, https://rosepinetheme.com/palette
-- The palette has no green, blue or orange: foam stands for success and
-- info, iris for blue and magenta, rose for orange.

rb.ui.theme.register("rose-pine", {
  palette = {
    -- ground
    bg_dim       = "#0b0a10",
    bg_alt       = "#1f1d2e",
    bg           = "#191724",
    bg_raised    = "#1f1d2e",
    bg_highlight = "#21202e",
    selection_bg = "#403d52",
    selection_fg = "#e0def4",
    border_dim   = "#3c3a4c",
    border       = "#403d52",
    fg_dim       = "#908caa",
    fg_alt       = "#ebbcba",
    fg           = "#e0def4",
    cursor       = "#e0def4",
    -- hues
    red          = "#eb6f92",
    orange       = "#f6c177",
    yellow       = "#f6c177",
    green        = "#31748f",
    teal         = "#9ccfd8",
    cyan         = "#9ccfd8",
    blue         = "#31748f",
    purple       = "#c4a7e7",
    -- roles
    accent       = "purple",
    ok           = "teal",
    warn         = "orange",
    err          = "red",
    info         = "teal",
    -- tints
    ok_bg        = "#272b38",
    warn_bg      = "#534440",
    err_bg       = "#322231",
    info_bg      = "#3d4857",
  },
})
