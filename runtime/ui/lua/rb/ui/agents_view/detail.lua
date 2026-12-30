-- The detail of one run in the `/agents` view: the facts as key and value
-- lines, a schema child's recorded result as a tree, and an isolated
-- child's changes against the workspace it started from. The `agents`
-- surface's `agents.detail` hook stands over `M.node`: the built-in the
-- hook chain ends in.

local agent_list = require("rb.ui.agent_list")
local visible = require("rb.ui.visible")
local text = rb.ui.kit.text

local M = {}

-- The most lines a result tree draws, and the most entries of one level.
local MAX_TREE_LINES, MAX_TREE_SIBLINGS = 24, 8

local function tokens_of(run)
  local usage = type(run.usage) == "table" and run.usage or nil
  if not usage then
    return nil
  end
  local total = tonumber(usage.total_tokens)
  if not total then
    total = (tonumber(usage.input_tokens) or 0) + (tonumber(usage.output_tokens) or 0)
  end
  return agent_list.format_tokens(total)
end

-- One badge of a run: its kind and the word the options give it.
local function badge_of(kind, words)
  local word = words and words[kind]
  if type(word) == "string" and word ~= "" then
    return { kind = kind, word = word }
  end
  return nil
end

---The badges of a run, in draw order: an isolated copy (`wt`), a fork, a
---schema run, and an isolated child whose changes no apply has taken.
---@param run table
---@param words table?
---@return table[]
function M.badges(run, words)
  local out = {}
  local function add(kind)
    local badge = badge_of(kind, words)
    if badge then
      out[#out + 1] = badge
    end
  end
  if run.isolation == "project_worktree" then
    add("project")
  elseif run.isolation then
    add("wt")
  end
  if run.fork then
    add("fork")
  end
  if run.schema then
    add("schema")
  end
  if run.isolation == "worktree" and type(run.changes) == "table" and not run.changes.applied then
    add("unapplied")
  end
  return out
end

---The fact lines of a run: agent, run id, focus, model, tokens, started,
---and the badge words.
---@param run table
---@param width integer
---@param words table?
---@return rb.ui.kit.Line[]
function M.facts(run, width, words)
  local id = visible(tostring(run.id or run.run_id or "?"))
  local project = run.isolation == "project_worktree"
  local name = project and ("rustbucket/" .. id) or id
  local fields = {
    { "agent", visible(tostring(run.agent_id or "?")) },
    { project and "branch" or "run", name .. (run.background == true and " · background" or "") },
  }
  if type(run.focus) == "string" and run.focus ~= "" then
    fields[#fields + 1] = { "focus", visible(run.focus) }
  end
  if type(run.model) == "string" and run.model ~= "" then
    fields[#fields + 1] = { "model", visible(run.model) }
  end
  if tokens_of(run) then
    fields[#fields + 1] = {
      "total",
      string.format(
        "%s in · %s out",
        agent_list.format_tokens(tonumber(run.usage.input_tokens) or 0) or "0",
        agent_list.format_tokens(tonumber(run.usage.output_tokens) or 0) or "0"
      ),
    }
  end
  if run.usage and tonumber(run.usage.cache_read_tokens) then
    fields[#fields + 1] = { "cached", (agent_list.format_tokens(run.usage.cache_read_tokens) or "0") .. " of input" }
  end
  if tonumber(run.started_at) then
    fields[#fields + 1] = { "started", os.date("%Y-%m-%d %H:%M:%S", tonumber(run.started_at)) }
  end
  local badges = M.badges(run, words)
  if #badges > 0 then
    local joined = {}
    for _, badge in ipairs(badges) do
      joined[#joined + 1] = badge.word
    end
    fields[#fields + 1] = { "kind", table.concat(joined, " "), style = "ui.agents.badge" }
  end
  return text.kv_lines(fields, { width = width, key_width = 8 })
end

-- One scalar as it draws in a tree, or nil when the value is not one. An
-- empty table draws inline (`{}`), not as a subtree of nothing.
local function scalar(value)
  if value == rb.json.null then
    return "null"
  end
  if type(value) == "string" then
    return visible(value)
  end
  if type(value) == "number" or type(value) == "boolean" then
    return tostring(value)
  end
  if type(value) == "table" and next(value) == nil then
    return "{}"
  end
  return nil
end

-- The spans of one tree level, guides like the kit's Tree draws: keys in
-- `ui.agents.result.key`, scalar leaves in `ui.agents.result.value`.
local function tree_spans(value, prefix, budget, out)
  if type(value) ~= "table" then
    out[#out + 1] = {
      { text = prefix, style = "ui.agents.indent" },
      { text = scalar(value) or tostring(value), style = "ui.agents.result.value" },
    }
    return
  end
  local keys = {}
  for key in pairs(value) do
    keys[#keys + 1] = key
  end
  if #keys == 0 then
    out[#out + 1] = {
      { text = prefix, style = "ui.agents.indent" },
      { text = "{}", style = "ui.agents.result.value" },
    }
    return
  end
  table.sort(keys, function(a, b)
    return tostring(a) < tostring(b)
  end)
  local more = #keys - MAX_TREE_SIBLINGS
  local count = math.min(#keys, MAX_TREE_SIBLINGS)
  for at, key in ipairs(keys) do
    if at > count or #out >= budget then
      break
    end
    local leaf = at == count and more <= 0
    local guide = leaf and "└ " or "├ "
    local key_span = { text = guide .. visible(tostring(key)), style = "ui.agents.result.key" }
    local child = value[key]
    local as_scalar = scalar(child)
    if as_scalar ~= nil then
      out[#out + 1] = {
        { text = prefix, style = "ui.agents.indent" },
        key_span,
        { text = ": " .. as_scalar, style = "ui.agents.result.value" },
      }
    elseif #out < budget - 1 then
      out[#out + 1] = { { text = prefix, style = "ui.agents.indent" }, key_span }
      tree_spans(child, prefix .. (leaf and "  " or "│ "), budget, out)
    end
  end
  if (#out >= budget or more > 0) and #out < budget then
    local left = math.max(more, 0) + (#out >= budget and 1 or 0)
    out[#out + 1] = {
      { text = prefix, style = "ui.agents.indent" },
      { text = string.format("└ … %d more", left), style = "ui.agents.indent" },
    }
  end
end

---A schema child's recorded result: the decoded tree when it decodes and
---`result_tree` is on, else the raw text clipped with `…`.
---@param run table
---@param width integer
---@param opts table
---@return rb.ui.kit.Line[]
function M.result(run, width, opts)
  local raw = type(run.result) == "string" and run.result or nil
  if not raw or raw == "" then
    return {}
  end
  if opts.result_tree ~= false then
    local ok, decoded = pcall(rb.json.decode, raw)
    if ok and type(decoded) == "table" then
      local spans = {}
      tree_spans(decoded, "", MAX_TREE_LINES, spans)
      local lines = {}
      for _, one in ipairs(spans) do
        lines[#lines + 1] = text.line(one)
      end
      return lines
    end
  end
  local clip = math.max(8, width - 10)
  return { text.line({
    { text = text.ellipsize(visible(raw), clip), style = "ui.agents.result.value" },
  }) }
end

-- One changed file as spans: the status letter, the path, the line counts.
local function file_spans(file, width)
  local letter = (file.status == "added" and "A")
    or (file.status == "removed" and "D")
    or "M"
  local counts = {}
  if tonumber(file.added) then
    counts[#counts + 1] = { text = "+" .. file.added, style = "ui.agents.change.added" }
  end
  if tonumber(file.removed) then
    counts[#counts + 1] = { text = "−" .. file.removed, style = "ui.agents.change.removed" }
  end
  if #counts == 0 then
    counts[#counts + 1] = { text = "·", style = "ui.agents.indent" }
  end
  local counts_width = 0
  for _, span in ipairs(counts) do
    counts_width = counts_width + text.width(span.text)
  end
  local room = math.max(8, width - counts_width - 6)
  local spans = {
    { text = "  " .. letter .. " ", style = "ui.agents.change.path" },
    { text = text.ellipsize(visible(tostring(file.path or "?")), room), style = "ui.agents.change.path" },
  }
  local used = 3 + text.width(spans[2].text)
  spans[#spans + 1] = { text = string.rep(" ", math.max(1, width - used - counts_width - 2)) }
  for _, span in ipairs(counts) do
    spans[#spans + 1] = span
  end
  return spans
end

---An isolated child's changes, as the view heard them from
---`ChildChangesListed`: one line per file, then what was skipped and what
---was left out.
---@param answer table?
---@param width integer
---@param opts table
---@return rb.ui.kit.Line[]
function M.changes(answer, width, opts)
  local out = {}
  if type(answer) ~= "table" then
    return out
  end
  local files = type(answer.files) == "table" and answer.files or {}
  local max = tonumber(opts.max_files) or 20
  local added, removed = 0, 0
  for _, file in ipairs(files) do
    added = added + (tonumber(file.added) or 0)
    removed = removed + (tonumber(file.removed) or 0)
  end
  local summary = { string.format("%d file%s", #files, #files == 1 and "" or "s") }
  if added > 0 or removed > 0 then
    summary[#summary + 1] = { text = string.format(" · +%d", added), style = "ui.agents.change.added" }
    summary[#summary + 1] = { text = string.format(" −%d", removed), style = "ui.agents.change.removed" }
  end
  if answer.applied == true then
    summary[#summary + 1] = { text = " · applied", style = "ui.ok" }
  end
  out[#out + 1] = text.line(summary)
  local shown = math.min(#files, max)
  for at, file in ipairs(files) do
    if at > shown then
      break
    end
    out[#out + 1] = text.line(file_spans(file, width))
  end
  local left = #files - shown
  if answer.truncated == true then
    left = left + 1
  end
  if left > 0 then
    out[#out + 1] = text.line({
      { text = string.format("  … %d more", left), style = "ui.agents.indent" },
    })
  end
  local skipped = type(answer.skipped) == "table" and answer.skipped or {}
  for _, entry in ipairs(skipped) do
    out[#out + 1] = text.line({
      { text = "  skipped " .. visible(tostring(entry.path or "?")) .. ": ", style = "ui.agents.indent" },
      { text = visible(tostring(entry.reason or "")), style = "ui.muted" },
    })
  end
  return out
end

---The whole detail of a run as one stack of lines — the built-in of the
---`agents.detail` hook.
---@param vm table
---@param ctx table
---@return table
function M.node(vm, ctx)
  local width = math.tointeger(ctx and ctx.width) or 80
  local opts = (ctx and ctx.opts and ctx.opts.detail) or {}
  local words = ctx and ctx.opts and ctx.opts.badges
  local run = vm.run
  local lines = M.facts(run, width, words)
  local result_lines = M.result(run, width, opts)
  if #result_lines > 0 then
    lines[#lines + 1] = text.rule(nil, { text = "result" })
    for _, line in ipairs(result_lines) do
      lines[#lines + 1] = line
    end
  end
  if run.isolation then
    local change_lines = M.changes(vm.changes, width, opts)
    if #change_lines > 0 then
      lines[#lines + 1] = text.rule(nil, { text = "changes" })
      for _, line in ipairs(change_lines) do
        lines[#lines + 1] = line
      end
    elseif vm.changes == nil then
      lines[#lines + 1] = text.line({
        { text = "changes ", style = "ui.agents.result.key" },
        { text = "…", style = "ui.agents.indent" },
      })
    end
  end
  return text.stack(lines)
end

return M
