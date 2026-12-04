-- The `agents` surface of the surface contract (runtime/doc/surfaces.md,
-- "agents"): the groups it declares and a user's restyle of one, the
-- options that shape the table and its words, the `agents.row` and
-- `agents.detail` hooks over the built-ins — a rewrite through
-- `ctx.default`, a `false` that hides, an error that leaves the built-in —
-- and a replacement with `rb.ui.replace` and `rb.ui.restore`. What the
-- rows and keys mean is `agents_view_ui_spec.lua`'s; this spec is the
-- surface machinery around the same view.

-- The second every roster is pinned to: the elapsed column counts from the
-- wall clock (`agent_list.now`), so the frame the spec reads back cannot be
-- a second past the one the runs started at.
local NOW = 1735689600

local function joined(u)
  return table.concat(u:text(), "\n")
end

local function run(id, alias, status, extra)
  local out = {
    run_id = id,
    parent_session_id = "s-1",
    agent = "explore",
    focus = "Fix the parser",
    status = status,
    background = true,
    model = "anthropic/claude-sonnet-5-5",
    alias = alias,
    last_action = "Read engine.rs",
    started_at = NOW - 63,
  }
  for key, value in pairs(extra or {}) do out[key] = value end
  return out
end

local function roster(u, runs)
  u:eval(("require('rb.ui.agent_list').now = function() return %d end"):format(NOW))
  u:receive({ RunList = { runs = runs } })
end

local function ui(init)
  return rb.test.ui({
    size = { width = 110, height = 30 },
    files = { ["init.lua"] = init or "" },
  })
end

