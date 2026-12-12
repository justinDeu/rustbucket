-- The approval card: the card a call asks the user to let it run, drawn as
-- rows the host paints in the card chrome (runtime/doc/surfaces.md,
-- "approval"). The rows are the card's own: what the call would do, where
-- it runs, why it asks, and the standing answer the `a` key gives — the
-- words a user reads before they authorize something, so the built-in here
-- is the same card the runtime drew before this surface existed.
--
-- The card is the `approval` surface: the options of `rb.opt.ui.approval`
-- and an `approval.render` hook that may redraw any of it. `M.builtin` is
-- what the host calls, through the hook wrapper, on the frames the card
-- changed — never per token. The vm (`rb.ui.approval.view`) is data: this
-- file answers with rows and never sends a decision; the answer path is
-- the host's (`rb.ui.approval.answer`), and what a card shows must never
-- decide what an answer means.

local diff = require("rb.ui.renderers.tools.diff")
local visible = require("rb.ui.visible")

local M = {}

-- The expanded card (`d`) shows every row of the body: the folded counts
-- are options (`folded_rows`, `diff_rows`), and the card scrolls (j/k) over
-- the rest. The host marks a card that holds more rows than it keeps.
local UNBOUNDED = math.huge

-- The cell that begins a row which continues the line above it, where a
-- new line would begin with blanks: a wrapped row cannot be mistaken for
-- a line of its own.
local CONTINUES = "↪"

-- The shipped labels and words, the fallback of every option read.
local DEFAULT_LABELS = {
  once = "approve",
  always = "always",
  deny = "deny",
  tell = "tell why",
  edit = "edit",
  details = "more",
}

local DEFAULT_TEXT = {
  batch = "%d of %d",
  child = "child: %s",
  more = "… %d more rows (d shows all)",
  outside = "outside workspace",
}

local BORDERS = {
  rounded = true,
  plain = true,
  double = true,
  thick = true,
  none = true,
}

local ORDER_PARTS = {
  where = true,
  body = true,
  reason = true,
  always = true,
  choices = true,
}

local DEFAULT_ORDER = { "where", "body", "reason", "always", "choices" }

-- ---------------------------------------------------------------------------
-- Plain forms
-- ---------------------------------------------------------------------------

local function plain_string(value, fallback)
  if type(value) == "string" and #value > 0 then
    return value
  end
  return fallback
end

local function plain_bool(value, fallback)
  if type(value) == "boolean" then return value end
  return fallback
end

local function plain_count(value, fallback, low, high)
  if type(value) == "number" then
    return math.max(low, math.min(high, math.floor(value)))
  end
  return fallback
end

-- One entry of a string map option (labels, text), read defensively.
local function map_string(map, key, fallback)
  if type(map) ~= "table" then
    return fallback
  end
  return plain_string(map[key], fallback)
end

-- `pattern` run through `string.format`, falling back to the shipped
-- format when the user's does not fit the arguments.
local function fmt(pattern, default, ...)
  local ok, out = pcall(string.format, pattern, ...)
  if ok and type(out) == "string" then
    return out
  end
  return string.format(default, ...)
end

-- A string argument of the call, whichever key it sits under.
local function str_arg(args, keys)
  for _, key in ipairs(keys) do
    local value = args[key]
    if type(value) == "string" then
      return value
    end
  end
  return nil
end

local function trim_empty(value)
  if type(value) ~= "string" then
    return nil
  end
  local trimmed = value:match("^%s*(.-)%s*$")
  return trimmed ~= "" and value or nil
end

