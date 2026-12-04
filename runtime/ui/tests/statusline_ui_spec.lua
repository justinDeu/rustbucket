-- The statusline surface (runtime/doc/surfaces.md): the first shipped
-- surface on the machinery. Its options (`rb.opt.ui.statusline`), its
-- groups (`ui.statusline.*`) and its one hook, keyed by segment id.

local function ui(init)
  return rb.test.ui({ files = { ["init.lua"] = init or "" } })
end

-- The state the line draws from: the fields the shipped segments read. The
-- mode rides in `ui.mode`, where the runtime patches it each frame.
local STATE = {
  ui = { mode = "insert" },
  working_dir = "/home/me/work/rustbucket",
  model = { current = "glm-5.3" },
  permission = { current_mode = "plan" },
}

-- Run `source` on the test host's VM with the state in scope as `state`.
local function eval_state(u, source)
  return u:eval(string.format(
    "local state = rb.json.decode(%q) %s", rb.json.encode(STATE), source))
end

-- The `statusline.segment` hook row of `rb.ui.hook.list()`.
local function segment_hook(u)
  local row
  for _, listed in ipairs(u:eval([[return rb.ui.hook.list()]])) do
    if listed.name == "statusline.segment" then row = listed end
  end
  return row
end

describe("the statusline surface", function()
  it("applies an option, a group and a hook to the drawn line", function()
    local u = ui([[
      -- An option: the cwd segment gains a prefix, and the mode chip takes
      -- its words from the option (`show_insert`, since typing hides the
      -- chip by default).
      rb.opt.ui.statusline = {
        segments = { cwd = { prefix = "@" } },
        mode = { show_insert = true, text = { insert = " TYPING " } },
      }
      -- A group: the segment's base, stacked under its spans.
      rb.ui.hl.set("ui.statusline.seg.cwd", { fg = "#ff5f00" })
      -- A hook: the segment's render is the built-in, decorated through
      -- ctx.default.
      rb.ui.hook.set("statusline.segment", function(vm, ctx)
        local node = ctx.default()
        if not node then return nil end
        node.text = "{" .. node.text .. "}"
        return node
      end, { key = "cwd" })
    ]])
    local line = u:statusline(STATE)
    -- The option's prefix wraps the segment outside the hook's braces.
    assert.matches(line, "@{rustbucket}")
    -- The option's mode chip, exactly as the option words it.
    assert.same(" TYPING ",
      eval_state(u, [[return rb.ui.statusline.segment_render("mode", state).text]]))
    -- The group is set, and rides under the segment's own style.
    assert.same("#ff5f00", u:eval([[return rb.ui.hl.get("ui.statusline.seg.cwd").fg]]))
    assert.matches(
      eval_state(u, [[return rb.ui.statusline.segment_render("cwd", state).style]]),
      "body%.dim%+ui%.statusline%.seg%.cwd$")
  end)

  it("draws the built-in segment when its hook fails", function()
    local u = ui([[
      rb.ui.hook.set("statusline.segment", function(vm, ctx)
        error("the segment hook broke")
      end, { key = "cwd" })
    ]])
    assert.matches(u:statusline(STATE), "rustbucket",
      "the segment's own render still draws")
    local row = segment_hook(u)
    assert.truthy(row, "the hook is listed")
    assert.truthy(row.calls >= 1, "the failing hook ran")
    assert.falsy(row.disabled, "an error disables nothing by itself")
    assert.matches(row.last_error, "the segment hook broke")
  end)

  it("composes powerline separators and edge padding from the options", function()
    local u = ui([[
      rb.opt.ui.statusline = {
        padding = 0,
        separators = { left = "\u{e0b0}" },
        mode = { show_insert = true },
      }
      -- Backgrounds for the glyph to carry: the chip's own, and the line's
      -- for a side without one.
      rb.ui.hl.set("ui.statusline.bg", { bg = "#101014" })
      rb.ui.hl.set("ui.statusline.mode.insert", { bg = "#1f2335", fg = "#c0caf5" })
    ]])
    -- The composed node at a known width: no leading blank piece, and the
    -- powerline glyph where the left group's text separator sat, painted
    -- from the segments either side of it in Rust's compose.
    local out = eval_state(u, [[
      local node = rb.ui.statusline.render("default", state, 80)
      local out = {}
      for i, span in ipairs(node.spans) do
        out[i] = { text = span.text, fg = span.fg, bg = span.bg }
      end
      return out
    ]])
    assert.same(" INSERT ", out[1].text, "padding 0 puts the mode chip at the edge")
    assert.same("\u{e0b0}", out[2].text,
      "the glyph replaces the text separator after the mode chip")
    assert.same("#1f2335", out[2].fg, "fg is the mode chip's background")
    assert.same("#101014", out[2].bg,
      "bg is the line's own, standing in for a side without one")
  end)

  it("hides a segment through its option, before anything runs", function()
    local u = ui([[
      rb.opt.ui.statusline = { segments = { cwd = { hide = true } } }
      rb.ui.hook.set("statusline.segment", function(vm, ctx)
        error("a hidden segment never calls its hook")
      end, { key = "cwd" })
    ]])
    local line = u:statusline(STATE)
    assert.falsy(line:find("rustbucket", 1, true))
    local row = segment_hook(u)
    if row then
      assert.equal(0, row.calls, "the hidden segment's hook never ran")
    end
  end)
end)
