-- Live blocks: keyed parts of the transcript's bottom that change in place.
--
-- A block is drawn under the last message, below the spinner and the
-- streaming reply, and above the queued-message cards. It stays until it is
-- removed. Setting a key that exists replaces that block where it is, so a
-- status that changes never adds lines to the transcript:
--
--   local live = rb.ui.live
--   live.set("myplugin.index", { text = "Indexing 3 of 10", style = "body.dim" })
--   live.update("myplugin.index", { text = "Indexing 4 of 10" })
--   live.remove("myplugin.index")
--
-- A block is one of:
--
--   { text = "...", style = "..." }   one line of text, `style` optional
--   { node = <render node> }          any render node
--   { render = function(ctx) ... }    drawn each frame from `ctx.state`,
--                                     `ctx.width`; returning nil hides it
--
-- `order` (default 50) places blocks, lower first, then by key. A block whose
-- `render` fails is skipped, and the failure shows in `live.failures[key]`.

local M = {}

local blocks = {}

-- The last error of each block whose `render` failed, by key.
M.failures = {}

local function check_key(key, fn)
  if type(key) ~= "string" or key == "" then
    error("rb.ui.live." .. fn .. ": the key must be a non-empty string", 3)
  end
end

local function check_block(block, fn)
  if type(block) ~= "table" then
    error("rb.ui.live." .. fn .. ": the block must be a table", 3)
  end
  local forms = 0
  for _, field in ipairs({ "text", "node", "render" }) do
    if block[field] ~= nil then forms = forms + 1 end
  end
  if forms ~= 1 then
    error("rb.ui.live." .. fn .. ": a block has exactly one of text, node or render", 3)
  end
  if block.text ~= nil and type(block.text) ~= "string" then
    error("rb.ui.live." .. fn .. ": text must be a string", 3)
  end
  if block.render ~= nil and type(block.render) ~= "function" then
    error("rb.ui.live." .. fn .. ": render must be a function", 3)
  end
  if block.order ~= nil and type(block.order) ~= "number" then
    error("rb.ui.live." .. fn .. ": order must be a number", 3)
  end
end

local function redraw()
  if rb.ui.request_redraw then rb.ui.request_redraw() end
end

-- Create the block `key`, or replace the one there. `opts.redraw = false`
-- asks for no frame: a block declared while the files load, before any frame.
function M.set(key, block, opts)
  check_key(key, "set")
  check_block(block, "set")
  local copy = {}
  for k, v in pairs(block) do copy[k] = v end
  blocks[key] = copy
  M.failures[key] = nil
  if not (type(opts) == "table" and opts.redraw == false) then redraw() end
end

-- Change some fields of the block `key`. Setting `text`, `node` or
-- `render` drops the other two. False when no block has the key.
function M.update(key, fields)
  check_key(key, "update")
  local block = blocks[key]
  if not block then return false end
  if type(fields) ~= "table" then
    error("rb.ui.live.update: the fields must be a table", 2)
  end
  local merged = {}
  for k, v in pairs(block) do merged[k] = v end
  if fields.text ~= nil or fields.node ~= nil or fields.render ~= nil then
    merged.text, merged.node, merged.render = nil, nil, nil
  end
  for k, v in pairs(fields) do merged[k] = v end
  check_block(merged, "update")
  blocks[key] = merged
  redraw()
  return true
end

-- Remove the block `key`. True when there was one.
function M.remove(key)
  check_key(key, "remove")
  if blocks[key] == nil then return false end
  blocks[key] = nil
  M.failures[key] = nil
  redraw()
  return true
end

-- A copy of the block `key`, or nil.
function M.get(key)
  local block = blocks[key]
  if not block then return nil end
  local copy = {}
  for k, v in pairs(block) do copy[k] = v end
  return copy
end

-- The keys, in the order the blocks are drawn.
function M.keys()
  local keys = {}
  for key in pairs(blocks) do keys[#keys + 1] = key end
  table.sort(keys, function(a, b)
    local oa, ob = blocks[a].order or 50, blocks[b].order or 50
    if oa ~= ob then return oa < ob end
    return a < b
  end)
  return keys
end

-- A line's spans may be plain strings, as in any render node; the
-- transcript lays out tables.
local function spans_as_tables(node)
  if type(node) ~= "table" or node.kind ~= "line" or type(node.spans) ~= "table" then
    return node
  end
  local plain = false
  for _, span in ipairs(node.spans) do
    if type(span) == "string" then plain = true break end
  end
  if not plain then return node end
  local copy = {}
  for k, v in pairs(node) do copy[k] = v end
  copy.spans = {}
  for i, span in ipairs(node.spans) do
    copy.spans[i] = type(span) == "string" and { text = span } or span
  end
  return copy
end

-- The render nodes to draw now, in order: `{ key = ..., node = ... }`.
-- `ctx` carries `state` and `width`.
function M.nodes(ctx)
  local out = {}
  for _, key in ipairs(M.keys()) do
    local block = blocks[key]
    local node
    if block.render then
      local ok, result = pcall(block.render, ctx)
      if ok then
        node = result
        M.failures[key] = nil
      else
        M.failures[key] = tostring(result)
      end
    elseif block.node then
      node = block.node
    else
      node = { kind = "line", spans = { { text = block.text, style = block.style or "body" } } }
    end
    if node ~= nil then out[#out + 1] = { key = key, node = spans_as_tables(node) } end
  end
  return out
end

return M
