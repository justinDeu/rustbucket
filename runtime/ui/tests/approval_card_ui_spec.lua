local function ask(u)
  u:receive({ BatchApprovalRequested = { session_id = "s-1", held_allow = {}, items = { {
    approval_id = "call-1", tool_name = "shell", args = { command = "echo CARD" },
    reason = "Review this action", mode = "regular", matched_rules = { "ask-shell" } } } } })
end
local function text(u) return table.concat(u:text(), "\n") end

describe("native approval card", function()
  it("draws the command and sends nothing until a key", function()
    local u = rb.test.ui({ size = { width = 80, height = 24 } })
    ask(u)
    assert.matches(text(u), "run shell")
    assert.matches(text(u), "echo CARD")
    assert.equal(#u:sent(), 0)
  end)

  it("shows the public query and the provider before sending anything", function()
    local u = rb.test.ui({ size = { width = 72, height = 26 } })
    u:receive({ BatchApprovalRequested = { session_id = "s-1", held_allow = {}, items = { {
      approval_id = "search-1", tool_name = "web_search", args = { query = "Rust release notes", count = 3 },
      reason = "Review this action", mode = "regular", matched_rules = {} } } } })
    assert.matches(text(u), "Send to Brave Search")
    assert.matches(text(u), "Rust release notes")
    assert.matches(text(u), "Up to 3 results")
    assert.equal(#u:sent(), 0)
  end)

  local function review_card(u, review, reason)
    u:receive({ BatchApprovalRequested = { session_id = "s-1", held_allow = {}, items = { {
      approval_id = "call-1", tool_name = "shell", args = { command = "curl -s https://example.com" },
      reason = reason or "Auto review: REASON TEXT THE CARD NEVER PARSES. More.",
      mode = "auto", matched_rules = {}, auto_review = review } } } })
  end

  local function review(fields)
    local r = {
      outcome = "deferred", cause = "uncertain",
      cause_text = "the reviewer wants your decision and gave no reason",
      provider = "openai-chatgpt", model = "gpt-5.6-sol", elapsed_ms = 3120,
    }
    for k, v in pairs(fields or {}) do r[k] = v end
    return r
  end

  -- The rows of the screen between the inset's header and its footer.
  local function inset_rows(shown)
    local rows, inside = {}, false
    for line in (shown .. "\n"):gmatch("(.-)\n") do
      if line:find("Auto review", 1, true) then inside = true end
      if inside then rows[#rows + 1] = line end
      if inside and line:find("gpt-5.6-sol", 1, true) then break end
    end
    return rows
  end

  it("sets the review off as an inset: bar, title, pill, time, sentence, reviewer", function()
    local u = rb.test.ui({ size = { width = 120, height = 30 } })
    review_card(u, review({ explanation = "The command fetches a page. The owner asked only for a local fix." }))
    local shown = text(u)
    local rows = inset_rows(shown)
    assert.equal(5, #rows, "header, blank, sentence, blank, reviewer\n" .. shown)
    for _, line in ipairs(rows) do
      assert.truthy(line:find("│  ▌", 1, true), "the bar leads every row, under the command: " .. line)
    end
    assert.truthy(rows[1]:find("Auto review   ▐ deferred ▌", 1, true), rows[1])
    assert.truthy(rows[1]:match("3s%s+│$"), "the time sits right: " .. rows[1])
    assert.truthy(rows[3]:find("The command fetches a page. The owner asked only for a local fix.", 1, true),
      "the sentence, every sentence of it\n" .. shown)
    assert.truthy(rows[5]:find("gpt-5.6-sol · openai-chatgpt", 1, true), rows[5])
    assert.falsy(shown:find("REASON TEXT", 1, true), "the reason string is not what renders\n" .. shown)
  end)

  it("colors the inset by outcome from its own highlight groups", function()
    local u = rb.test.ui({ size = { width = 80, height = 24 } })
    local styles = u:eval([[
      local card = require("rb.ui.cards.approval")
      local out = {}
      for _, outcome in ipairs({ "allowed", "deferred", "denied", "unavailable", "skipped", "discarded" }) do
        local node = card.builtin({ tool = "shell", verb = "run", target = "shell",
          args = { command = "ls" }, arg_text = {},
          auto_review = { outcome = outcome, cause = "x", cause_text = "x", provider = "p", model = "m",
            elapsed_ms = 10 } }, { width = 60 })
        for _, row in ipairs(node.children) do
          for _, span in ipairs(row) do
            if span.text == "▌" and span.style:find("ui.approval.review", 1, true) then
              out[outcome] = span.style
              break
            end
          end
          if out[outcome] then break end
        end
      end
      return out
    ]])
    assert.same({
      allowed = "ui.approval.review.ok.bar",
      deferred = "ui.approval.review.warn.bar",
      denied = "ui.approval.review.error.bar",
      unavailable = "ui.approval.review.error.bar",
      skipped = "ui.approval.review.muted.bar",
      discarded = "ui.approval.review.muted.bar",
    }, styles)
  end)

  it("shows the cause of a defer that came with no sentence", function()
    local u = rb.test.ui({ size = { width = 120, height = 30 } })
    review_card(u, review())
    assert.truthy(text(u):find("the reviewer wants your decision and gave no reason", 1, true), text(u))
  end)

  it("names every failed attempt when the reviewer never answered", function()
    local u = rb.test.ui({ size = { width = 120, height = 30 } })
    review_card(u, review({
      outcome = "unavailable", cause = "timed_out",
      cause_text = "the reviewer timed out (the provider stream went silent; 3 attempts: timeout, HTTP 429, timeout)",
      attempts = { "timeout", "HTTP 429", "timeout" }, elapsed_ms = 72400,
    }))
    local shown = text(u)
    assert.truthy(shown:find("▐ unavailable ▌", 1, true), shown)
    assert.truthy(shown:find("3 attempts failed: timeout, HTTP 429, timeout", 1, true), shown)
    assert.truthy(shown:find("1m 12s", 1, true), "a long review in minutes\n" .. shown)
  end)

  it("times a quick review as under a second", function()
    local u = rb.test.ui({ size = { width = 120, height = 30 } })
    review_card(u, review({ elapsed_ms = 640 }))
    assert.truthy(inset_rows(text(u))[1]:match("<1s%s+│$"), text(u))
  end)

  it("folds a long sentence to three rows with a mark and shows it all expanded", function()
    local u = rb.test.ui({ size = { width = 60, height = 40 } })
    local words = {}
    for i = 1, 40 do words[#words + 1] = "word" .. i end
    review_card(u, review({ explanation = table.concat(words, " ") }))
    local folded = inset_rows(text(u))
    assert.equal(7, #folded, "header, blank, three rows, blank, reviewer\n" .. table.concat(folded, "\n"))
    assert.truthy(folded[5]:find("…", 1, true), "the cut is marked: " .. folded[5])
    u:press("d")
    local expanded = text(u)
    assert.truthy(expanded:find("word40", 1, true), "expanded shows every row\n" .. expanded)
  end)

  it("drops the time, then the provider, before it cuts the model", function()
    -- Wide enough for all of it.
    local u = rb.test.ui({ size = { width = 60, height = 40 } })
    review_card(u, review({ elapsed_ms = 72400 }))
    local rows = inset_rows(text(u))
    assert.truthy(rows[1]:find("1m 12s", 1, true), rows[1])
    assert.truthy(rows[#rows]:find("gpt-5.6-sol · openai-chatgpt", 1, true), rows[#rows])
    -- Narrow: the time goes, the provider stays while it fits.
    u = rb.test.ui({ size = { width = 40, height = 40 } })
    review_card(u, review({ elapsed_ms = 72400 }))
    rows = inset_rows(text(u))
    assert.falsy(rows[1]:find("1m 12s", 1, true), rows[1])
    assert.truthy(rows[1]:find("▐ deferred ▌", 1, true), rows[1])
    assert.truthy(rows[#rows]:find("gpt-5.6-sol · openai-chatgpt", 1, true), rows[#rows])
    -- Narrower: the provider goes, the model stays whole.
    u = rb.test.ui({ size = { width = 34, height = 40 } })
    review_card(u, review())
    local shown = text(u)
    rows = inset_rows(shown)
    assert.truthy(rows[#rows]:find("gpt-5.6-sol", 1, true), shown)
    assert.falsy(shown:find("openai-chatgpt", 1, true), shown)
    for line in (shown .. "\n"):gmatch("(.-)\n") do
      assert.truthy(utf8.len(line) <= 34, "never wider than the screen: " .. line)
    end
  end)

  -- The screen's rows from the inset's header to its last row.
  local function whole_inset(shown)
    local rows, inside = {}, false
    for line in (shown .. "\n"):gmatch("(.-)\n") do
      if line:find("Auto review", 1, true) then inside = true end
      if inside then
        if not line:find("▌", 1, true) then break end
        rows[#rows + 1] = line
      end
    end
    return rows
  end

  it("closes the inset with a tinted row, as even padding", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    review_card(u, review({ explanation = "Fine." }))
    local rows = whole_inset(text(u))
    assert.truthy(rows[#rows - 1]:find("gpt-5.6-sol · openai-chatgpt", 1, true), table.concat(rows, "\n"))
    assert.truthy(rows[#rows]:match("^│  ▌%s+│$"), "a bar row after the footer: " .. rows[#rows])
  end)

  it("keeps the policy's own reason beside the review's", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    review_card(u, review({ explanation = "The command deletes a cache.",
      permission_reason = "deleting outside the workspace" }))
    local shown = text(u)
    assert.truthy(shown:find("The command deletes a cache.", 1, true), shown)
    assert.truthy(shown:find("▌ policy  deleting outside the workspace", 1, true), shown)
  end)

  it("makes the policy's reason the body of a call no review ran for", function()
    local u = rb.test.ui({ size = { width = 100, height = 30 } })
    review_card(u, review({ outcome = "skipped", cause = "explicit_checkpoint",
      cause_text = "an explicit permission checkpoint always asks you",
      permission_reason = "path is outside the workspace", elapsed_ms = 0 }))
    local rows = whole_inset(text(u))
    assert.truthy(rows[1]:find("▐ skipped ▌", 1, true), rows[1])
    assert.falsy(rows[1]:find("<1s", 1, true), "no review ran, so no time: " .. rows[1])
    assert.truthy(rows[3]:find("▌ path is outside the workspace", 1, true), table.concat(rows, "\n"))
    assert.truthy(table.concat(rows, "\n"):find("review  an explicit permission checkpoint always asks you",
      1, true), table.concat(rows, "\n"))
  end)

  it("cuts the whole header to the inset at the narrowest card", function()
    local u = rb.test.ui({ size = { width = 80, height = 24 } })
    local widths = u:eval([[
      local card = require("rb.ui.cards.approval")
      -- The narrowest card: 16 wide, the 12-cell wrap width the card floors at.
      local node = card.builtin({ tool = "shell", verb = "run", target = "shell",
        args = { command = "ls" }, arg_text = {},
        auto_review = { outcome = "unavailable", cause = "timed_out",
          cause_text = "the reviewer timed out", provider = "openai-chatgpt",
          model = "gpt-5.6-sol", elapsed_ms = 72400, attempts = { "timeout", "timeout" },
          permission_reason = "shell command requires approval" } }, { width = 16 })
      local out = { header = nil, widest = 0 }
      for _, row in ipairs(node.children) do
        local text = ""
        for _, span in ipairs(row) do text = text .. span.text end
        local w = rb.ui.text.width(text)
        if text:find("▌", 1, true) and w > out.widest then out.widest = w; out.row = text end
        if not out.header and text:find("Auto", 1, true) then out.header = text end
      end
      return out
    ]])
    assert.truthy(widths.widest <= 12,
      "no inset row wider than the wrap width: " .. widths.widest .. " " .. tostring(widths.row))
    assert.truthy(widths.header:find("Auto r", 1, true), widths.header)
  end)

  it("keeps a plain reason to its first sentence when no review came", function()
    local u = rb.test.ui({ size = { width = 120, height = 30 } })
    review_card(u, nil, "Shell command requires approval. More words here.")
    local shown = text(u)
    assert.truthy(shown:find("Shell command requires approval", 1, true), shown)
    assert.falsy(shown:find("More words here", 1, true), shown)
  end)

  it("takes labels from rb.opt.ui.approval", function()
    local u = rb.test.ui({ size = { width = 100, height = 24 }, files = {
      ["init.lua"] = 'rb.opt.ui.approval = { labels = { once = "Once-only" } }',
    } })
    ask(u)
    assert.matches(text(u), "Once%-only")
  end)

  it("view() shows the card and answer() approves the pending call", function()
    local u = rb.test.ui({ size = { width = 80, height = 24 } })
    ask(u)
    local ok = u:eval([[
      local v = rb.ui.approval.view()
      assert(v ~= nil and v.v == 1, "a card waits")
      assert(v.id == "call-1" and v.session_id == "s-1")
      assert(v.tool == "shell" and v.verb == "run" and v.target == "shell")
      assert(v.args.command == "echo CARD")
      assert(v.grant ~= nil and v.grant.words == "shell",
        "no grant data: the tool is the words")
      return rb.ui.approval.answer(v.id, { kind = "once" })
    ]])
    assert.truthy(ok, "the answer was taken")
    local sent = u:sent()
    local response = sent[#sent].BatchApprovalResponse
    assert.truthy(response, "the answer went out as one response")
    assert.equal(response.session_id, "s-1")
    assert.truthy(response.decisions["call-1"].approved)
    assert.equal(response.decisions["call-1"].scope, "once")
    assert.equal(nil, u:eval("return rb.ui.approval.view()"), "the batch drained")
  end)
end)
