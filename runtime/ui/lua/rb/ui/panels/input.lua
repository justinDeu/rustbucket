-- Input panel — renders the text input field with cursor.
--
-- Supports multi-line input: each `\n` in the buffer starts a new visual row.
-- Long lines that exceed the available width are soft-wrapped so that all text
-- stays visible. The row containing the cursor is split into before/at/after
-- spans so the cursor cell can be styled. When the buffer has more rows than
-- fit in the viewport, the visible window scrolls vertically to keep the
-- cursor in view.
--
-- The wrap itself is rb.ui.input.layout, which runs natively and returns only
-- the rows in view. The buffer can hold a paste of several megabytes; wrapping
-- that here, every frame, would run past the render deadline.
--
-- The box is the `input` surface (runtime/doc/surfaces.md): the options of
-- `rb.opt.ui.input` with the state's entry under `states` merged over them,
-- and an `input.decorate` hook that may answer with a title, a footer, a
-- prompt or a border style. The wrap stays native and the vm the hook sees
-- leaves out the text, so typing decorates nothing: the hook runs when the
-- state of the box changes, not when the buffer does.

-- The options hand back the user's table over the file's defaults, and only
-- a top-level key revives a function: a nested one arrives as its parked
-- marker string. Read every field as its plain form, so a wrong shape never
-- breaks the box.
local M = {}

local function plain_string(value, fallback)
  if type(value) == "string" and not value:match("^function:%d+$") then
    return value
  end
  return fallback
end

local function plain_bool(value, fallback)
  if type(value) == "boolean" then return value end
  return fallback
end

local function plain_count(value, fallback)
  if type(value) == "number" then
    return math.max(0, math.min(16, math.floor(value)))
  end
  return fallback
end

-- One entry of `states`: the plain string of `key`, or nil when the entry
-- does not set it as one.
local function entry_string(entry, key)
  local value = entry[key]
  if type(value) == "string" and not value:match("^function:%d+$") then
    return value
  end
  return nil
end

-- The state of the box, the first that holds: dictation, search, observe
-- (a child's view is open, and the input talks to the child), queued (a turn
-- runs and messages wait behind it), busy, idle.
local function state_of(mode, observation, dictation, streaming, waiting_ms, waiting)
  if dictation and dictation.active then return "dictation" end
  if mode == "search" then return "search" end
  if observation then return "observe" end
  if waiting_ms ~= nil or streaming.tools_executing then
    return #waiting > 0 and "queued" or "busy"
  end
  return "idle"
end

-- Keep the query and position together even in layouts without a status line.
local function search_footer(vm, width)
  local keys = " n next  N back"
  local scope = vm.include_collapsed and "all" or "open"
  local detail = vm.state == "search" and ("^O thinking " .. scope) or "i edit"
  for _, hint in ipairs({ keys .. "   " .. detail, " n/N   " .. detail, keys, " n/N" }) do
    if rb.ui.text.width(hint) + 3 <= width then return hint .. " " end
  end
end

