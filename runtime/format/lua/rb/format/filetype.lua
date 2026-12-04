-- File type of a path, by extension. The names are the ones
-- `rb.opt.format.formatters_by_ft` keys on.

local M = {}

M.by_extension = {
  rs = "rust",
  lua = "lua",
  py = "python",
  pyi = "python",
  js = "javascript",
  mjs = "javascript",
  cjs = "javascript",
  jsx = "javascriptreact",
  ts = "typescript",
  mts = "typescript",
  cts = "typescript",
  tsx = "typescriptreact",
  json = "json",
  jsonc = "jsonc",
  md = "markdown",
  markdown = "markdown",
  css = "css",
  scss = "scss",
  html = "html",
  htm = "html",
  go = "go",
  sh = "sh",
  bash = "sh",
  zsh = "sh",
  toml = "toml",
  yaml = "yaml",
  yml = "yaml",
  c = "c",
  h = "c",
  cc = "cpp",
  cpp = "cpp",
  cxx = "cpp",
  hh = "cpp",
  hpp = "cpp",
  hxx = "cpp",
  java = "java",
  kt = "kotlin",
  rb = "ruby",
  zig = "zig",
  nix = "nix",
  sql = "sql",
}

-- The file type of `path`, or nil when its extension is not known.
function M.detect(path)
  local ext = rb.path.ext(path)
  if ext == "" then
    return nil
  end
  return M.by_extension[ext:lower()]
end

return M
