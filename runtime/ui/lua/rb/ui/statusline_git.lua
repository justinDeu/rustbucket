-- The text of the `git` statusline segment: where the session's working
-- directory stands in its repository, from the daemon's status snapshot
-- (`state.status.git`, runtime/doc/ui.md "The git segment").
--
--   main                clean
--   main ●3             three files changed
--   main ●3 !1 ↑2 ↓1    one of them in conflict, two commits ahead, one behind
--   @1bce100 ●2 rebase  a detached head, with a rebase under way
--
-- The segment hands the line a list of forms, each smaller than the one
-- before. The line draws the first that fits its room, and a line too narrow
-- for the segment tries the next before it drops the segment:
--
--   1. the whole of it, with a branch name of up to 28 cells
--   2. the same, with a name of up to 18 cells
--   3. no counts, the two arrows as one mark, a name of up to 12 cells
--   4. the name (8 cells) and the marks that matter: the operation under way,
--      files in conflict, else the dirty mark
--   5. those marks alone
--   6. one `!`, when an operation or a conflict waits
--
-- An operation waiting for the user and files in conflict outlast everything
-- else in the segment, the branch name included. The segment itself outlasts
-- the folder segments, which the line drops before it.

local M = {}

-- How wide the branch name may be in each form.
local FORMS = {
  { name = 28, counts = true, op = 1 },
  { name = 18, counts = true, op = 2 },
  { name = 12, counts = false, op = 2, merge = true },
  { name = 8, essential = true, op = 2 },
  { essential = true, op = 2 },
  { alert = true },
}

local LABELS = {
  rebase = { "rebase", "rebase" },
  am = { "am", "am" },
  merge = { "merge", "merge" },
  cherry_pick = { "cherry-pick", "pick" },
  revert = { "revert", "revert" },
  bisect = { "bisect", "bisect" },
}

---A branch name cut to `cells`, keeping what tells branches apart. A name
---like `feat/long-name-here` keeps its `feat/` and the end of the rest, since
---a ticket number or a slug tends to sit at the end, and any other name loses
---its tail.
---@param name string
---@param cells integer
---@return string
function M.shorten(name, cells)
  local text = rb.ui.text
  if text.width(name) <= cells then
    return name
  end
  local prefix = name:match("^[^/]+/")
  if prefix and text.width(prefix) <= cells // 2 then
    return prefix .. text.ellipsize(name:sub(#prefix + 1), cells - text.width(prefix), true)
  end
  return text.ellipsize(name, cells)
end

local function count(value)
  local n = tonumber(value)
  return n and n > 0 and math.floor(n) or 0
end

-- What the head is called: the branch, or `@` and the short commit when no
-- branch holds it.
local function head_name(head)
  if type(head) ~= "table" then
    return nil
  end
  if head.kind == "detached" then
    return type(head.commit) == "string" and head.commit ~= "" and "@" .. head.commit or nil
  end
  return type(head.name) == "string" and head.name ~= "" and head.name or nil
end

---One form of the segment, as spans `{ text, style }`.
local function spans_of(git, name, form)
  local changes = type(git.changes) == "table" and git.changes or {}
  local conflicts = count(changes.conflicts)
  local files = math.max(0, count(changes.paths) - conflicts)
  local clean = files == 0 and conflicts == 0
  local label = LABELS[git.operation]
  local spans = {}
  -- `tight` sets a part against the one before it, with no space between.
  local function add(text, style, tight)
    local first = #spans == 0
    spans[#spans + 1] = { text = ((tight or first) and "" or " ") .. text, style = style }
  end

  if form.alert then
    -- All that is left of a line with no room: something waits for you.
    if conflicts > 0 then
      add("!", "ui.statusline.git.conflict")
    elseif label then
      add("!", "ui.statusline.git.op")
    end
    return spans
  end

  if form.name then
    -- A short commit is never cut: half of one tells nothing.
    local shown = (type(git.head) == "table" and git.head.kind == "detached") and name
      or M.shorten(name, form.name)
    add(shown, clean and "ui.statusline.git.clean" or "ui.statusline.git.branch")
  end

  local counts = form.counts
  if form.essential then
    -- The operation under way, files in conflict, else that the tree is dirty.
    if label then
      add(label[form.op], "ui.statusline.git.op")
    end
    if conflicts > 0 then
      add("!", "ui.statusline.git.conflict")
    end
    if not label and conflicts == 0 and files > 0 then
      add("●", "ui.statusline.git.dirty")
    end
  else
    if files > 0 then
      add("●" .. (counts and files or ""), "ui.statusline.git.dirty")
    end
    if conflicts > 0 then
      add("!" .. (counts and conflicts or ""), "ui.statusline.git.conflict")
    end
    local upstream = type(git.upstream) == "table" and git.upstream or {}
    local ahead, behind = count(upstream.ahead), count(upstream.behind)
    if ahead > 0 then
      add("↑" .. (counts and ahead or ""), "ui.statusline.git.ahead")
    end
    if behind > 0 then
      -- Without counts the two arrows are one mark, `↑↓`.
      add("↓" .. (counts and behind or ""), "ui.statusline.git.behind", form.merge and ahead > 0)
    end
    if label then
      add(label[form.op], "ui.statusline.git.op")
    end
    -- The last read failed: what shows is the one before it.
    if git.stale == true then
      add("?", "ui.statusline.git.stale")
    end
  end
  return spans
end

local function text_of(spans)
  local text = {}
  for i, span in ipairs(spans) do
    text[i] = span.text
  end
  return table.concat(text)
end

---Every form of the segment for a repository's state, the whole one first,
---each as a list of spans `{ text, style }`. A form that says what the one
---before it said is left out. `nil` when the state names no head.
---@param git table The daemon's `GitStatus`.
---@return table[][]?
function M.forms(git)
  local name = head_name(git.head)
  if not name then
    return nil
  end
  local forms, last = {}, nil
  for _, form in ipairs(FORMS) do
    local spans = spans_of(git, name, form)
    local text = text_of(spans)
    if #spans > 0 and text ~= last then
      forms[#forms + 1] = spans
      last = text
    end
  end
  return forms
end

---The segment's spans for a repository's state: its whole form.
---@param git table The daemon's `GitStatus`.
---@return table[]?
function M.spans(git)
  local forms = M.forms(git)
  return forms and forms[1]
end

local function node(spans)
  return { text = text_of(spans), style = "ui.statusline.git.branch", spans = spans }
end

---The segment's render: its whole form, and the smaller ones for the line to
---fall back to, from `state.status.git`. Nothing outside a repository and
---before the first read.
---@param state table
---@return table?
function M.render(state)
  local status = type(state) == "table" and state.status or nil
  local git = type(status) == "table" and status.git or nil
  if type(git) ~= "table" then
    return nil
  end
  local forms = M.forms(git)
  if not forms then
    return nil
  end
  local out = node(forms[1])
  -- Where the line has too little room, the folder goes before the branch:
  -- what state the repository is in matters more than where it is.
  out.outlasts = { "cwd", "cwd_path" }
  if #forms > 1 then
    out.forms = {}
    for i = 2, #forms do
      out.forms[#out.forms + 1] = node(forms[i])
    end
  end
  return out
end

return M
