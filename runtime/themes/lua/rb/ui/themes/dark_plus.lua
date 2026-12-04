-- Dark+: Visual Studio Code's default dark palette.

rb.ui.theme.register("dark-plus", {
  palette = {
    -- ground
    bg_dim       = "#141414",
    bg_alt       = "#181818",
    bg           = "#1e1e1e",
    bg_raised    = "#252526",
    bg_highlight = "#2a2d2e",
    selection_bg = "#264f78",
    selection_fg = "#d4d4d4",
    border_dim   = "#2b2b2b",
    border       = "#3c3c3c",
    fg_dim       = "#858585",
    fg_alt       = "#bbbbbb",
    fg           = "#d4d4d4",
    cursor       = "#aeafad",
    -- hues
    red          = "#f44747",
    orange       = "#ce9178",
    yellow       = "#dcdcaa",
    green        = "#6a9955",
    teal         = "#4ec9b0",
    cyan         = "#9cdcfe",
    blue         = "#569cd6",
    purple       = "#c586c0",
    -- roles
    accent       = "blue",
    ok           = "#89d185",
    warn         = "#cca700",
    err          = "red",
    info         = "cyan",
    -- tints
    ok_bg        = "#233023",
    warn_bg      = "#2f2b1f",
    err_bg       = "#3a2020",
    info_bg      = "#1d2c3a",
  },
  styles = {
    ["syntax.string"] = { fg = "orange" },
    ["syntax.comment"] = { fg = "green", italic = true },
    ["syntax.keyword"] = { fg = "blue" },
    ["syntax.type"] = { fg = "teal" },
    ["syntax.function"] = { fg = "yellow" },
    ["syntax.variable"] = { fg = "cyan" },
  },
})
