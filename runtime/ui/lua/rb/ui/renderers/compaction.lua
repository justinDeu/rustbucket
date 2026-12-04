-- Compaction boundary: a divider across the transcript where the daemon
-- summarized the conversation, with the summary folded under it.
--
--   ── ◆ Conversation compacted · auto · 142k → 18k tokens · ▸ summary ─────
--
-- The panel passes ctx.fold (open or not) and ctx.width.

local function fmt_tokens(n)
  n = tonumber(n) or 0
  if n >= 1000000 then
    return string.format("%.1fM", n / 1000000)
  elseif n >= 1000 then
    return string.format("%dk", math.floor(n / 1000 + 0.5))
  end
  return tostring(math.floor(n))
end

local function text_width(text)
  local ok, len = pcall(utf8.len, text)
  if ok and len then
    return len
  end
  return #text
end

-- One divider row: drop stats from the end until the line fits, then rule off
-- the rest of the width.
local function fit_divider(label, stats, toggle, width)
  local lead = "── "
  local detail, used
  repeat
    detail = #stats > 0 and (" · " .. table.concat(stats, " · ")) or ""
    used = text_width(lead .. label .. detail .. toggle)
    if used + 2 <= width or #stats == 0 then
      break
    end
    stats[#stats] = nil
  until false
  local rule = string.rep("─", math.max(2, width - used))
  return {
    kind = "line",
    spans = {
      { text = lead, style = "body.dim" },
      { text = label, style = "ui.transcript.system" },
      { text = detail, style = "body.dim" },
      { text = toggle, style = "body.dim" },
      { text = rule, style = "body.dim" },
    },
  }
end

local TRIGGER_LABEL = {
  manual = nil,
  auto = "auto",
  overflow = "context full",
}

rb.ui.renderer.register("content.compaction", {
  label = "Compaction",
  render = function(block, ctx)
    local fold = type(ctx) == "table" and ctx.fold or nil
    local open = fold ~= nil and fold.open == true
    local width = (type(ctx) == "table" and tonumber(ctx.width)) or 80

    local stats = {}
    local trigger = TRIGGER_LABEL[tostring(block.trigger or "")]
    if trigger then
      stats[#stats + 1] = trigger
    end
    local before = tonumber(block.tokens_before) or 0
    local after = tonumber(block.tokens_after) or 0
    if before > 0 then
      stats[#stats + 1] = fmt_tokens(before) .. " → " .. fmt_tokens(after) .. " tokens"
    end
    local count = tonumber(block.summarized_messages) or 0
    if count > 0 then
      stats[#stats + 1] = count .. (count == 1 and " message" or " messages") .. " summarized"
    end

    local divider = fit_divider("◆ Conversation compacted", stats, open and " · ▾ summary " or " · ▸ summary ", width)
    if not open then
      return divider
    end

    local children = { divider }
    for line in (tostring(block.summary or "") .. "\n"):gmatch("(.-)\n") do
      local style = line:match("^%s*#") and "markdown.heading" or "body"
      children[#children + 1] = {
        kind = "line",
        spans = { { text = "  " .. line, style = style } },
      }
    end
    return { kind = "vstack", children = children }
  end,
})

-- Old tool outputs a compaction cleared instead of summarizing. The results
-- stay in the transcript above; the model reads a placeholder for each.
--
--   ── ◇ Old tool outputs cleared · 6 results · 75k → 21k tokens ───────────

rb.ui.renderer.register("content.outputs_cleared", {
  label = "Cleared outputs",
  render = function(block, ctx)
    local width = (type(ctx) == "table" and tonumber(ctx.width)) or 80
    local stats = {}
    local count = type(block.tool_use_ids) == "table" and #block.tool_use_ids or 0
    if count > 0 then
      stats[#stats + 1] = count .. (count == 1 and " result" or " results")
    end
    local before = tonumber(block.tokens_before) or 0
    local after = tonumber(block.tokens_after) or 0
    if before > 0 then
      stats[#stats + 1] = fmt_tokens(before) .. " → " .. fmt_tokens(after) .. " tokens"
    end
    return fit_divider("◇ Old tool outputs cleared", stats, " ", width)
  end,
})
