-- Content-block renderers for plain text and thinking blocks.

rb.ui.renderer.register("content.text", {
  label = "Text",
  render = function(block, ctx)
    -- Assistant text is Markdown. The transcript passes the role and the
    -- width left for the content. Rows come back already wrapped to it
    -- (`wrapped`), so the panel splices them in as they are. Text over
    -- `rb.ui.markdown.max_bytes` stays plain, whether it streams or not.
    if type(ctx) == "table" and ctx.role == "assistant" and tonumber(ctx.width)
      and #(block.text or "") <= rb.ui.markdown.max_bytes then
      local stream = ctx.stream
      if type(stream) == "table" and stream.state then
        -- A growing text: lay out the tail only. The rows carry the panel's
        -- prefixes already, so the panel must not add them again.
        return {
          kind = "vstack",
          wrapped = true,
          prefixed = true,
          children = rb.ui.markdown.stream_rows(
            stream.state, block.text or "", tonumber(ctx.width), stream.first, stream.rest
          ),
        }
      end
      return {
        kind = "vstack",
        wrapped = true,
        children = rb.ui.markdown.rows(block.text or "", tonumber(ctx.width)),
      }
    end
    return {
      kind = "text",
      text  = block.text or "",
      style = "body",
    }
  end,
})

rb.ui.renderer.register("content.file_mention", {
  label = "File mention",
  render = function(block, ctx)
    -- Rendered as a tool-style connector line beneath the user's message:
    --   ⎿ Included path/to/file.rs (128 lines)
    -- One line per mentioned file.
    local path = block.path or "?"
    local lines = tonumber(block.line_count) or 0
    local detail = "(" .. tostring(lines) .. (lines == 1 and " line" or " lines")
    if block.truncated then
      detail = detail .. ", truncated"
    end
    detail = detail .. ")"
    return {
      kind = "line",
      spans = {
        { text = "  ⎿ ", style = "body.dim" },
        { text = "Included ", style = "body.dim" },
        { text = path, style = "body" },
        { text = " " .. detail, style = "body.dim" },
      },
    }
  end,
})

local function human_bytes(n)
  n = tonumber(n) or 0
  if n < 1024 then
    return string.format("%d B", n)
  elseif n < 1024 * 1024 then
    return string.format("%.0f KB", n / 1024)
  end
  return string.format("%.1f MB", n / (1024 * 1024))
end

-- The chip text of an image: `[Image #1]` for a paste, `[Image: path]` for a
-- file.
local function image_chip(image)
  local name = image.name
  if type(name) ~= "string" or name == "" then
    return "[Image]"
  end
  if name:sub(1, 7) == "Image #" then
    return "[" .. name .. "]"
  end
  return "[Image: " .. name .. "]"
end

-- An attached picture, as a connector line under what it belongs to: the
-- user's message, or the tool result that returned it. The transcript draws
-- the images of a result through this renderer too.
rb.ui.renderer.register("content.image", {
  label = "Image",
  render = function(block, ctx)
    local kind = tostring(block.media_type or ""):gsub("^image/", "")
    local detail = string.format(
      " %sx%s %s %s",
      tostring(block.width or "?"),
      tostring(block.height or "?"),
      kind,
      human_bytes(block.bytes)
    )
    return {
      kind = "line",
      spans = {
        { text = "  ⎿ ", style = "body.dim" },
        { text = image_chip(block), style = "body" },
        { text = detail, style = "body.dim" },
      },
    }
  end,
})

rb.ui.renderer.register("content.skill_invocation", {
  label = "Skill invocation",
  render = function(block, ctx)
    -- A slash-command the user invoked, shown compactly as they typed it:
    --   /fun-fact cats
    -- The expanded `prompt` the skill produced is intentionally not shown.
    local name = tostring(block.name or "")
    local args = tostring(block.args or "")
    local command = "/" .. name
    if args ~= "" then
      command = command .. " " .. args
    end
    return {
      kind = "line",
      spans = {
        { text = command, style = "ui.transcript.user" },
      },
    }
  end,
})

