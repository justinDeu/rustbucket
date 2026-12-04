-- Nord theme.
-- Palette: Nord, https://www.nordtheme.com/docs/colors-and-palettes
-- Nord has no readable neutral between nord3 and nord4, so dim text and
-- comments are nord4 mixed into nord0. Cards and code sit on nord0
-- darkened by a fifth: nord1 leaves the frost accents under 4 to 1.

rb.ui.theme.register("nord", {
  palette = {
    -- ground
    bg_dim       = "#15171d",
    bg_alt       = "#252a33",
    bg           = "#2e3440",
    bg_raised    = "#252a33",
    bg_highlight = "#3b4252",
    selection_bg = "#434c5e",
    selection_fg = "#eceff4",
    border_dim   = "#40454e",
    border       = "#4c566a",
    fg_dim       = "#a2a8b3",
    fg_alt       = "#8fbcbb",
    fg           = "#d8dee9",
    cursor       = "#d8dee9",
    -- hues
    red          = "#bf616a",
    orange       = "#d08770",
    yellow       = "#ebcb8b",
    green        = "#a3be8c",
    teal         = "#8fbcbb",
    cyan         = "#88c0d0",
    blue         = "#81a1c1",
    purple       = "#b48ead",
    -- roles
    accent       = "blue",
    ok           = "green",
    warn         = "yellow",
    err          = "red",
    info         = "cyan",
    -- tints
    ok_bg        = "#3c4549",
    warn_bg      = "#555148",
    err_bg       = "#423a46",
    info_bg      = "#3d4e59",
  },
})
