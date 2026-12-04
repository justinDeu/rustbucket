-- Formatters that ship with the component, as data in the shape of
-- `rb.opt.format.formatters`. Nothing uses one until `formatters_by_ft` names
-- it. `$FILENAME` and the other variables are substituted when it runs.

return {
  -- `rustfmt` with no file reads standard input and writes standard output.
  rustfmt = {
    command = "rustfmt",
    args = { "--edition", "2021" },
    stdin = true,
  },
  stylua = {
    command = "stylua",
    args = { "--search-parent-directories", "--stdin-filepath", "$FILENAME", "-" },
    stdin = true,
  },
  prettier = {
    command = "prettier",
    args = { "--stdin-filepath", "$FILENAME" },
    stdin = true,
  },
  ruff_format = {
    command = "ruff",
    args = { "format", "--stdin-filename", "$FILENAME", "-" },
    stdin = true,
  },
  gofmt = {
    command = "gofmt",
    args = {},
    stdin = true,
  },
}
