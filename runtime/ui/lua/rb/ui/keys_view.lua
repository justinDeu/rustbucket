-- `/keys`: every key somebody claimed, a tab per mode, with the action, the
-- holder and the claimants it shadows. Typing filters every tab at once.
--
-- `M.notice(mode)` gives the same listing as a transcript notice, for output
-- with no window (a script, a test, a log).
--
-- The filter field is a host `input` node (`kit.Input`): the host owns the
-- query and edits it in Rust, and every `change` filters the rows the window
-- built when it opened — one pass of `string.find` over them, no call into
-- the keymap. The window renders on open, on a key and on resize
-- (`redraw = "manual"`).

local M = {}

-- The text a row is matched against, lower case.
local function haystack(slot)
  local parts = { slot.mode, slot.key, slot.action or "(unset)", slot.owner or "", slot.desc or "", slot.context or "" }
  for _, lost in ipairs(slot.shadowed or {}) do
    parts[#parts + 1] = lost.owner or ""
    parts[#parts + 1] = lost.action or "(unset)"
  end
  return table.concat(parts, " "):lower()
end

---The rows of the listing: a row per binding, then a row per claimant it
---shadows. `wanted` keeps one mode.
---@param wanted string?
---@return table[] rows, string[] modes
function M.rows(wanted)
  local rows, modes, seen = {}, {}, {}
  for _, slot in ipairs(rb.ui.keymap.list()) do
    if not wanted or slot.mode == wanted then
      if not seen[slot.mode] then
        seen[slot.mode] = true
        modes[#modes + 1] = slot.mode
      end
      local action = slot.action or "(unset)"
      if slot.context then
        action = action .. "  in " .. slot.context
      end
      local row = {
        mode = slot.mode,
        key = slot.key,
        action = action,
        owner = slot.owner,
        desc = slot.desc or "",
        unset = slot.action == nil,
        match = haystack(slot),
        shadows = {},
      }
      for _, lost in ipairs(slot.shadowed or {}) do
        row.shadows[#row.shadows + 1] = {
          mode = slot.mode,
          key = "",
          action = "↳ " .. (lost.action or "(unset)"),
          owner = tostring(lost.owner),
          desc = "shadowed",
          shadow = true,
        }
      end
      rows[#rows + 1] = row
    end
  end
  return rows, modes
end

---The rows that match every word of `query`, each with its shadow rows.
---@param rows table[]
---@param query string
---@param mode string? Only this mode.
---@return table[] shown, integer bindings
function M.filter(rows, query, mode)
  local words = {}
  for word in query:lower():gmatch("%S+") do
    words[#words + 1] = word
  end
  local out, count = {}, 0
  for _, row in ipairs(rows) do
    if mode == nil or row.mode == mode then
      local ok = true
      for _, word in ipairs(words) do
        if not row.match:find(word, 1, true) then
          ok = false
          break
        end
      end
      if ok then
        count = count + 1
        out[#out + 1] = row
        for _, shadow in ipairs(row.shadows) do
          out[#out + 1] = shadow
        end
      end
    end
  end
  return out, count
end

---The listing as a transcript notice: a section per mode.
---@param wanted string?
---@return table
function M.notice(wanted)
  local sections, by_mode = {}, {}
  local rows = M.rows(wanted)
  for _, row in ipairs(rows) do
    local section = by_mode[row.mode]
    if not section then
      section = { title = row.mode, table = {} }
      by_mode[row.mode] = section
      sections[#sections + 1] = section
    end
    local desc = row.action .. "  " .. row.owner
    if row.desc ~= "" then
      desc = desc .. "  " .. row.desc
    end
    section.table[#section.table + 1] = { key = row.key, desc = desc }
    for _, shadow in ipairs(row.shadows) do
      section.table[#section.table + 1] = {
        key = "",
        desc = "shadowed: " .. shadow.owner .. "'s " .. (shadow.action:gsub("^↳ ", "")),
      }
    end
  end
  if #sections == 0 then
    return {
      kind = "notice",
      status = "warn",
      title = wanted and ("No keys in mode " .. wanted) or "No keys bound",
    }
  end
  return { kind = "notice", title = "Key bindings", sections = sections }
end

-- The widest cell of `key` over `rows`, at most `max`.
local function widest(rows, key, min, max)
  local text = rb.ui.kit.text
  local w = min
  for _, row in ipairs(rows) do
    w = math.max(w, text.width(row[key] or ""))
    for _, shadow in ipairs(row.shadows or {}) do
      w = math.max(w, text.width(shadow[key] or ""))
    end
  end
  return math.min(w, max)
end

-- The style of a row's action: the table's own row style, muted for a
-- shadow row and an emptied key. Accent stays a small mark elsewhere in the
-- UI, not a column of it.
local function action_style(row)
  if row.shadow or row.unset then
    return "ui.muted"
  end
  return nil
end

-- The columns: fixed widths from every row, so a filter does not make them jump.
local function columns(rows, with_mode)
  local out = {}
  if with_mode then
    out[#out + 1] = { key = "mode", title = "mode", width = widest(rows, "mode", 4, 14), style = "ui.muted" }
  end
  out[#out + 1] = { key = "key", title = "key", width = widest(rows, "key", 3, 18), style = "ui.key" }
  out[#out + 1] = { key = "action", title = "action", width = widest(rows, "action", 6, 30), style = action_style }
  out[#out + 1] = { key = "owner", title = "owner", width = widest(rows, "owner", 5, 20), style = "ui.muted" }
  out[#out + 1] = {
    key = "desc",
    title = "description",
    width = { grow = 1 },
    style = function(row)
      return row.shadow and "ui.warn" or nil
    end,
  }
  return out
end

-- Keys the filter field takes: a printable character always types, so these
-- only keep the footer and the help from listing what they used to do.
local TYPED = { "q", "j", "k", "h", "l", "gg", "G", "?", "<Space>" }

local open_view

---Open the view, on mode `wanted`'s tab when given.
---@param wanted string?
---@return rb.ui.kit.Win
function M.open(wanted)
  local kit = rb.ui.kit
  if open_view and open_view.win:is_mounted() then
    open_view.win:unmount()
  end
  local all_rows, modes = M.rows()
  local view = { query = "", rows = all_rows }
  local tab_defs = { { id = "", label = "all", mode = nil } }
  for _, mode in ipairs(modes) do
    tab_defs[#tab_defs + 1] = { id = mode, label = mode, mode = mode }
  end
  local tabs = {}
  for i, def in ipairs(tab_defs) do
    def.table = kit.Table.new({
      columns = columns(all_rows, def.mode == nil),
      empty = "No key matches",
    })
    tabs[i] = { id = def.id, label = def.label, component = def.table }
  end
  view.tabs = kit.Tabs.new({ tabs = tabs, active = wanted or "" })

  local function refilter()
    for _, def in ipairs(tab_defs) do
      local shown, count = M.filter(view.rows, view.query, def.mode)
      def.table:set_rows(shown)
      view.tabs:set_badge(def.id, view.query ~= "" and count or nil, "info")
    end
  end

  -- The filter field. The host edits the query and every `change` refilters.
  view.input = kit.Input.new({
    id = "filter",
    prompt = "/ ",
    placeholder = "filter keys",
    focus = true,
  })
  view.input:on("change", function(_, value)
    view.query = value
    refilter()
  end)

  -- Replace the query without a change event, as Esc and `<C-u>` do.
  local function set_query(value)
    view.input:set_value(value)
    view.query = value
    refilter()
  end

  refilter()

  local keys = {
    ["<Esc>"] = {
      function(ctx)
        if view.query ~= "" then
          set_query("")
          return nil
        end
        ctx.close()
      end,
      desc = "clear/close",
    },
    ["<Down>"] = { "next", desc = "scroll" },
    ["<Up>"] = { "prev", desc = "scroll" },
    ["<C-u>"] = function()
      set_query("")
    end,
  }
  for _, key in ipairs(TYPED) do
    keys[key] = false
  end
  for i = 1, 9 do
    keys[tostring(i)] = false
  end

  view.win = kit.Win.new({
    name = "keys",
    style = "float",
    title = "keys",
    redraw = "manual",
    child = kit.layout.col({
      { child = view.input, size = 1 },
      { child = view.tabs, size = { grow = 1 } },
    }),
    keys = keys,
  })
  view.win:on("close", function()
    if open_view == view then
      open_view = nil
    end
  end)
  open_view = view
  return view.win:mount()
end

return M
