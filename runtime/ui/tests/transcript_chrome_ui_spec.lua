-- The transcript's role chrome: the options under `rb.opt.ui.transcript`,
-- the groups under `ui.transcript.*`, and the `transcript.role` hook that
-- decorates the built-in per message.

-- The transcript panel gets what the layout leaves of the terminal, so the
-- size must leave room for a whole small conversation.
local function ui(init)
  return rb.test.ui({ size = { width = 60, height = 60 }, files = { ["init.lua"] = init or "" } })
end

local function state()
  return {
    transcript = {
      messages = {
        { id = "u1", role = "User", content = { { type = "text", text = "hello there" } },
          created_at = 1 },
        { id = "a1", role = "Assistant", content = { { type = "text", text = "answer here" } },
          created_at = 2 },
      },
      streaming = { text = "", thinking = "", tool_uses = {}, waiting = false },
    },
  }
end

-- The cold build is time-sliced: draw until the conversation stands.
local function settled_text(u)
  for _ = 1, 60 do
    local text = table.concat(u:text("transcript", state()), "\n")
    if not text:find("Loading conversation", 1, true) then
      return text
    end
  end
  error("the transcript never finished loading")
end

-- Every span of a rendered transcript as "text@style" entries, each line's
-- own style first as "@style": what a group landed on is visible in it.
local function spans_of(u)
  local out = {}
  local function walk(node)
    if type(node) ~= "table" then
      return
    end
    if node.kind == "line" then
      out[#out + 1] = "@" .. (node.style or "-")
      for _, span in ipairs(node.spans or {}) do
        out[#out + 1] = (span.text or "") .. "@" .. (span.style or "-")
      end
    end
    for _, child in ipairs(node.children or {}) do
      walk(child)
    end
  end
  walk(u:render("transcript", state()))
  return table.concat(out, "\n")
end

describe("the transcript's role chrome", function()
  it("draws an option, a group and a hook together", function()
    local u = ui([[
      rb.opt.ui.transcript = {
        roles = {
          assistant = { prefix = "A> ", continuation = "A. ", band = true },
        },
        spacing = { between_messages = 0 },
      }
      rb.ui.hl.set("ui.transcript.assistant.band", { bg = "#101010" })
      -- The hook runs on the UI's VM, where `assert` is plain Lua's: check
      -- by recording, not by asserting inside.
      seen = {}
      rb.ui.hook.set("transcript.role", function(vm, ctx)
        if ctx.key ~= "user" then return nil end
        seen[#seen + 1] = {
          key = ctx.key, role = vm.role, message_id = vm.message_id,
          index = vm.index, opts_roles = type((ctx.opts or {}).roles),
        }
        local builtin = ctx.default()
        return {
          prefix = "U! ",
          continuation = builtin.continuation,
          band = builtin.band,
          padding_top = 1,
        }
      end, { key = "user" })
    ]])
    local text = settled_text(u)
    assert.truthy(text:find("U! hello there", 1, true), text)
    assert.truthy(text:find("A> answer here", 1, true), text)
    assert.truthy(not text:find("❯", 1, true), "the default user prefix is gone: " .. text)
    assert.truthy(not text:find("●", 1, true), "the default assistant prefix is gone: " .. text)
    -- The vm the hook saw: the message's own, and the options the wrapper
    -- handed it. A `nil` return is the pass-through: the hook only ever ran
    -- for the user rows it decorated.
    local seen = u:eval("return seen")
    assert.truthy(#seen > 0, "the hook ran")
    for _, call in ipairs(seen) do
      assert.same(
        { key = "user", role = "user", message_id = "u1", index = 1, opts_roles = "table" },
        call)
    end
    -- The group override is live on the band the assistant's options asked
    -- for, and the rows carry the bands as their background.
    assert.same(
      { bg = "#101010" },
      u:eval([[return rb.ui.hl.get("ui.transcript.assistant.band")]]))
    local spans = spans_of(u)
    assert.truthy(spans:find("U! @ui%.transcript%.user%.prefix", 1, false), spans)
    assert.truthy(spans:find("A> @ui%.transcript%.assistant%.prefix", 1, false), spans)
    assert.truthy(spans:find("@ui%.transcript%.assistant%.band", 1, false), spans)
    assert.truthy(spans:find("@ui%.transcript%.user%.band", 1, false), spans)
  end)

  it("draws the built-in prefixes when the hook answers a bad shape", function()
    local u = ui([[
      rb.ui.hook.set("transcript.role", function()
        return { prefix = { "x" }, continuation = 5, band = {}, padding_top = "two" }
      end)
    ]])
    local text = settled_text(u)
    assert.truthy(text:find("❯ hello there", 1, true), text)
    assert.truthy(text:find("● answer here", 1, true), text)
    assert.same({}, u:diagnostics())
  end)

  it("draws the built-in prefixes when the hook errors", function()
    local u = ui([[
      rb.ui.hook.set("transcript.role", function()
        error("chrome hook broke")
      end)
    ]])
    local text = settled_text(u)
    assert.truthy(text:find("❯ hello there", 1, true), text)
    assert.truthy(text:find("● answer here", 1, true), text)
    -- The failure is on the hook's record, not silent.
    local row
    for _, listed in ipairs(u:eval([[return rb.ui.hook.list()]])) do
      if listed.name == "transcript.role" then
        row = listed
      end
    end
    assert.truthy(row, "the transcript.role hook is listed")
    assert.truthy(row.calls > 0, "the hook ran")
    -- `assert.matches(text, pattern)` in this harness, and the recorded
    -- error carries the raising site's `file:line:` prefix.
    assert.matches(tostring(row.last_error), "chrome hook broke")
  end)
end)

describe("the transcript chrome's resolution", function()
  it("resolves the options once per change, not once per frame", function()
    local u = ui()
    settled_text(u)
    local function count()
      return u:eval([[return require("rb.ui.panels.transcript").chrome_resolutions()]])
    end
    local before = count()
    for _ = 1, 5 do
      settled_text(u)
    end
    assert.equal(before, count(), "more frames, no more resolutions")
    -- A hook change moves the generation: resolved again, once.
    u:eval([[rb.ui.hook.set("transcript.role", function() end)]])
    settled_text(u)
    settled_text(u)
    assert.equal(before + 1, count())
  end)

  it("serves the frame's roles and spacing to every message, not per message", function()
    -- The frame's one resolution lands in the panel's `frame_roles` and
    -- `frame_spacing`, so a message laid out (the streaming tail is laid
    -- out fresh every frame) must not resolve the options again through
    -- the surface. Counted by a wrapper, never by a clock.
    local u = rb.test.ui({
      size = { width = 60, height = 60 },
      files = {
        ["init.lua"] = [[
          opt_calls = 0
          local orig = rb.ui.surface.opt
          rb.ui.surface.opt = function(surface, key, vm)
            if surface == "transcript" and (key == "roles" or key == "spacing") then
              opt_calls = opt_calls + 1
            end
            return orig(surface, key, vm)
          end
        ]],
      },
    })
    local function frame_text()
      local s = state()
      s.transcript.streaming = {
        text = "still writing the answer",
        thinking = "",
        tool_uses = {},
        waiting = false,
      }
      return table.concat(u:text("transcript", s), "\n")
    end
    -- The cold build is time-sliced: draw until the conversation stands.
    local text
    for _ = 1, 60 do
      text = frame_text()
      if not text:find("Loading conversation", 1, true) then
        break
      end
    end
    assert.truthy(text and not text:find("Loading conversation", 1, true),
      "the transcript never finished loading")
    assert.truthy(text:find("still writing the answer", 1, true),
      "the streaming tail rendered: " .. text)
    local resolved = u:eval("return opt_calls")
    assert.truthy(resolved >= 2, "the frame resolved roles and spacing once")
    for _ = 1, 5 do
      frame_text()
    end
    assert.equal(resolved, u:eval("return opt_calls"),
      "more frames of the same transcript, no more per-message resolutions")
  end)
end)
