-- `core.instructions`: the AGENTS.md and CLAUDE.md files from the global one
-- in the config directory down to the working directory. Rust walks the
-- directories with the names and caps of `rb.opt.prompt`, keeps a file that
-- leads out of its directory out, and hands the files over as
-- `ctx.instructions`, most general first. This module says what they mean.

local M = {}

local function file_block(file)
  local lines = { '<instructions path="' .. file.path .. '">' }
  if file.content ~= "" then
    lines[#lines + 1] = file.content
  end
  if file.truncated then
    -- The model learns the text is incomplete and where the rest is.
    if file.content == "" then
      lines[#lines + 1] = "[omitted: the instruction files are over the size limit together, and "
        .. "the files closest to the working directory were kept first. Read this file if you need it.]"
    else
      lines[#lines + 1] = string.format(
        "[truncated: showing the first %d of %d bytes. Read the file for the rest.]",
        #file.content,
        file.size
      )
    end
  end
  lines[#lines + 1] = "</instructions>"
  return table.concat(lines, "\n")
end

-- The section's text for `files` under `preamble`, or nil when there are
-- none.
function M.render(files, preamble)
  if files == nil or #files == 0 then
    return nil
  end
  local parts = { preamble }
  for _, file in ipairs(files) do
    parts[#parts + 1] = file_block(file)
  end
  return table.concat(parts, "\n\n")
end

function M.install()
  -- Read while the component loads: the builder runs later, at assembly.
  local preamble = require("rb.prompt").text("instructions")
  rb.prompt.core("core.instructions", {
    build = function(ctx)
      return M.render(ctx.instructions, preamble)
    end,
  })
end

return M