-- The last line of the thinking text that says something, whitespace
-- squeezed and the bold marks dropped: what the collapsed line previews.
-- Only the tail of the text is scanned, so a long stream costs the same.
local function latest_thinking_line(text)
  local stop = #text
  while stop > 0 do
    local from = stop
    while from > 0 and text:byte(from) ~= 10 do
      from = from - 1
    end
    local line = text:sub(from + 1, stop):gsub("%*%*", ""):gsub("%s+", " ")
    line = line:match("^ ?(.-) ?$")
    if line ~= "" then
      return line
    end
    stop = from - 1
  end
  return ""
end

rb.ui.renderer.register("content.thinking", {
  label = "Thinking",
  render = function(block, ctx)
    local thinking = block.text or block.thinking or ""
    if thinking:match("^%s*$") then
      return nil
    end

    -- The card's words are the thinking role's options
    -- (`rb.opt.ui.transcript.roles.thinking`), which the panel resolves with
    -- the message's vm and hands over in `ctx.thinking`; the defaults stand
    -- when a caller brings no ctx. The row prefix is the panel's decoration
    -- (`roles.thinking.prefix`, through the `transcript.role` hook), added
    -- around the card's rows, not drawn here.
    local opts = type(ctx) == "table" and type(ctx.thinking) == "table" and ctx.thinking or {}
    local label = type(opts.label) == "string" and opts.label or "thinking"
    local folded = type(opts.folded) == "string" and opts.folded or "Thinking"
    local open_glyph = type(opts.open_glyph) == "string" and opts.open_glyph or "▾"
    local closed_glyph = type(opts.closed_glyph) == "string" and opts.closed_glyph or "▸"

    -- Fold state from the transcript loop (ctx.fold). When foldable and
    -- collapsed (the default), show a single dim line: the label and a
    -- preview of the latest thinking; when open, show the full reasoning
    -- with a ▾ affordance header.
    local fold = type(ctx) == "table" and ctx.fold or nil
    local foldable = fold ~= nil and fold.foldable == true
    local open = (fold == nil) or (fold.open ~= false)

    if foldable and not open then
      -- One dim line: the label, then the start of the latest thinking text
      -- cut to the width the line has left.
      -- The default label is static. Count lines only for a custom format.
      local summary = folded
      if folded:find("%", 1, true) then
        local count = 0
        for _ in (thinking:gsub("%s+$", "") .. "\n"):gmatch("(.-)\n") do
          count = count + 1
        end
        local ok, formatted = pcall(string.format, folded, math.max(count, 1))
        if ok then summary = formatted end
      end
      local lead = closed_glyph .. " "
      local spans = {
        { text = lead, style = "ui.transcript.thinking" },
        { text = summary, style = "ui.transcript.thinking.label" },
      }
      local room = (type(ctx) == "table" and tonumber(ctx.width) or 0)
        - rb.ui.text.width(lead) - rb.ui.text.width(summary) - 2
      local preview = ""
      if room > 1 then
        if ctx.preview then
          preview = require("rb.ui.thinking_preview").frame(ctx.preview, thinking, room)
        else
          preview = require("rb.ui.thinking_preview").clip(ctx.excerpt or latest_thinking_line(thinking), room)
        end
      end
      if preview ~= "" then
        spans[#spans + 1] = { text = "  " .. preview, style = "ui.transcript.thinking" }
      end
      return {
        kind = "card",
        style = "ui.tool.output",
        children = { { kind = "line", spans = spans } },
      }
    end

    local title = foldable and (open_glyph .. " " .. label) or label
    return {
      kind = "card",
      style = "ui.tool.output",
      title = title,
      children = {
        {
          kind  = "text",
          text  = thinking,
          style = "ui.transcript.thinking",
        },
      },
    }
  end,
})
