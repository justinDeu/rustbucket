-- The file picker built-in (`@` in the input): the files of the working
-- directory, the MCP resources of the session and the entries the UI's
-- scripts register (`rb.ui.mention.register`), in one fixed list.
-- `rb.ui.pickers.open("file")` reaches this through the `picker.file`
-- surface, whose replacement (rb.ui.replace) takes the picker over; this
-- file registers the shipped one as the chain's built-in.
--
-- The list is built once, where the picker opens: the walk of the tree runs
-- in Rust (`rb.ui.files.scan`), and the query filters, ranks and highlights
-- the fixed list per keystroke in Rust too. The files and the MCP resources
-- are that fixed list, the one the picker opens with; the script entries are
-- a named group of it (`opts.group` of `rb.ui.picker.refresh`), replaced per
-- query through the picker's `on_query` and only when a source was
-- registered, so nothing rebuilds the fixed part per keystroke.
--
-- The query lives in the picker's own query line, with the `@` as its
-- prefix (`rb.opt.ui.picker.prompts.file`): what is typed no longer echoes
-- into the input, which keeps the `@` alone while the picker is open.
-- Enter replaces that `@` with `@path`; Esc and Ctrl-c leave the `@` as it
-- is; Backspace on an empty query closes the picker and takes the `@` back
-- out of the input.

local Pick = require("rb.ui.kit.pick")
local shared = require("rb.ui.pickers.shared")

local COLUMNS = { "path" }

-- The cells of one path entry, in the order the `columns` option names:
-- `path` (the whole label), `kind` (`file` or `resource`), `dir` (the
-- directory part) and `name` (the part after the last `/`). A name the
-- builder does not know draws an empty cell.
local function cells_of(columns, label, kind)
  local cells = {}
  local dir, name = label:match("^(.*/)([^/]*)$")
  dir, name = dir or "", name or label
  for _, column in ipairs(columns) do
    local cell = ""
    if column == "path" then
      cell = label
    elseif column == "kind" then
      cell = kind
    elseif column == "dir" then
      cell = dir
    elseif column == "name" then
      cell = name
    end
    cells[#cells + 1] = { text = cell }
  end
  return cells
end

-- The fixed part of the list, built once where the picker opens: the files,
-- then the MCP resources. `taken` answers whether a label is one of theirs,
-- so a script entry that shares it is dropped and a file keeps its own name.
local function build_fixed(paths, resources, columns)
  local items, taken = {}, {}
  for _, label in ipairs(paths) do
    taken[label] = true
    items[#items + 1] = {
      label = label,
      value = { path = label, kind = "file" },
      columns = cells_of(columns, label, "file"),
    }
  end
  for _, label in ipairs(resources) do
    if not taken[label] then
      taken[label] = true
      items[#items + 1] = {
        label = label,
        value = { path = label, kind = "resource" },
        columns = cells_of(columns, label, "resource"),
      }
    end
  end
  return items, taken
end

-- The script entries the registered sources gave for one query, as their own
-- group of the list: `taken` drops a label the fixed part already holds, and
-- a label another entry of the group already took. A script entry keeps its
-- label and `detail`, which is its own shape, not a path's.
local function build_mentions(entries, taken)
  local items, seen = {}, {}
  for _, entry in ipairs(entries) do
    if not taken[entry.label] and not seen[entry.label] then
      seen[entry.label] = true
      items[#items + 1] = {
        label = entry.label,
        detail = entry.detail,
        value = {
          path = entry.insert,
          kind = "script",
          source = entry.source,
        },
      }
    end
  end
  return items
end

-- Open the picker. `opts` is what `rb.ui.pickers.open` carried, its session
-- context filled by the host: `session_id`, `working_dir`, `trigger` (the
-- byte offset of the `@` in the input), `input` and `resources`.
local function open(opts)
  opts = opts or {}
  local columns = shared.opt("file", "columns") or COLUMNS
  local resources = opts.resources or {}

  -- What the registered sources add, for the query the picker holds now.
  local function collect(query)
    local live = rb.ui.input.get()
    return rb.ui.mention.collect(query, {
      session_id = opts.session_id,
      input = live and live.text or "",
      trigger = opts.trigger,
    })
  end

  -- The host walks the tree before the chain and hands it over as
  -- `opts.paths`, so the walk is not charged to this call's deadline. A
  -- direct `rb.ui.pickers.open("file")` with no paths walks it here: a
  -- session with no working directory scans nothing rather than failing
  -- the picker.
  local paths = opts.paths
  if type(paths) ~= "table" then
    local ok, scanned = pcall(rb.ui.files.scan)
    paths = ok and type(scanned) == "table" and scanned or {}
  end

  local mentions = rb.ui.mention.has_sources() and collect("") or {}
  if #paths == 0 and #resources == 0 and #mentions == 0 then
    -- Nothing to list: no picker, no window, and the chain stops here.
    return true
  end

  -- The fixed part is built once, here: the picker opens with it, and every
  -- later query replaces only the `mentions` group, so the files and the
  -- resources are never walked again in Lua per keystroke.
  local fixed, taken = build_fixed(paths, resources, columns)
  shared.drop_empty_columns(fixed, #columns)

  local state = { win = nil, columns = columns }

  -- Put the entries the sources gave for one query in their own group.
  local function show(entries)
    rb.ui.picker.refresh("file", build_mentions(entries, taken), { group = "mentions" })
    if state.win then
      state.win:redraw()
    end
  end

  local function refresh(query)
    show(rb.ui.mention.has_sources() and collect(query) or {})
  end

  -- Enter: replace the `@` at `trigger` with `@path`, cursor just past it.
  -- `trigger` is a 0-based byte offset, Lua's indices are 1-based, and only
  -- the `@` byte goes: the query never sat in the input.
  local function choose(item)
    local value = item and item.value or {}
    if value.path == nil or opts.trigger == nil then
      return
    end
    local live = rb.ui.input.get()
    local text = live and live.text or ""
    local at = math.min(opts.trigger + 1, #text + 1)
    local out = text:sub(1, at - 1) .. "@" .. value.path .. text:sub(at + 1)
    rb.ui.input.set(out, at + #value.path)
  end

  state.win = Pick.new({
    id = "file",
    title = shared.opt("file", "titles") or "Files",
    items = fixed,
    footer = shared.opt("file", "hints") ~= false,
    choose = "mention",
    cancel = "leave @",
    cancel_on_empty_backspace = true,
    on_query = rb.ui.mention.has_sources() and function(query)
      refresh(query)
    end or nil,
    on_select = choose,
    on_cancel = function(ctx)
      -- Backspace on the empty query takes the `@` back out; Esc and
      -- Ctrl-c leave it for the next try.
      if ctx and ctx.reason == "backspace" and opts.trigger ~= nil then
        local live = rb.ui.input.get()
        local text = live and live.text or ""
        local at = opts.trigger + 1
        if at >= 1 and at <= #text then
          rb.ui.input.set(text:sub(1, at - 1) .. text:sub(at + 1), at - 1)
        end
      end
    end,
  }):mount()

  -- The opening query's script entries, the ones `collect("")` above already
  -- gave, as the first replacement of their group: the fixed part is the
  -- list the picker opened with.
  if rb.ui.mention.has_sources() then
    show(mentions)
  end

  return true
end

require("rb.ui.pickers.shipped").file = open
