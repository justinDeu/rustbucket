-- GitHub Light: GitHub's default light palette (Primer).

rb.ui.theme.register("github-light", {
  palette = {
    -- ground
    bg_dim       = "#eaeef2",
    bg_alt       = "#f6f8fa",
    bg           = "#ffffff",
    bg_raised    = "#f6f8fa",
    bg_highlight = "#eef1f4",
    selection_bg = "#cce5ff",
    selection_fg = "#1f2328",
    border_dim   = "#e7ebef",
    border       = "#d0d7de",
    fg_dim       = "#656d76",
    fg_alt       = "#424a53",
    fg           = "#1f2328",
    cursor       = "#0969da",
    -- hues
    red          = "#cf222e",
    orange       = "#bc4c00",
    yellow       = "#9a6700",
    green        = "#1a7f37",
    teal         = "#1b7c83",
    cyan         = "#0550ae",
    blue         = "#0969da",
    purple       = "#8250df",
    -- roles
    accent       = "blue",
    ok           = "green",
    warn         = "yellow",
    err          = "red",
    info         = "cyan",
    -- tints
    ok_bg        = "#dafbe1",
    warn_bg      = "#fff8c5",
    err_bg       = "#ffebe9",
    info_bg      = "#ddf4ff",
  },
})
