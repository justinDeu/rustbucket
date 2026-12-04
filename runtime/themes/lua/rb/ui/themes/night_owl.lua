-- Night Owl: Sarah Drasner's deep blue theme for night work.

rb.ui.theme.register("night-owl", {
  palette = {
    -- ground
    bg_dim       = "#010e1a",
    bg_alt       = "#01111d",
    bg           = "#011627",
    bg_raised    = "#0b2942",
    bg_highlight = "#0b253a",
    selection_bg = "#1d3b53",
    selection_fg = "#d6deeb",
    border_dim   = "#122d42",
    border       = "#234d70",
    fg_dim       = "#637777",
    fg_alt       = "#b2ccd6",
    fg           = "#d6deeb",
    cursor       = "#80a4c2",
    -- hues
    red          = "#ef5350",
    orange       = "#f78c6c",
    yellow       = "#ffeb95",
    green        = "#addb67",
    teal         = "#7fdbca",
    cyan         = "#21c7a8",
    blue         = "#82aaff",
    purple       = "#c792ea",
    -- roles
    accent       = "blue",
    ok           = "green",
    warn         = "yellow",
    err          = "red",
    info         = "teal",
    -- tints
    ok_bg        = "#0f2e26",
    warn_bg      = "#2b2a22",
    err_bg       = "#2d1726",
    info_bg      = "#0d2a3d",
  },
  styles = {
    ["syntax.string"] = { fg = "#ecc48d" },
  },
})
