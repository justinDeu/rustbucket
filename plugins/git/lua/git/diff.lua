-- What `/diff` hands to git and what it makes of the answer. No process runs
-- here: the session half runs git and calls these.

local M = {}

-- Long options the command refuses, whatever the abbreviation git would
-- accept for them. `--output` writes a file, `--ext-diff` and `--textconv`
-- run programs the repository's own config names, and `--open-files-in-pager`
-- runs a pager.
local REFUSED = { "--output", "--ext-diff", "--textconv", "--open-files-in-pager" }

-- The option among `args` the command will not pass to git, or nil. Words
-- after `--` are paths and are never looked at.
function M.refused(args)
  for _, arg in ipairs(args) do
    if arg == "--" then
      return nil
    end
    local name = arg:match("^(%-%-[^=]+)")
    if name and #name >= 3 then
      for _, denied in ipairs(REFUSED) do
        if denied:sub(1, #name) == name or name:sub(1, #denied) == denied then
          return arg
        end
      end
    end
  end
  return nil
end

-- The arguments of the git run. The config and flags before the subcommand
-- keep a repository's own settings from running programs, and keep a
-- background read from taking the index lock a commit may want. With no
-- arguments of the user's, the diff is everything uncommitted: the work tree
-- against HEAD, or against the index in a repository with no commit yet.
function M.argv(args, has_head)
  local argv = {
    "-c",
    "core.fsmonitor=false",
    "--no-optional-locks",
    "--no-pager",
    "diff",
    "--no-ext-diff",
    "--no-textconv",
    "--no-color",
    "--stat",
    "--patch",
  }
  for _, arg in ipairs(args) do
    argv[#argv + 1] = arg
  end
  if #args == 0 and has_head then
    argv[#argv + 1] = "HEAD"
  end
  return argv
end

local REPLACEMENT = "\xEF\xBF\xBD"

-- Text the terminal and the channel can carry: invalid UTF-8 and control
-- characters become U+FFFD (a file's own escape sequence must not reach the
-- screen), a carriage return before a line end is dropped, and a tab stays.
function M.clean(text)
  text = text:gsub("\r\n", "\n")
  local out = {}
  local from = 1
  while from <= #text do
    local length, bad = utf8.len(text, from)
    if length then
      out[#out + 1] = text:sub(from)
      break
    end
    out[#out + 1] = text:sub(from, bad - 1)
    out[#out + 1] = REPLACEMENT
    from = bad + 1
  end
  text = table.concat(out)
  return (text:gsub("[%z\1-\8\11-\31\127]", REPLACEMENT))
end

-- `text` cut to at most `max` bytes at the end of a line. Returns the text
-- and whether it was cut. A first line longer than `max` is cut inside the
-- line, at a character boundary. `text` is valid UTF-8 (see `clean`).
function M.cap(text, max)
  if #text <= max then
    return text, false
  end
  local head = text:sub(1, max)
  if text:sub(max + 1, max + 1) == "\n" then
    return head, true
  end
  local cut = head:match("^(.*)\n")
  if cut then
    return cut, true
  end
  -- The cut may have fallen inside a character: keep what comes before it.
  local length, bad = utf8.len(head)
  if not length then
    head = head:sub(1, bad - 1)
  end
  return head, true
end

return M