-- `text` broken into rows of at most `width` cells for prose (a plan, a
-- reason): at spaces where it can, a word wider than a row broken by
-- cells, whitespace inside a row kept as it is. The wrap is Rust's.
local function wrap_plain(text, width)
  local out = {}
  local normalized = visible(tostring(text or "")):gsub("\r\n", "\n")
  for raw in (normalized .. "\n"):gmatch("(.-)\n") do
    for _, piece in ipairs(rb.ui.text.wrap_plain(raw, math.max(width, 1))) do
      out[#out + 1] = piece
    end
  end
  if #out == 0 then
    out[1] = ""
  end
  return out
end

-- `text` as rows of at most `room` cells, broken by cells wherever the row
-- is full, no whitespace dropped or collapsed: what the rows hold, joined,
-- is the text. A carriage return shows as `␍` (it would end a row, and a
-- hidden line break is not for a card to hide). Returns the rows of each
-- line of the text, as a list of lists.
local function wrap_exact(text, room)
  local lines = {}
  local normalized = visible(tostring(text or "")):gsub("\r", "␍")
  for raw in (normalized .. "\n"):gmatch("(.-)\n") do
    local pieces
    if not raw:find("\t", 1, true) and rb.ui.text.width(raw) <= room then
      pieces = { raw }
    else
      pieces = rb.ui.text.wrap_plain(raw, room, { mode = "char" })
    end
    lines[#lines + 1] = pieces
  end
  return lines
end

M.wrap_exact = wrap_exact

-- The rows of `text` shown exactly. `lead` is a list of spans the first
-- row begins with (its width is the gutter of every row); the rows that
-- begin another line of the text begin with blanks, a row that continues a
-- line begins with `CONTINUES`. `style` is the text's.
local function exact_rows(lead, text, style, width)
  local lead_width = 0
  for _, span in ipairs(lead) do
    lead_width = lead_width + rb.ui.text.width(span.text)
  end
  local room = math.max(width - lead_width, 8)
  local blank = string.rep(" ", lead_width)
  local cont = lead_width >= 1 and (CONTINUES .. string.rep(" ", lead_width - 1))
    or CONTINUES
  local rows = {}
  for at, pieces in ipairs(wrap_exact(text, room)) do
    for i, piece in ipairs(pieces) do
      local spans
      if at == 1 and i == 1 then
        spans = {}
        for _, span in ipairs(lead) do
          spans[#spans + 1] = span
        end
      elseif i == 1 then
        spans = { { text = blank, style = style } }
      else
        spans = { { text = cont, style = "ui.approval.more" } }
      end
      spans[#spans + 1] = { text = piece, style = style }
      rows[#rows + 1] = spans
    end
  end
  return rows
end

-- `text` cut to its first `limit` characters, no marker at the cut.
local function cut_chars(text, limit)
  local len = utf8.len(text)
  if len == nil then
    -- Not valid UTF-8: cut on bytes rather than guess at clusters.
    return text:sub(1, limit)
  end
  if len <= limit then
    return text
  end
  local cut = utf8.offset(text, limit + 1)
  return text:sub(1, cut - 1)
end

-- The host a URL names: the authority without its credentials, port or
-- trailing dot, lowercased. `nil` when the URL names none.
local function url_host(url)
  local rest = url:match("://(.*)") or url
  local authority = rest:match("^([^/?#]*)") or ""
  authority = authority:match("^.*@(.*)") or authority
  if authority:sub(1, 1) == "[" then
    -- An IPv6 literal: keep the brackets out of the name.
    authority = authority:match("^%[([^%]]+)") or authority
  else
    local host, port = authority:match("^(.*):([0-9]+)$")
    if host then
      authority = host
    end
  end
  authority = authority:gsub("%.+$", "")
  local lowered = authority:lower()
  if lowered == "" then
    return nil
  end
  return lowered
end

-- Whether a host is a DNS name (not an address, a literal or a bare
-- word): only a name has a www twin a redirect may reach.
local function host_is_name(host)
  return host ~= ""
    and host:find(".", 1, true) ~= nil
    and host:match("^%a") ~= nil
    and host:match("^[%w%.%-_]+$") ~= nil
end

-- A row of one span.
local function row(text, style)
  return { { text = text, style = style } }
end

-- A JSON encoding of a value. The daemon sends the args as JSON and sorts
-- object keys the same way, so this is the same text the native card
-- showed. A JSON `null` reaches Lua as nil and shows as `null`; a value
-- that cannot be encoded shows a marker, never nothing.
local function json_of(value)
  if value == nil then
    return "null"
  end
  local ok, encoded = pcall(rb.json.encode, value)
  if ok and type(encoded) == "string" then
    return encoded
  end
  return "‹value could not be shown›"
end

-- ---------------------------------------------------------------------------
-- The options
-- ---------------------------------------------------------------------------

-- The card's options as plain forms over the shipped defaults. A wrong
-- shape never breaks the card: the fallback is the shipped value. The
-- wrapper hands `ctx.opts` — the option file's defaults with the user's
-- `rb.opt.ui.approval` over them — so a direct call with no ctx draws the
-- shipped card too.
local function options_of(ctx)
  local set = type((ctx or {}).opts) == "table" and ctx.opts or {}
  local function opt(key)
    return set[key]
  end
  local order_raw = opt("order")
  local order = {}
  if type(order_raw) == "table" then
    for _, name in ipairs(order_raw) do
      if ORDER_PARTS[name] then
        order[#order + 1] = name
      end
    end
  end
  if #order == 0 then
    order = DEFAULT_ORDER
  end
  return {
    layout = plain_string(opt("layout"), "horizontal"),
    compact = plain_bool(opt("compact"), false),
    border = BORDERS[opt("border")] and opt("border") or "rounded",
    order = order,
    folded_rows = plain_count(opt("folded_rows"), 6, 1, 200),
    diff_rows = plain_count(opt("diff_rows"), 8, 1, 200),
    labels = function(key)
      return map_string(opt("labels"), key, DEFAULT_LABELS[key])
    end,
    text = function(key)
      return map_string(opt("text"), key, DEFAULT_TEXT[key])
    end,
  }
end

-- ---------------------------------------------------------------------------
-- The sections
-- ---------------------------------------------------------------------------

-- Where the call runs, and whether that is outside every workspace root.
local function section_where(vm, o)
  if not vm.where then
    return { row("(where: unknown)", "ui.approval.where") }
  end
  -- The end of the path stays: the budget cuts the front, so the row names
  -- the directory however long its parents are.
  local budget = math.max(o.wrap_width - 24, 8)
  local shown = rb.ui.text.ellipsize(visible(vm.where), budget, true)
  local spans = { { text = shown, style = "ui.approval.where" } }
  if vm.inside_workspace == false then
    spans[#spans + 1] = {
      text = "  ·  " .. o.text("outside"),
      style = "ui.approval.where.outside",
    }
  end
  return { spans }
end

-- What the call would do: the command wrapped, the first diff hunk with
-- the diff styles, the plan, or one row per argument. Returns the rows and
-- how many rows a folded card left out.
local function section_body(vm, o)
  local args = type(vm.args) == "table" and vm.args or {}
  local body_cap = vm.expanded and UNBOUNDED or o.folded_rows
  local diff_cap = vm.expanded and UNBOUNDED or o.diff_rows
  local tool = vm.tool
  if tool == "shell" then
    local command = str_arg(args, { "cmd", "command" })
    if not command then
      return { row("(no command)", "ui.err") }, 0
    end
    -- The command exactly as it runs: every cell of it, the whitespace
    -- included, broken by cells where the card is full.
    local wrapped = exact_rows({ { text = "  ", style = "ui.approval.command" } },
      command, "ui.approval.command", o.wrap_width)
    local rows = {}
    for at = 1, math.min(#wrapped, body_cap) do
      rows[#rows + 1] = wrapped[at]
    end
    -- A directory the model named: the same words run another repository's
    -- configuration there.
    local dir = trim_empty(args.workdir)
    if dir then
      for _, line in ipairs(exact_rows({ { text = "in ", style = "ui.approval.body" } },
        dir, "ui.approval.body", o.wrap_width)) do
        rows[#rows + 1] = line
      end
    end
    -- The engine judges the command, not the flag, so the card is where
    -- the person approving learns the command will outlive the turn.
    if args.run_in_background == true then
      rows[#rows + 1] = row(
        "background: runs detached and keeps going after this turn",
        "ui.approval.body")
    end
    return rows, math.max(0, #wrapped - body_cap)
  end
  if tool == "web_search" then
    local query = str_arg(args, { "query" }) or "(missing query)"
    local rows = exact_rows({ { text = "Send to Brave Search  ", style = "ui.approval.body" } },
      query, "ui.approval.command", o.wrap_width)
    local count = type(args.count) == "number" and args.count or 5
    rows[#rows + 1] = row("Up to " .. count .. (count == 1 and " result" or " results"), "ui.approval.body")
    if vm.grant then
      rows[#rows + 1] = row("A standing approval covers future searches.", "ui.approval.body")
    end
    return rows, 0
  end
  if tool == "web_fetch" then
    -- The address and the question, and what a session or project answer
    -- would cover — the host, not the tool.
    local url = str_arg(args, { "url" }) or "(unknown url)"
    local rows = exact_rows({ { text = "fetch ", style = "ui.approval.body" } },
      url, "ui.approval.path", o.wrap_width)
    local prompt = trim_empty(args.prompt)
    if prompt then
      for _, line in ipairs(exact_rows({ { text = "ask: ", style = "ui.approval.body" } },
        (prompt:gsub("%s+", " ")), "ui.approval.summary", o.wrap_width)) do
        rows[#rows + 1] = line
      end
    end
    local host = url_host(url)
    if host then
      rows[#rows + 1] = row(
        "session and project answers allow pages on " .. host .. " only",
        "ui.approval.body")
      -- The daemon follows a redirect between a name and its www twin
      -- without asking again. An address has no twin.
      if host_is_name(host) then
        local twin = host:match("^www%.(.*)") or ("www." .. host)
        rows[#rows + 1] = row(
          "a redirect between " .. host .. " and " .. twin .. " is followed",
          "ui.approval.body")
      end
    end
    return rows, 0
  end
  if tool == "edit_file" or tool == "write_file" then
    if vm.edited then
      -- The preview describes the arguments the model sent, and the user
      -- changed one: no diff is computed for the edit, so the card shows
      -- the arguments the call will run with, each in full.
      local rows = { row("arguments edited — no diff applies; the call runs with:", "ui.warn") }
      local names = {}
      for name in pairs(args) do
        names[#names + 1] = name
      end
      table.sort(names)
      for _, name in ipairs(names) do
        local value = args[name]
        if type(value) ~= "string" then
          value = json_of(value)
        end
        for _, line in ipairs(exact_rows(
          { { text = visible(name) .. ": ", style = "ui.approval.more" } },
          value, name == vm.editable and "ui.approval.command" or "ui.approval.summary",
          o.wrap_width)) do
          rows[#rows + 1] = line
        end
      end
      return rows, 0
    end
    if vm.preview then
      -- The shipped diff renderer, under the `rb.opt.ui.tool.diff` options
      -- the transcript's cards draw with.
      -- A preview that raises, or answers a shape the card cannot read,
      -- leaves the card up with the warning row: the call and the keys
      -- still stand, and the user is told the diff is not there.
      local ok, drawn = pcall(diff.approval_preview_rows, vm.preview.text, o.wrap_width, diff_cap)
      if ok and type(drawn) == "table" and type(drawn.rows) == "table" then
        local sound = true
        for _, spans in ipairs(drawn.rows) do
          sound = sound and type(spans) == "table"
        end
        if sound then
          return drawn.rows, tonumber(drawn.hidden) or 0
        end
      end
      return { row("no diff available — approving applies the change unseen", "ui.warn") }, 0
    end
    if vm.transcript_preview then
      return { row("the diff is on screen above, in the transcript", "ui.muted") }, 0
    end
    return { row("no diff available — approving applies the change unseen", "ui.warn") }, 0
  end
  if tool == "exit_plan" then
    local plan = str_arg(args, { "plan" })
    if not plan then
      return { row("(empty plan)", "ui.err") }, 0
    end
    local wrapped = wrap_plain(plan, o.wrap_width)
    local rows = {}
    for at = 1, math.min(#wrapped, body_cap) do
      rows[#rows + 1] = row(wrapped[at], "ui.approval.summary")
    end
    return rows, math.max(0, #wrapped - body_cap)
  end
  -- One row per top-level argument, sorted by name. Folded, a value is
  -- capped at 72 characters (`…` marks the cut); expanded, every character
  -- of it shows, wrapped under its name. The host sends each value as JSON
  -- text (`arg_text`), `null`s kept; a card built on a vm without it
  -- encodes `args` itself.
  local named = {}
  if type(vm.arg_text) == "table" then
    for _, entry in ipairs(vm.arg_text) do
      named[#named + 1] = { name = tostring(entry.name), json = tostring(entry.json) }
    end
  else
    local keys = {}
    for key in pairs(args) do
      keys[#keys + 1] = key
    end
    table.sort(keys)
    for _, key in ipairs(keys) do
      named[#named + 1] = { name = tostring(key), json = json_of(args[key]) }
    end
  end
  local rows = {}
  local shown = 0
  for at, entry in ipairs(named) do
    if at > body_cap then
      break
    end
    shown = at
    local label = { { text = visible(entry.name) .. ": ", style = "ui.approval.more" } }
    if vm.expanded then
      for _, line in ipairs(exact_rows(label, entry.json, "ui.approval.summary", o.wrap_width)) do
        rows[#rows + 1] = line
      end
    else
      -- Cut by cells to what the row holds, so the `…` is on the card and
      -- the row never runs past its edge.
      local room = math.max(math.min(72, o.wrap_width - rb.ui.text.width(label[1].text)), 8)
      rows[#rows + 1] = {
        label[1],
        { text = rb.ui.text.ellipsize(visible(entry.json), room), style = "ui.approval.summary" },
      }
    end
  end
  return rows, math.max(0, #named - shown)
end

-- ---------------------------------------------------------------------------
-- The auto review inset
-- ---------------------------------------------------------------------------
--
--   ▌ Auto review   ▐ deferred ▌              3s
--   ▌
--   ▌ The command sends data to a host you
--   ▌ did not name.
--   ▌
--   ▌
--   ▌ policy  shell command requires approval
--   ▌
--   ▌ gpt-5.6-sol · openai-chatgpt
--   ▌
--
-- A block of its own, from the vm's structured `auto_review` and never from
-- `reason`: a bar in the outcome's color on every row over a tint of it,
-- the outcome as a pill, the time on the right, the reviewer's sentence (or
-- what happened, when there is none) and who reviewed. Folded, the body
-- keeps three rows; `d` shows all of it.

-- The body rows of a folded card.
local REVIEW_BODY_ROWS = 3
-- The note rows of a folded card: the policy's reason beside the review's.
local REVIEW_NOTE_ROWS = 2

-- The tone of each outcome: the highlight family its bar, pill and tint use.
local REVIEW_TONE = {
  allowed = "ok",
  deferred = "warn",
  denied = "error",
  unavailable = "error",
  skipped = "muted",
  discarded = "muted",
}

local BAR = "▌"

-- How long the review took, compactly: `<1s`, `3s`, `1m 12s`.
local function review_time(ms)
  ms = tonumber(ms)
  if not ms then
    return nil
  end
  if ms < 1000 then
    return "<1s"
  end
  local seconds = math.floor(ms / 1000)
  if seconds < 60 then
    return seconds .. "s"
  end
  return string.format("%dm %ds", seconds // 60, seconds % 60)
end

-- What the body says: the reviewer's sentence, else the attempts when
-- several failed, else what happened.
local function review_body(review, outcome)
  local said = type(review.explanation) == "string" and review.explanation ~= ""
    and review.explanation or nil
  local cause = tostring(review.cause_text or review.cause or "")
  if outcome == "discarded" and said then
    return cause .. ". The reviewer had said: " .. said
  end
  if said then
    return said
  end
  local attempts = type(review.attempts) == "table" and review.attempts or {}
  if #attempts > 1 then
    local labels = {}
    for _, label in ipairs(attempts) do
      labels[#labels + 1] = tostring(label)
    end
    return #labels .. " attempts failed: " .. table.concat(labels, ", ")
  end
  return cause
end

local function review_rows(review, vm, o)
  local outcome = tostring(review.outcome or "")
  local tone = REVIEW_TONE[outcome] or "muted"
  local style = function(part)
    return "ui.approval.review." .. tone .. "." .. part
  end
  -- The inset sits where the command does, two cells in, and keeps the
  -- same margin on the right. The bar and a space lead every row, one
  -- tinted cell closes it.
  local width = math.max(o.wrap_width - 2, 8)
  local inner = math.max(width - 3, 4)
  local function inset(spans)
    local used = 0
    for _, span in ipairs(spans) do
      used = used + rb.ui.text.width(span.text)
    end
    local out = {
      { text = "  ", style = "ui.text" },
      { text = BAR, style = style("bar") },
      { text = " ", style = style("bg") },
    }
    for _, span in ipairs(spans) do
      out[#out + 1] = span
    end
    out[#out + 1] = { text = string.rep(" ", math.max(width - 2 - used, 0)), style = style("bg") }
    return out
  end

  local rows = {}
  -- The header: the title, the pill, the time on the right. The time goes
  -- first when the row is narrow, then the pill's caps.
  local title = "Auto review"
  local pill = " " .. outcome .. " "
  -- A skipped call was never reviewed: it has no time to show.
  local time = outcome ~= "skipped" and review_time(review.elapsed_ms) or nil
  local head = {
    { text = title, style = style("title") },
    { text = "   ", style = style("bg") },
    { text = "▐", style = style("bar") },
    { text = pill, style = style("pill") },
    { text = BAR, style = style("bar") },
  }
  local head_width = rb.ui.text.width(title) + 3 + rb.ui.text.width(pill) + 2
  if head_width > inner then
    -- Too narrow for the pill: the words alone, cut to the row.
    head = { { text = rb.ui.text.ellipsize(title .. " " .. outcome, inner), style = style("title") } }
    head_width = rb.ui.text.width(head[1].text)
  end
  if time and head_width + 2 + rb.ui.text.width(time) <= inner then
    head[#head + 1] = {
      text = string.rep(" ", inner - head_width - rb.ui.text.width(time)),
      style = style("bg"),
    }
    head[#head + 1] = { text = time, style = style("dim") }
  end
  rows[#rows + 1] = inset(head)
  rows[#rows + 1] = inset({})

  -- The rows of `text` wrapped to `room` cells, at most `cap` of them with
  -- `…` marking a cut.
  local function wrapped(text, room, cap)
    local lines = wrap_plain(text, room)
    local out = {}
    for at, line in ipairs(lines) do
      if at > cap then
        break
      end
      if at == cap and #lines > cap then
        local cut = rb.ui.text.ellipsize(line, math.max(room - 1, 1))
        line = cut == line and (line .. "…") or cut
      end
      out[#out + 1] = line
    end
    return out
  end

  -- The body, and the note beside it. A skipped call was never reviewed:
  -- the policy's reason is its body, and the note says why no review ran.
  -- Any other call keeps the policy's reason as its note, since the
  -- review's words never say why the policy asked.
  local permission = type(review.permission_reason) == "string"
    and review.permission_reason ~= "" and review.permission_reason or nil
  local body, label, note = review_body(review, outcome), "policy", permission
  if outcome == "skipped" and permission then
    body, label, note = permission, "review", tostring(review.cause_text or review.cause or "")
  end
  for _, line in ipairs(wrapped(body, inner, vm.expanded and UNBOUNDED or REVIEW_BODY_ROWS)) do
    rows[#rows + 1] = inset({ { text = line, style = style("bg") } })
  end
  if note and note ~= "" then
    rows[#rows + 1] = inset({})
    local lead = label .. "  "
    local room = inner - rb.ui.text.width(lead)
    if room < 8 then
      -- Too narrow to hang the note beside its label: one under the other.
      rows[#rows + 1] = inset({ { text = rb.ui.text.ellipsize(label, inner), style = style("dim") } })
      lead, room = "", inner
    end
    local hang = string.rep(" ", rb.ui.text.width(lead))
    for at, line in ipairs(wrapped(note, room, vm.expanded and UNBOUNDED or REVIEW_NOTE_ROWS)) do
      rows[#rows + 1] = inset({
        { text = at == 1 and lead or hang, style = style("dim") },
        { text = line, style = style("bg") },
      })
    end
  end

  -- Who reviewed, dimmed: the provider goes before the model is cut.
  local model = tostring(review.model or "")
  local provider = tostring(review.provider or "")
  if model ~= "" or provider ~= "" then
    local who = model
    if provider ~= "" then
      local both = (model ~= "" and (model .. " · ") or "") .. provider
      if rb.ui.text.width(both) <= inner or model == "" then
        who = both
      end
    end
    rows[#rows + 1] = inset({})
    rows[#rows + 1] = inset({ { text = rb.ui.text.ellipsize(who, inner), style = style("dim") } })
  end
  -- A tinted row closes the block, as the blank row under the header opens
  -- its body: the padding is even.
  rows[#rows + 1] = inset({})
  return rows
end

-- Why the call asks, as one plain sentence: never a rule id or a call id
-- (those are the `?` rows), never the requester the title shows. A call the
-- auto reviewer saw says what the review did instead.
local function section_reason(vm, o)
  if type(vm.auto_review) == "table" then
    return review_rows(vm.auto_review, vm, o)
  end
  if not vm.reason then
    return {}
  end
  local rows = {}
  for at, line in ipairs(wrap_plain(vm.reason, o.wrap_width)) do
    if at > 2 then
      break
    end
    rows[#rows + 1] = row(line, "ui.approval.reason")
  end
  return rows
end

-- The standing answer the `a` key gives, at the breadth and scope `tab`
-- left it on. The vm carries it as `grant` only when the card offers one.
local function section_always(vm, o)
  if not vm.grant then
    return {}
  end
  local scope = vm.grant.scope == "project" and "in this project" or "in this session"
  -- The words are what the answer grants: all of them show, wrapped.
  return exact_rows({
    { text = "a", style = "ui.approval.key" },
    { text = "  always allow ", style = "ui.approval.always" },
  }, vm.grant.words .. " " .. scope, "ui.approval.always", o.wrap_width)
end

-- The options of a card that speaks in options, one row each.
local function section_choices(vm, _o)
  local rows = {}
  for at, option in ipairs(vm.choices or {}) do
    rows[#rows + 1] = {
      { text = tostring(at), style = "ui.approval.key" },
      { text = "  " .. tostring(option.label or ""), style = "ui.approval.key.desc" },
    }
  end
  return rows
end

-- The always line and the numbered choices are one slot in the layout:
-- a card that speaks in options offers no standing answer, so of the two
-- only one is ever non-empty.
local function section_slot(vm, o)
  local always = section_always(vm, o)
  if #always > 0 then
    return always
  end
  return section_choices(vm, o)
end

local SECTIONS = {
  where = section_where,
  body = section_body,
  reason = section_reason,
  always = section_slot,
  choices = section_slot,
}

-- The `?` rows: the identities and rules the folded card leaves out.
local function detail_rows(vm, _o)
  local rows = {}
  local function detail(label, value)
    rows[#rows + 1] = {
      { text = label .. ": ", style = "ui.approval.more" },
      { text = visible(value), style = "ui.approval.body" },
    }
  end
  detail("call", tostring(vm.id or ""))
  if vm.session_id and vm.session_id ~= "" then
    detail("session", vm.session_id)
  end
  if vm.mode then
    detail("mode", vm.mode)
  end
  if type(vm.matched_rules) == "table" and #vm.matched_rules > 0 then
    detail("matched", table.concat(vm.matched_rules, ", "))
  end
  if vm.cwd then
    detail("cwd", vm.cwd)
  end
  if vm.served then
    detail("served", "an MCP client waits on this call")
  end
  local revision = vm.preview and vm.preview.revision
  if revision then
    detail("revision", cut_chars(revision, 12))
  end
  return rows
end

-- The one-key choices as key/words pairs: what the bottom border shows
-- (or one row per key when the layout is vertical), with the words the
-- `labels` option may rename.
local function footer_keys(vm, o)
  if vm.feedback then
    return {
      { "enter", "send" },
      { "esc", "back" },
      { "ctrl-g", "editor" },
      { "ctrl-u", "clear" },
    }
  end
  if type(vm.choices) == "table" and #vm.choices > 0 then
    local keys = {}
    for at = 1, math.min(#vm.choices, 9) do
      keys[#keys + 1] = { tostring(at), tostring(vm.choices[at].label or "") }
    end
    return keys
  end
  local keys = {
    { "y", o.labels("once") },
    { "a", o.labels("always") },
    { "tab", "scope" },
    { "n", o.labels("deny") },
    { "t", o.labels("tell") },
  }
  if vm.editable then
    keys[#keys + 1] = { "e", o.labels("edit") }
  end
  local shows_diff = vm.tool == "edit_file" or vm.tool == "write_file"
  -- `d` unfolds the body, and folds it again: the word says which.
  keys[#keys + 1] = { "d", vm.expanded and "fold" or (shows_diff and "diff" or "all") }
  keys[#keys + 1] = { "?", o.labels("details") }
  return keys
end

-- Key/words pairs as one row of key and description spans, or keys alone
-- when the card is compact.
local function hint_row(keys, compact)
  local spans = {}
  for at, pair in ipairs(keys) do
    if at > 1 then
      spans[#spans + 1] = { text = " · ", style = "ui.approval.key.desc" }
    end
    spans[#spans + 1] = { text = pair[1], style = "ui.approval.key" }
    if not compact then
      spans[#spans + 1] = { text = " " .. pair[2], style = "ui.approval.key.desc" }
    end
  end
  return spans
end

-- The card's title: the verb plus the target the call touches. The plan
-- card's title has been its own words since before the vm existed.
local function card_title(vm)
  if vm.tool == "exit_plan" then
    return "the plan"
  end
  if vm.target then
    return vm.verb .. " " .. visible(vm.target)
  end
  return vm.verb
end

-- `1 of N` when a batch waits, with the requester when a child asked.
local function title_right(vm, o)
  local count = tonumber((vm.batch or {}).count) or 1
  local index = tonumber((vm.batch or {}).index) or 1
  local text = ""
  if count > 1 then
    text = fmt(o.text("batch"), DEFAULT_TEXT.batch, index, count)
  end
  if vm.requester then
    local child = fmt(o.text("child"), DEFAULT_TEXT.child, vm.requester)
    if text == "" then
      return child
    end
    return text .. " · " .. child
  end
  return text
end

-- ---------------------------------------------------------------------------
-- The card
-- ---------------------------------------------------------------------------

-- The built-in card: the rows the host paints. `ctx` is the hook
-- wrapper's — `ctx.width` is the card's outer width.
local function builtin(vm, ctx)
  vm = type(vm) == "table" and vm or {}
  local width = plain_count((ctx or {}).width, 80, 1, 4096)
  local o = options_of(ctx)
  o.wrap_width = math.max(width - 4, 12)

  -- The sections in the order the option names, joined by one gap row
  -- each (none when compact; compact also drops the where row, the one
  -- row a short card can spare). The always line and the numbered choices
  -- are one slot, at the first of the two names in the order.
  local slots = {}
  local seen_slot = false
  for _, name in ipairs(o.order) do
    local build = SECTIONS[name]
    if build
      and (name ~= "where" or not o.compact)
      and (name ~= "always" and name ~= "choices" or not seen_slot)
    then
      seen_slot = seen_slot or name == "always" or name == "choices"
      slots[#slots + 1] = { name = name, build = build }
    end
  end
  local rows, body_start = {}, 1
  for at, slot in ipairs(slots) do
    if at > 1 and not o.compact then
      rows[#rows + 1] = { { text = "", style = "ui.text" } }
    end
    if slot.name == "body" then
      body_start = #rows + 1
    end
    local section_rows, capped = slot.build(vm, o)
    for _, line in ipairs(section_rows) do
      rows[#rows + 1] = line
    end
    if slot.name == "body" and capped > 0 then
      rows[#rows + 1] = {
        { text = fmt(o.text("more"), DEFAULT_TEXT.more, capped), style = "ui.approval.more" },
      }
    end
  end

  -- The words being typed on the card.
  if vm.feedback then
    rows[#rows + 1] = {
      { text = ">", style = "ui.approval.key" },
      { text = " " .. tostring(vm.feedback.label or "") .. " ", style = "ui.approval.key.desc" },
      { text = tostring(vm.feedback.text or ""), style = "ui.approval.command" },
      -- `caret` puts the terminal cursor here while the words are typed.
      { text = "▏", style = "ui.approval.command", caret = true },
    }
  end

  -- The `?` rows.
  if vm.details then
    if not o.compact then
      rows[#rows + 1] = { { text = "", style = "ui.text" } }
    end
    for _, line in ipairs(detail_rows(vm, o)) do
      rows[#rows + 1] = line
    end
  end

  -- The one-key choices: on the bottom border, or one per row when the
  -- layout says vertical.
  local keys = footer_keys(vm, o)
  local footer = {}
  if o.layout == "vertical" and not o.compact then
    for _, pair in ipairs(keys) do
      rows[#rows + 1] = {
        { text = pair[1], style = "ui.approval.key" },
        { text = "  " .. pair[2], style = "ui.approval.key.desc" },
      }
    end
  else
    footer = hint_row(keys, o.compact)
  end

  return {
    kind = "card",
    title = card_title(vm),
    title_right = title_right(vm, o),
    warn = vm.plan_gate == true,
    border = o.border,
    children = rows,
    body_start = body_start,
    always = vm.grant ~= nil,
    footer = footer,
  }
end

---The built-in card, as the host hands it to the `approval.render` hook
---chain: the chain's floor, and what draws when no hook is set. A hook may
---return its own card of the same shape, `nil` to fall through to this
---one, or nothing the contract names (then this one stands).
M.builtin = builtin

return M
