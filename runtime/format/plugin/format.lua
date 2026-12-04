-- Formatters for the files the model edits. Two entry points share
-- `rb.format`: a `tool.result` hook that formats what an edit tool just wrote
-- when `format_after_edit` is on, and the `/format` command.
--
-- The hook keeps a list of the files the model edited (session state
-- `edited`) whether or not it formats, so `/format` with no path knows them.

local format = require("rb.format")

local EDITED = "edited"
local DIRS = "dirs"
local HOOK_BUDGET_S = 24

local function options()
  return format.options()
end

-- The session's directory and added roots. No call gives them to a command,
-- so the events that carry them leave them in the session's state.
local function remember_dirs(cwd, roots)
  local dirs = rb.session.state.get(DIRS) or {}
  if cwd and cwd ~= "" then
    dirs.cwd = cwd
  end
  if roots then
    dirs.roots = {}
    for i, root in ipairs(roots) do
      dirs.roots[i] = root
    end
  end
  rb.session.state.set(DIRS, dirs)
end

rb.on("roots.changed", function(ctx)
  remember_dirs(ctx.cwd, ctx.roots)
end)

local function shown(path, cwd)
  local rel = cwd and rb.path.relative(path, cwd)
  if rel and rel ~= "" and rel ~= ".." and rel:sub(1, 3) ~= "../" then
    return rel
  end
  return path
end

local function inside(path, dir)
  local rel = rb.path.relative(path, dir)
  return rel ~= nil and rel ~= ".." and rel:sub(1, 3) ~= "../"
end

local function record_edit(path)
  local edited = rb.session.state.get(EDITED) or {}
  for _, seen in ipairs(edited) do
    if seen == path then
      return
    end
  end
  edited[#edited + 1] = path
  rb.session.state.set(EDITED, edited)
end

rb.on("tool.result", function(ctx)
  if ctx.is_error then
    return nil
  end
  local paths = {}
  local seen = {}
  for _, resource in ipairs(ctx.resources or {}) do
    if resource.kind == "path" and resource.access == "write" and not seen[resource.path] then
      seen[resource.path] = true
      local path = resource.path
      if not rb.path.is_absolute(path) and ctx.cwd then
        path = rb.path.normalize(rb.path.join(ctx.cwd, path))
      end
      paths[#paths + 1] = path
      record_edit(path)
    end
  end
  if not options().format_after_edit then
    return nil
  end
  local notes = {}
  local changed = {}
  -- The hook's own timeout is 30 s: every formatter stops before it.
  local deadline = os.time() + HOOK_BUDGET_S
  for _, path in ipairs(paths) do
    local result = format.run(path, { cwd = ctx.cwd, deadline = deadline })
    local name = shown(path, ctx.cwd)
    if not result.ok then
      notes[#notes + 1] = string.format(
        "[format] %s failed on %s: %s. The file was left as it was.",
        result.formatter or "formatter",
        name,
        result.error
      )
    elseif result.changed then
      changed[#changed + 1] = string.format("formatted %s with %s", name, result.formatter)
    end
  end
  if #notes == 0 and #changed == 0 then
    return nil
  end
  local answer = {}
  if #notes > 0 then
    answer.append = table.concat(notes, "\n")
  end
  if #changed > 0 then
    answer.annotation = table.concat(changed, "\n")
  end
  return answer
end, {
  match = { "edit_file", "write_file" },
  id = "format.after_edit",
  timeout_ms = 30000,
  fields = { "is_error", "resources", "cwd" },
})

local function line_for(path, result, cwd)
  local name = shown(path, cwd)
  if not result.ok then
    return string.format("%s: failed: %s (%s)", name, result.error, result.formatter or "formatter")
  end
  if result.skipped == "no_formatter" then
    return string.format("%s: no formatter for %s", name, result.filetype or "this file type")
  end
  if result.skipped == "too_large" then
    return string.format("%s: skipped: over max_bytes", name)
  end
  if result.changed then
    return string.format("%s: formatted with %s", name, result.formatter)
  end
  return string.format("%s: unchanged", name)
end

rb.commands.register("format", {
  description = "Format a file, or the files the model edited in this session",
  arg_hint = "[path]",
  args = { { name = "path", description = "a file inside the workspace", complete = "files" } },
  run = function(ctx)
    local dirs = rb.session.state.get(DIRS) or {}
    -- A relative path resolves against the session's directory.
    local cwd = rb.fs.realpath(".")
    if not cwd then
      ctx.reply("format: the session directory is unknown, so nothing was formatted")
      return
    end
    local targets = {}
    if ctx.raw and ctx.raw:match("%S") then
      local given = ctx.args[1] or ctx.raw
      local path = rb.path.normalize(rb.path.is_absolute(given) and given or rb.path.join(cwd, given))
      local ok = inside(path, cwd)
      for _, root in ipairs(dirs.roots or {}) do
        ok = ok or inside(path, root)
      end
      if not ok then
        ctx.reply(string.format("format: %s is outside the workspace", given))
        return
      end
      targets[1] = path
    else
      targets = rb.session.state.get(EDITED) or {}
      if #targets == 0 then
        ctx.reply("format: the model edited no files in this session. Name a path: /format <path>")
        return
      end
    end
    for _, path in ipairs(targets) do
      if not rb.fs.exists(path) then
        ctx.reply(string.format("%s: failed: no such file", shown(path, cwd)))
      else
        ctx.reply(line_for(path, format.run(path, { cwd = cwd }), cwd))
      end
    end
  end,
})
