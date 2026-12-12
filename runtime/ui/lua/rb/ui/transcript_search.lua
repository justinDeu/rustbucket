-- Saved transcript search. Each request reads one bounded page. A result
-- belongs only to the window and request that asked for it.
local kit = rb.ui.kit
local text = kit.text
local show_controls = require("rb.ui.visible")
local M = {}
local sequence = 0

local function visible(s)
  return show_controls((tostring(s or ""):gsub("%s+", " ")))
end

local function preview(hit, query, width)
  local s = visible(hit.excerpt)
  local first, last = s:lower():find(query:lower(), 1, true)
  if not first then return text.wrap(s, width) end
  return text.wrap({
    text.span(s:sub(1, first - 1)),
    text.span(s:sub(first, last), "ui.accent"),
    text.span(s:sub(last + 1)),
  }, width)
end

local function show(query, dir, tools)
  local scope = dir and "This directory" or "All projects"
  local list = kit.List.new({ empty = "No matches" })
  local win, waiting, failure, next_page
  local page, pages = 1, { false }
  local stats = ""
  local function request(cursor)
    sequence = sequence + 1
    waiting = sequence
    failure, next_page = nil, nil
    win:redraw()
    rb.ui.ipc.send("SearchSessions", {
      request_id = waiting, directory = dir, query = query,
      include_tools = tools, cursor = cursor or nil,
    }, { claim_error = function(message)
      if win:is_mounted() then
        waiting, failure = nil, visible(message)
        win:redraw()
      end
    end })
  end

  local function older()
    if waiting or not next_page then return end
    page = page + 1
    pages[page] = next_page
    request(next_page)
  end
  local function newer()
    if waiting or page <= 1 then return end
    page = page - 1
    request(pages[page])
  end
  local function open()
    local item = list:selected()
    if not item or waiting or failure then return end
    win:unmount()
    rb.ui.session.resume(item.value.session_id, item.value.message_id)
  end

  win = kit.Win.new({
    name = "transcript_search",
    style = "float",
    width = "90%",
    max_width = 104,
    max_height = 12,
    title = "Search conversations",
    redraw = "manual",
    child = list,
    keys = {
      ["<CR>"] = { open, desc = "open" },
      n = { older, desc = "older" },
      p = { newer, desc = "newer" },
      gg = "first", G = "last",
    },
    ---@param ctx { area: { width: integer }?, state: table }
    render = function(_, ctx)
      local width = ctx.area and ctx.area.width or 80
      local labels = scope .. (tools and " + tools" or "")
      local heading = text.line({
        text.span(labels .. "   ", "ui.muted"),
        text.span(text.ellipsize(visible(query), math.max(1, width - #labels - 3)), "ui.accent"),
      })
      if waiting or failure then
        return kit.layout.col({ heading, text.line({
          text.span(failure or "Searching saved messages…", failure and "ui.warn" or "ui.muted"),
        }) })
      end
      local boxes = {
        heading,
        { child = list, size = { grow = 1 } },
        text.rule(width, { text = stats }),
      }
      local item = list:selected()
      if item then
        local hit = item.value
        local location = visible(hit.title) .. "  ·  " .. visible(hit.working_dir)
        boxes[#boxes + 1] = text.line({ text.span(text.ellipsize(location, width), "ui.muted") })
        for i, row in ipairs(preview(hit, query, width)) do
          if i > 3 then break end
          boxes[#boxes + 1] = row
        end
      end
      return kit.layout.col(boxes)
    end,
  }):mount()

  local scanned, skipped = 0, 0
  local listener = rb.ui.on("server.event", function(ctx)
    local event = ctx.payload or {}
    if not waiting or event.request_id ~= waiting then return end
    waiting = nil
    next_page = event.next
    scanned = scanned + event.scanned
    skipped = skipped + event.skipped
    local items = {}
    for i, hit in ipairs(event.hits or {}) do
      items[i] = {
        id = hit.session_id .. ":" .. hit.message_id,
        text = visible(hit.excerpt),
        hint = hit.role .. "  ·  " .. hit.turn,
        section = visible(hit.title),
        value = hit,
      }
    end
    if #items == 0 and next_page then
      -- Continue through empty pages. Closing the window stops the chain.
      return request(next_page)
    end
    list:set_items(items, 1)
    stats = string.format("%d %s  ·  %d %s", #items, #items == 1 and "match" or "matches",
      scanned, scanned == 1 and "session" or "sessions")
    if page > 1 or next_page then stats = "Page " .. page .. "  ·  " .. stats end
    if skipped > 0 then stats = stats .. "  ·  " .. skipped .. " skipped" end
    if next_page then stats = stats .. "  ·  more" end
    scanned, skipped = 0, 0
    win:update({ max_height = math.max(10, #items * 2 + 9) })
    win:redraw()
  end, { types = { "SessionSearchResults" } })
  win:on("close", function() listener:remove() end)
  request(nil)
end

function M.open(args, dir)
  local all, tools = false, false
  local query = args:match("^%s*(.-)%s*$")
  while true do
    local option, rest = query:match("^(%S+)%s*(.*)$")
    if option == "--all" then all = true
    elseif option == "--tools" then tools = true
    elseif option == "--" then query = rest; break
    else break end
    query = rest
  end
  if all then
    dir = nil
  elseif not dir or dir == "" then
    rb.ui.notify({ text = "No project directory. Use /search --all to search all projects.", level = "warn" })
    return
  end
  if query ~= "" then return show(query, dir, tools) end
  rb.ui.prompt({
    prompt = all and "Search all projects" or "Search this directory",
    placeholder = "Text in saved conversations",
  }, function(value)
    if value and value:find("%S") then show(value:match("^%s*(.-)%s*$"), dir, tools) end
  end)
end

return M