describe("the agents surface", function()
  it("declares its groups, hooks and version, and a user's group restyles the glyph", function()
    local u = ui("")
    local spec = u:eval([[return rb.ui.surface.get("agents")]])
    assert.equal(1, spec.version)
    assert.equal(true, spec.replace, "rb.ui.replace may take the window")
    assert.same({ class = "row" }, spec.hooks.row, "any key goes: the agent's name is the user's")
    assert.same({ class = "card" }, spec.hooks.detail)
    local groups = {}
    for _, name in ipairs(spec.groups) do
      groups[name] = true
    end
    assert.truthy(groups["glyph.running"], "the running glyph has its own group")
    assert.truthy(groups["badge.wt"], "and each badge kind its own")
    assert.truthy(groups["change.path"], "and the changed-file list")
    -- Every group is a default link to a generic one.
    assert.same(
      { link = "agents.running" },
      u:eval([[return rb.ui.hl.get("ui.agents.glyph.running", { link = true })]]))
    -- A user's set shadows the link, and the draw goes on unchanged.
    local styled = ui([[rb.ui.hl.set("ui.agents.glyph.running", { fg = "#00ffcc" })]])
    styled:command("/agents")
    roster(styled, { run("c1", "parser-fix", "running", {}) })
    assert.matches(joined(styled), "●")
    assert.equal("#00ffcc", styled:eval([[return rb.ui.hl.get("ui.agents.glyph.running").fg]]))
    assert.equal("user", styled:eval([[return rb.ui.hl.inspect("ui.agents.glyph.running").layer]]))
    assert.same(styled:diagnostics(), {})
  end)

  it("drops columns, and rewords the glyphs, badges and state words", function()
    -- The detail is off: its facts would draw the model and tokens the
    -- dropped columns no longer do.
    local u = ui([[
      rb.opt.ui.agents = {
        columns = { "glyph", "name", "state", "badges" },
        glyphs = { running = "▶", succeeded = "✔" },
        badges = { wt = "copy" },
        text = { running = "busy" },
        detail = { show = false },
      }
    ]])
    u:command("/agents")
    roster(u, {
      run("c1", "iso-run", "running", {
        usage = { input_tokens = 12000, output_tokens = 400 },
        isolation = "worktree",
        changes = { files = 1, added = 1, removed = 0, applied = false },
      }),
      run("c2", "done-two", "succeeded", { elapsed_ms = 1000, last_action = nil }),
    })
    local text = joined(u)
    assert.matches(text, "▶", "the reworded running glyph")
    assert.matches(text, "✔", "the reworded succeeded glyph")
    -- The statusline's own agent dot draws `●`, so the default glyph the
    -- reword replaces is checked on the succeeded mark alone.
    assert.falsy(text:find("✓", 1, true), "the default glyph is gone")
    assert.matches(text, "busy", "the state column takes the word given it")
    assert.matches(text, "copy unapplied", "the wt badge reworded, beside the untouched one")
    -- The header line carries the columns that stay, in order, and nothing
    -- else: the badges column has no title. (The statusline mirrors a
    -- running child's model, tokens and action whatever the columns say,
    -- so the dropped cells are checked by their headers.)
    assert.matches(text, "agent%s+state")
    assert.falsy(text:find("model", 1, true), "the model column is dropped")
    assert.falsy(text:find("last action", 1, true), "the action column is dropped")
    assert.falsy(text:find("Fix the parser", 1, true), "detail.show off draws no pane at all")
  end)

  it("rewords a row through agents.row keyed by the agent's name, and hides it with false", function()
    local u = ui([[
      rb.ui.hook.set("agents.row", function(vm, ctx)
        local row = ctx.default()
        row.name = "✦ " .. row.name
        row.action = "rewritten"
        return row
      end, { key = "explore" })
    ]])
    u:command("/agents")
    roster(u, {
      run("c1", "parser-fix", "running", {}),
      run("c2", "notes-run", "running", { agent = "scribe", last_action = "Wrote notes" }),
    })
    local text = joined(u)
    assert.matches(text, "✦ parser%-fix", "the hook's cell over the built-in's")
    assert.matches(text, "rewritten")
    assert.falsy(text:find("Read engine%.rs", 1, true), "the built-in action cell is replaced")
    assert.matches(text, "Wrote notes", "a row of another agent keeps the built-in")
    local _, marks = text:gsub("✦", "")
    assert.equal(1, marks, "exactly the keyed agent's row is reworded")
    assert.same(u:diagnostics(), {})
    -- `false` from the chain hides the row, not the window.
    local hiding = ui([[rb.ui.hook.set("agents.row", function() return false end, { key = "scribe" })]])
    hiding:command("/agents")
    roster(hiding, {
      run("c1", "parser-fix", "running", {}),
      run("c2", "notes-run", "running", { agent = "scribe" }),
    })
    local hidden = joined(hiding)
    assert.matches(hidden, "parser%-fix")
    assert.falsy(hidden:find("notes%-run", 1, true), "the hidden row is gone")
    assert.matches(hidden, "1 running", "the summary counts what draws")
    assert.falsy(hidden:find("2 running", 1, true))
  end)

  it("draws the built-in row when the hook fails, and reports the error", function()
    local u = ui([[
      rb.ui.hook.set("agents.row", function()
        error("the row hook broke")
      end)
    ]])
    u:command("/agents")
    roster(u, { run("c1", "parser-fix", "running", {}) })
    local text = joined(u)
    assert.matches(text, "parser%-fix", "the built-in row")
    assert.matches(text, "Read engine%.rs")
    assert.same(u:diagnostics(), {})
    local reported = u:eval([[
      for _, hook in ipairs(rb.ui.hook.list()) do
        if hook.name == "agents.row" then
          return tostring(hook.last_error)
        end
      end
      return ""
    ]])
    assert.matches(reported, "the row hook broke")
  end)

  it("replaces the detail pane through agents.detail, and hides it with false", function()
    local u = ui([[
      rb.ui.hook.set("agents.detail", function(vm, ctx)
        return { kind = "line", spans = { { text = "pane of " .. vm.run.alias } } }
      end, { key = "explore" })
    ]])
    u:command("/agents")
    roster(u, {
      run("c2", "done-one", "succeeded", {
        elapsed_ms = 1000,
        last_action = nil,
        result = '{"summary":"clean"}',
      }),
    })
    local text = joined(u)
    assert.matches(text, "pane of done%-one", "the hook's pane under the table")
    assert.falsy(text:find("Fix the parser", 1, true), "the built-in facts are gone")
    assert.falsy(text:find("summary: clean", 1, true), "the built-in result tree is gone")
    assert.same(u:diagnostics(), {})
    -- `false` hides the pane; the row stays.
    local hiding = ui([[rb.ui.hook.set("agents.detail", function() return false end)]])
    hiding:command("/agents")
    roster(hiding, {
      run("c2", "done-one", "succeeded", {
        elapsed_ms = 1000,
        last_action = nil,
        result = '{"summary":"clean"}',
      }),
    })
    local hidden = joined(hiding)
    assert.matches(hidden, "done%-one", "the row still draws")
    assert.matches(hidden, "1 finished")
    assert.falsy(hidden:find("Fix the parser", 1, true))
    assert.falsy(hidden:find("result", 1, true), "no pane, no result rule")
  end)

  it("draws the built-in detail when the hook fails, and reports the error", function()
    local u = ui([[
      rb.ui.hook.set("agents.detail", function()
        error("the detail hook broke")
      end)
    ]])
    u:command("/agents")
    roster(u, {
      run("c2", "done-one", "succeeded", {
        elapsed_ms = 1000,
        last_action = nil,
        result = '{"summary":"clean"}',
      }),
    })
    local text = joined(u)
    assert.matches(text, "Fix the parser", "the built-in facts")
    assert.matches(text, "summary: clean", "the built-in result tree")
    assert.same(u:diagnostics(), {})
    local reported = u:eval([[
      for _, hook in ipairs(rb.ui.hook.list()) do
        if hook.name == "agents.detail" then
          return tostring(hook.last_error)
        end
      end
      return ""
    ]])
    assert.matches(reported, "the detail hook broke")
  end)

  it("takes the window over with rb.ui.replace, and brings it back with restore", function()
    local u = ui([[
      seen = {}
      rb.ui.replace("agents", {
        show = function(vm, win)
          local row = vm.rows[vm.selected]
          seen[#seen + 1] = "show:" .. vm.selected .. ":" .. #vm.rows
          return {
            kind = "card",
            title = "replaced agents",
            children = {
              { kind = "line", spans = { { text = "picked " .. (row and row.alias or "none") } } },
            },
          }
        end,
        update = function(vm, win)
          seen[#seen + 1] = "update:" .. vm.selected
          local row = vm.rows[vm.selected]
          return {
            kind = "card",
            title = "replaced agents",
            children = {
              { kind = "line", spans = { { text = "picked " .. (row and row.alias or "none") } } },
            },
          }
        end,
        hide = function()
          seen[#seen + 1] = "hide"
        end,
      })
    ]])
    u:command("/agents")
    -- The mount frame is the replacement's show, over an empty roster.
    assert.matches(joined(u), "replaced agents")
    assert.matches(joined(u), "picked none")
    assert.same({ "show:1:0" }, u:eval("return seen"))
    assert.equal("user", u:eval([[return rb.ui.surface.get("agents").replacement]]))
    roster(u, {
      run("c1", "parser-fix", "running", {}),
      run("c2", "done-one", "succeeded", { elapsed_ms = 1000, last_action = nil }),
    })
    local text = joined(u)
    assert.matches(text, "picked parser%-fix", "the vm's rows reach the replacement")
    assert.falsy(text:find("last action", 1, true), "the built-in table is not drawn")
    assert.falsy(text:find("1 running", 1, true), "nor the summary")
    -- A key redraws through update, with the moved selection.
    u:press("j")
    assert.matches(joined(u), "picked done%-one")
    -- Closing the window tells the replacement.
    u:press("q")
    assert.same({ "show:1:0", "update:1", "update:2", "hide" }, u:eval("return seen"))
    -- A reopened window shows again, and restore brings the built-in back.
    u:command("/agents")
    assert.matches(joined(u), "picked parser%-fix")
    assert.equal(true, u:eval([[return rb.ui.restore("agents")]]))
    u:press("j")
    local restored = joined(u)
    assert.matches(restored, "parser%-fix", "the built-in table is back")
    assert.falsy(restored:find("picked ", 1, true))
    assert.matches(restored, "1 running")
    assert.equal(false, u:eval([[return rb.ui.restore("agents")]]), "a second restore finds nothing")
    assert.same(u:diagnostics(), {})
  end)

  it("draws the built-in view when the replacement raises", function()
    local u = ui([[
      rb.ui.replace("agents", {
        show = function(vm, win)
          error("no agents today")
        end,
        update = function(vm, win)
          error("still no agents")
        end,
      })
    ]])
    u:command("/agents")
    assert.matches(joined(u), "No agents", "the mount frame falls back to the built-in")
    roster(u, { run("c1", "parser-fix", "running", {}) })
    local text = joined(u)
    assert.matches(text, "parser%-fix", "every later frame falls back too")
    assert.matches(text, "1 running")
    assert.falsy(text:find("no agents today", 1, true), "the error itself draws nowhere")
    assert.same(u:diagnostics(), {})
  end)
end)