-- Only a live attachment is highlighted. An old prompt recalled from
-- history can have identical text without the bytes behind it.
local function append_text(spans, text, images)
  local from = 1
  if images then
    for first, number, after in text:gmatch("()%[Image #(%d+)%]()") do
      if images[number] then
        if first > from then
          spans[#spans + 1] = { text = text:sub(from, first - 1), style = "ui.input.text" }
        end
        spans[#spans + 1] = { text = text:sub(first, after - 1), style = "ui.input.image" }
        from = after
      end
    end
  end
  spans[#spans + 1] = { text = text:sub(from), style = "ui.input.text" }
end

rb.ui.surface.define("input", {
  version = 1,
  groups = { "border", "prompt", "text", "placeholder", "cursor", "title", "footer" },
  hooks = {
    -- The card of the box, keyed by its state. It may answer with a
    -- `title`, a `footer`, a `prompt` or a `border_style`; what it leaves
    -- out keeps the built-in's.
    decorate = { class = "card", keys = { "idle", "busy", "queued", "search", "dictation", "observe" } },
  },
})

-- A stale client is a property of this terminal, independent of the
-- transcript. Take one row above the box only while an update is pending.
local function config_hint(ctx)
  local width = (ctx.area or {}).width or 0
  for _, d in ipairs(ctx.state and ctx.state.diagnostics or {}) do
    if d.kind == "config_stale" then
      local label = d.message
      if rb.ui.text.width(label) + 1 > width then
        label = label:match("^/reload") and "/reload" or "/restart"
      end
      local cells = rb.ui.text.width(label)
      if cells <= width then
        return { kind = "line", align = "right", spans = {
          { text = label .. (cells < width and " " or ""), style = "status.warn" },
        } }
      end
    end
  end
end

rb.ui.panel.register("config_hint", {
  description = "How to apply a configuration change",
  prepare = function(ctx)
    local line = config_hint(ctx)
    return line and 1 or 0, function() return line or { kind = "spacer", height = 0 } end
  end,
  render = function(ctx)
    return config_hint(ctx) or { kind = "spacer", height = 0 }
  end,
})

rb.ui.panel.register("input", {
  description = "Text input field",

  render = function(ctx)
    local mode = ctx.mode or "insert"
    local area = ctx.area or {}
    local observation = ctx.state and ctx.state.observation

    -- Normal input mode
    local input = ctx.input or (ctx.state and ctx.state.input) or {}
    local text = input.text or ""
    M.visible_suggestion = nil
    if text ~= "" then M.suggestion = nil end
    local cursor = input.cursor_pos or input.cursor or #text
    -- A card holds the keys: typing goes there, so the box draws no cursor
    -- cell and places no terminal cursor.
    local cursor_style = ctx.card_has_keys and "ui.input.text" or "ui.input.cursor"

    local streaming = ctx.state and ctx.state.transcript
      and ctx.state.transcript.streaming or {}
    local waiting = ctx.state and ctx.state.transcript
      and ctx.state.transcript.queued_messages or {}
    local dictation = ctx.state and ctx.state.dictation
    local permission_mode = ctx.state and ctx.state.permission
      and ctx.state.permission.current_mode or nil
    local plan = permission_mode == "plan"
    local state = state_of(mode, observation, dictation, streaming,
      ctx.waiting_ms, waiting)

    -- The vm the option functions and the decorate hook see. It leaves out
    -- the text on purpose: typing changes nothing here, so it does not call
    -- the hook. The geometry fields of an overflowing box (`overflow`,
    -- `rows_total`, `cursor_row`) depend on the options and the wrap, so
    -- they join below, and an option function never sees them.
    local vm = {
      v = 1,
      state = state,
      plan = plan,
      mode = mode,
      empty = text == "",
      queued_count = #waiting,
      permission_mode = permission_mode,
    }
    local search = ctx.search or {}
    local committed = mode == "normal" and type(search.query) == "string" and search.query ~= ""
    if state == "search" or committed then
      -- The decoration cache follows the selected hit, without retaining
      -- a copy of the query or the list of matching messages.
      vm.reverse = search.reverse == true
      vm.include_collapsed = search.include_collapsed == true
      local count = tonumber(search.match_count) or 0
      if count > 0 then
        vm.search_position = string.format("[%d/%d]", (tonumber(search.current) or 0) + 1, count)
      elseif committed or text ~= "" then
        vm.search_position = (tonumber(search.earlier) or 0) > 0 and "[searching…]" or "[no matches]"
      end
    end
    if observation then
      vm.observe = {
        alias = observation.alias,
        ended = observation.ended == true,
      }
    end
    if dictation and dictation.active then
      vm.dictation = { phase = dictation.phase, error = dictation.error, spinner = dictation.spinner }
    end

    -- The options: the base first, then the state's entry over them, and
    -- `plan`'s over those.
    local opt = function(key)
      return rb.ui.surface.opt("input", key, vm)
    end
    local merged = {
      border = plain_string(opt("border"), "rounded"),
      prompt = plain_string(opt("prompt"), "\226\157\175"),
      footer_hints = plain_bool(opt("footer_hints"), true),
      footer_style = plain_string(opt("footer_style"), "ui.input.footer"),
      placeholder = plain_string(opt("placeholder"), ""),
    }
    local frame_raw = opt("frame")
    local frame = type(frame_raw) == "table" and frame_raw or {}
    local padding_raw = opt("padding")
    local padding_tbl = type(padding_raw) == "table" and padding_raw or {}
    local padding = {
      left = plain_count(padding_tbl.left, 0),
      right = plain_count(padding_tbl.right, 0),
      top = plain_count(padding_tbl.top, 0),
      bottom = plain_count(padding_tbl.bottom, 0),
    }
    local states = opt("states")
    local overlay = function(name)
      local entry = type(states) == "table" and states[name] or nil
      if type(entry) ~= "table" then return end
      for _, key in ipairs({ "border", "prompt", "title", "footer", "placeholder" }) do
        local value = entry_string(entry, key)
        if value ~= nil then merged[key] = value end
      end
    end
    overlay(state)
    if plan then overlay("plan") end
    if state == "search" then
      if vm.reverse and merged.prompt == "/" then merged.prompt = "?" end
      if merged.placeholder == "" then
        merged.placeholder = vm.reverse and "reverse search" or "search"
      end
    end

    -- Content width: exclude both card borders, the one-cell prompt gutter,
    -- and one cell reserved for the block cursor. Without the cursor reserve,
    -- an exact-width line placed its synthetic cursor on the right border.
    local border = merged.border
    local custom = border == "custom"
    local plain = custom or border == "none"
    local panel_width = math.max(0, tonumber(area.width) or 40)
    local geometry = rb.ui.input.geometry(panel_width, {
      border = border, prompt = merged.prompt, footer_hints = merged.footer_hints,
      padding = padding, frame = frame,
    })
    local interior_width = math.max(0, panel_width - geometry.left - geometry.right)
    local prefix_width = geometry.prefix_width
    local content_width = geometry.content_width
    local total_height = math.max(0, tonumber(area.height) or 4)
    local viewport = math.max(0, total_height - geometry.top - geometry.bottom)

    -- The rows in view, centered on the cursor, and the cursor's row split
    -- around the cursor cell. A selection (`rb.ui.input.select`) highlights
    -- over the rows it touches, in place of the cursor split.
    local selection = input.selection
      and { start = input.selection.start, stop = input.selection.stop } or nil
    local view = rb.ui.input.layout(text, cursor, content_width, viewport, selection)
    -- Measurement remains the natural text height plus configured insets.
    -- Only a constrained, overflowing borderless view borrows a text row;
    -- changing the viewport reuses the native wrap cache, not the buffer scan.
    local warning_row = plain and view.total > viewport
      and geometry.top == 0 and geometry.bottom == 0
    if warning_row then
      viewport = math.max(0, viewport - 1)
      view = rb.ui.input.layout(text, cursor, content_width, viewport, selection)
    end
    -- Rows are hidden above or below: the vm says where the cursor is among
    -- them, so a hook can name it.
    if view.total > viewport then
      vm.overflow = true
      vm.rows_total = view.total
      vm.cursor_row = view.cursor.row
    end

    -- What the box says before any hook decorates it: the merged static
    -- entries first, and where they say nothing the dynamic ones — the
    -- phases of dictation, the child's alias, the cursor's row among hidden
    -- rows.
    local images
    if input.images and #input.images > 0 then
      images = {}
      for _, n in ipairs(input.images) do images[tostring(n)] = true end
    end
    local title, footer
    if state == "dictation" and vm.dictation then
      local d = vm.dictation
      local spinner = plain_string(d.spinner, "")
      if d.phase == "recording" then
        title = "\226\151\143 RECORDING"
        footer = " release to transcribe \194\183 speak now"
      elseif d.phase == "transcribing" then
        title = spinner .. " transcribing…"
        footer = " converting speech to text…"
      elseif d.phase == "refining" then
        title = spinner .. " refining…"
        footer = " cleaning up the transcript…"
      elseif d.phase == "error" then
        title = "\226\156\151 dictation error"
        footer = " " .. plain_string(d.error, "see /dictation doctor")
      end
    elseif state == "observe" and vm.observe then
      -- The agent on screen, in the box's top-left corner.
      if not images and panel_width >= 50 then
        footer = vm.observe.ended and " Enter resume · Esc main "
          or " Ctrl+C pause · Ctrl+Enter send now · Esc main "
      end
      local alias = vm.observe.alias
      title = " " .. (type(alias) == "string" and alias ~= "" and alias or "agent") .. " "
    end
    if images and not footer and panel_width >= 34 then
      footer = " Backspace removes an image "
    end
    local inline_count
    if state == "search" or committed then
      footer = search_footer(vm, panel_width)
      local position = vm.search_position
      if position then
        local room = panel_width - rb.ui.text.width(position) - 6
        if committed then
          local query = (vm.reverse and "?" or "/") .. search.query
          title = " " .. (room > 2 and (rb.ui.text.ellipsize(query, room) .. "  ") or "") .. position .. " "
        elseif view.total == 1 and view.cursor.col + rb.ui.text.width(position) + 3 <= content_width then
          -- Use spare cells only. Never rewrap a query as the number changes.
          inline_count = position
        else
          title = " " .. position .. " "
        end
      end
    elseif vm.overflow and (state == "idle" or state == "busy" or state == "queued") then
      title = string.format(" row %d/%d ", vm.cursor_row, vm.rows_total)
    end
    local builtin = {
      title = merged.title or title,
      footer = committed and footer or merged.footer or footer,
      prompt = merged.prompt,
      border_style = "ui.input.border+ui.input.border." .. state
        .. (plan and "+ui.input.border.plan" or ""),
    }

    -- The decorate hook. `false` draws nothing (a card with no box and no
    -- rows); what it leaves out keeps the built-in's, and `false` on one
    -- field clears it where the built-in has one.
    local decoration = rb.ui.hook.call("input.decorate", state, vm,
      function() return builtin end, panel_width)
    if decoration == false then
      return { kind = "card", border = "none", children = {} }
    end
    if type(decoration) ~= "table" then decoration = builtin end
    local pick = function(name, keep_empty)
      local value = decoration[name]
      if value == false then return nil end
      if type(value) == "string" and not value:match("^function:%d+$")
        and (keep_empty or value ~= "") then
        return value
      end
      value = builtin[name]
      if type(value) == "string" and (keep_empty or value ~= "") then
        return value
      end
      return nil
    end
    local card_title = pick("title")
    local footer_text = pick("footer")
    local border_style = pick("border_style")
    -- The prompt of the decoration, compacted when the gutter the geometry
    -- reserved cannot hold it: the merged prompt set the gutter's width.
    local prompt_text = pick("prompt", true)
    local prompt_prefix
    if prompt_text == nil or prompt_text == "" then
      prompt_prefix = ""
    elseif rb.ui.text.width(prompt_text) + 1 <= prefix_width then
      prompt_prefix = prompt_text
    else
      prompt_prefix = prefix_width > 0 and ">" or ""
    end
    local prompt_style = "ui.input.prompt+ui.input.prompt." .. state
      .. (plan and "+ui.input.prompt.plan" or "")

    local children = {}
    for _ = 1, padding.top do
      children[#children + 1] = { kind = "line", spans = {} }
    end
    for i, row_text in ipairs(view.rows) do
      if i > viewport then break end
      local v = view.first + i - 1
      local prefix_text = string.rep(" ", prefix_width)
      if v == 1 and prefix_width > 0 then
        prefix_text = prompt_prefix .. string.rep(" ",
          math.max(0, prefix_width - rb.ui.text.width(prompt_prefix)))
      end
      local prefix_style = (v == 1) and prompt_style or "ui.input.text"

      local hint = merged.placeholder
      if M.suggestion and state == "idle" and mode == "insert" and v == 1 and text == ""
        and not ctx.card_has_keys and content_width >= 16 then
        M.visible_suggestion = M.suggestion
        hint = "Tab  " .. M.suggestion
      end
      if text == "" and v == 1 and type(hint) == "string" and hint ~= "" then
        -- The cursor sits on the first letter of the hint, as in a text field.
        hint = rb.ui.text.ellipsize(hint, content_width)
        local first = utf8.offset(hint, 2) or (#hint + 1)
        children[#children + 1] = {
          kind = "line",
          spans = {
            { text = prefix_text, style = prefix_style },
            { text = hint:sub(1, first - 1),
              style = ctx.card_has_keys and "ui.input.placeholder" or cursor_style },
            { text = hint:sub(first), style = "ui.input.placeholder" },
          },
        }
      elseif view.spans then
        -- A selection is on screen: its pieces carry the row, the cursor
        -- cell included.
        local spans = { { text = prefix_text, style = prefix_style } }
        for _, piece in ipairs(view.spans[i] or {}) do
          spans[#spans + 1] = {
            text = piece.text,
            style = piece.sel and "ui.input.selection" or "ui.input.text",
          }
        end
        children[#children + 1] = { kind = "line", spans = spans }
      else
        local spans = { { text = prefix_text, style = prefix_style } }
        if v == view.cursor.row then
          append_text(spans, view.cursor.before, images)
          spans[#spans + 1] = { text = view.cursor.at, style = cursor_style }
          append_text(spans, view.cursor.after, images)
        else
          append_text(spans, row_text, images)
        end
        children[#children + 1] = { kind = "line", spans = spans }
      end
    end

    local area_x = tonumber(area.x) or 0
    local area_y = tonumber(area.y) or 0

    -- cursor_x / cursor_y place the terminal cursor. content_width is the
    -- wrap width: the runtime wraps to it when Up/Down move the cursor, so the
    -- cursor travels over the rows drawn here.
    local panel_state = { content_width = content_width }
    if not ctx.card_has_keys
      and interior_width > prefix_width + view.cursor.col and viewport > 0
      and view.cursor.row - view.first < viewport then
      panel_state.cursor_x = area_x + geometry.left + prefix_width + view.cursor.col
      panel_state.cursor_y = area_y + geometry.top + (warning_row and 1 or 0)
        + (view.cursor.row - view.first)
    end
    rb.ui.state.set_panel("input", panel_state)

    -- Hints give the footer its row; without one no footer draws, the
    -- hook's included, for the row it would draw in is not there.
    if not merged.footer_hints then footer_text = nil end
    -- Pad lines explicitly so custom edges and native cursor insets share the
    -- same cell geometry. No renderer wrapping or buffer scan occurs here.
    while #children < padding.top + viewport + padding.bottom do
      children[#children + 1] = { kind = "line", spans = {} }
    end
    local left = custom and plain_string(frame.left, "") or ""
    local right = custom and plain_string(frame.right, "") or ""
    for index, child in ipairs(children) do
      local spans = child.spans
      local used = 0
      for _, span in ipairs(spans) do used = used + rb.ui.text.width(span.text) end
      if inline_count and index == padding.top + 1 then
        local space = interior_width - used - rb.ui.text.width(inline_count) - 1
        if space > 0 then
          spans[#spans + 1] = { text = string.rep(" ", space) }
          spans[#spans + 1] = { text = inline_count, style = "ui.input.title" }
          used = interior_width - 1
        end
      end
      table.insert(spans, 1, { text = left .. string.rep(" ", padding.left),
        style = plain_string(frame.style, "ui.input.text") })
      spans[#spans + 1] = { text = string.rep(" ", math.max(0, interior_width - used)
        + padding.right) .. right, style = plain_string(frame.style, "ui.input.text") }
    end
    if plain then
      local function edge(glyph, label, style)
        local cells = rb.ui.text.width(glyph or "")
        local text = cells > 0 and string.rep(glyph, math.floor(panel_width / cells)) or ""
        if label then text = label end
        return { kind = "line", spans = { { text = text, style = style } } }
      end
      -- Overflow feedback is not a normal hint: use an existing edge or
      -- padding row even with hints disabled, otherwise borrow one only now.
      local warning = card_title
      if warning and rb.ui.text.width(warning) > panel_width then warning = "…" end
      if custom and plain_string(frame.top, "") ~= "" then
        table.insert(children, 1, edge(frame.top, warning, plain_string(frame.style, "ui.input.text")))
        warning = nil
      elseif warning and padding.top > 0 then
        children[1] = edge("", warning, "ui.input.prompt")
        warning = nil
      elseif warning_row then
        table.insert(children, 1, edge("", warning, "ui.input.prompt"))
        warning = nil
      end
      if warning and padding.bottom > 0 then
        children[#children] = edge("", warning, "ui.input.prompt")
        warning = nil
      end
      if geometry.bottom > padding.bottom then
        local label = warning and (warning .. (footer_text or "")) or footer_text
        children[#children + 1] = edge(custom and plain_string(frame.bottom, "") or "", label,
          label and merged.footer_style or plain_string(frame.style, "ui.input.text"))
      end
      -- No text fits: keep the warning in the actual area, not in a clipped
      -- bottom edge. The zero viewport above also suppresses the cursor.
      if card_title and viewport == 0 then
        children = total_height > 0 and { edge("",
          rb.ui.text.width(card_title) <= panel_width and card_title or "…",
          "ui.input.prompt") } or {}
      end
      card_title = nil
      footer_text = nil
    end
    return {
      kind        = "card",
      title       = card_title,
      title_style = "ui.input.title",
      footer      = footer_text,
      footer_style = merged.footer_style,
      style       = border_style,
      border      = custom and "none" or border,
      children    = children,
    }
  end,
})

return M
