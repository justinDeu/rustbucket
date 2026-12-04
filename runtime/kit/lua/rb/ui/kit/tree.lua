-- Tree: nodes that open and close, flattened in Lua into a List so the
-- cursor moves over what is shown. Open state is kept by node id, so new
-- nodes keep what was open. Guides draw the depth.
--
--   local tree = rb.ui.kit.Tree.new({
--     nodes = {
--       { id = "ui", text = "ui", children = {
--         { id = "ui.kit", text = "kit", detail = "table" },
--       } },
--       { id = "tools", text = "tools", children = true },  -- loads on open
--     },
--     children = function(node) return load_children(node.id) end,
--   })
--   tree:on("toggle", function(_, node, open) end)
--   tree:on("submit", function(_, node, ctx) end)
--
-- A node is `{ id, text, detail?, hint?, icon?, children?, open?, value? }`.
-- `children` is a list, or `true` for children that `opts.children(node)`
-- returns the first time the node opens. `l` and Right open, `h` and Left
-- close (or go to the parent), Space and `o` toggle, Enter toggles a node with
-- children and submits a leaf (`submit_branches` submits both).

local List = require("rb.ui.kit.list")
local text = require("rb.ui.kit.text")

---@class rb.ui.kit.TreeNode
---@field id string|integer
---@field text string
---@field detail? string
---@field hint? string
---@field icon? string
---@field children? rb.ui.kit.TreeNode[]|true
---@field open? boolean Open at first.
---@field value? any

---@class rb.ui.kit.TreeOpts
---@field nodes? rb.ui.kit.TreeNode[]
---@field children? fun(node: rb.ui.kit.TreeNode): rb.ui.kit.TreeNode[] Children of a node whose `children` is `true`.
---@field guides? boolean Draw `│ ├ └` guides. Default true.
---@field indent? integer Cells per level without guides. Default 2.
---@field submit_branches? boolean Enter submits a node with children instead of toggling it.
---@field selected? string|integer The id the cursor starts on.
---@field empty? string
---@field styles? { guide?: string, toggle?: string, item?: string, selected?: string, detail?: string }

---@class rb.ui.kit.Tree: rb.ui.kit.List
local Tree = List:extend("Tree")

---@param opts rb.ui.kit.TreeOpts?
function Tree:init(opts)
  opts = opts or {}
  self._open = {}
  self._loaded = {}
  self._nodes = opts.nodes or {}
  Tree.super.init(self, {
    items = {},
    key = function(item) return item.id end,
    empty = opts.empty,
    styles = opts.styles,
    scrollbar = opts.scrollbar,
    scrolloff = opts.scrolloff,
  })
  for key, value in pairs(opts) do
    if self.opts[key] == nil then
      self.opts[key] = value
    end
  end
  self:_seed(self._nodes)
  self:_flatten(opts.selected)
end

-- Take the `open` flags of nodes not seen before.
function Tree:_seed(nodes)
  for _, node in ipairs(nodes) do
    if node.open and self._open[node.id] == nil then
      self._open[node.id] = true
    end
    if type(node.children) == "table" then
      self:_seed(node.children)
    end
  end
end

---Whether `node` has children, loaded or not.
---@param node rb.ui.kit.TreeNode
---@return boolean
function Tree:has_children(node)
  local c = node.children
  return c == true or (type(c) == "table" and #c > 0)
end

---The children of `node`, loading lazy ones once.
---@param node rb.ui.kit.TreeNode
---@return rb.ui.kit.TreeNode[]
function Tree:node_children(node)
  local c = node.children
  if type(c) == "table" then
    return c
  end
  if c == true then
    local loaded = self._loaded[node.id]
    if not loaded then
      loaded = self.opts.children and self.opts.children(node) or {}
      self._loaded[node.id] = loaded
      self:_seed(loaded)
    end
    return loaded
  end
  return {}
end

-- The shown nodes, in order, as list items with their depth and guides.
function Tree:_flatten(selected)
  local items = {}
  local parent_of = {}
  local function walk(nodes, depth, prefix, parent)
    local n = #nodes
    for i, node in ipairs(nodes) do
      local last = i == n
      local open = self._open[node.id] == true and self:has_children(node)
      items[#items + 1] = {
        id = node.id,
        text = node.text,
        detail = node.detail,
        hint = node.hint,
        icon = node.icon,
        node = node,
        depth = depth,
        last = last,
        prefix = prefix,
        open = open,
        branch = self:has_children(node),
      }
      parent_of[node.id] = parent
      if open then
        -- The roots draw no connector, so their column carries no guide.
        local carry = depth == 0 and "" or (last and "  " or "│ ")
        walk(self:node_children(node), depth + 1, prefix .. carry, node)
      end
    end
  end
  walk(self._nodes, 0, "", nil)
  self._parent_of = parent_of
  self:set_items(items, selected)
end

---Replace the nodes. The open state and the cursor stay by id.
---@param nodes rb.ui.kit.TreeNode[]
function Tree:set_nodes(nodes)
  self._nodes = nodes or {}
  self._loaded = {}
  self:_seed(self._nodes)
  self:_flatten()
end

---The node under the cursor.
---@return rb.ui.kit.TreeNode?
function Tree:node()
  local item = self:selected()
  return item and item.node or nil
end

---Whether node `id` is open.
---@param id string|integer
---@return boolean
function Tree:is_open(id)
  return self._open[id] == true
end

---Open or close node `id`. Emits `toggle` with the node and the new state.
---@param id string|integer
---@param open boolean? Set instead of flip.
---@return boolean changed
function Tree:toggle(id, open)
  local item
  for _, it in ipairs(self._items) do
    if it.id == id then
      item = it
      break
    end
  end
  if not item or not item.branch then
    return false
  end
  if open == nil then
    open = not self._open[id]
  end
  if (self._open[id] == true) == open then
    return false
  end
  self._open[id] = open or nil
  self:_flatten(id)
  self:emit("toggle", item.node, open)
  return true
end

---Forget the children loaded for node `id`, so the next open asks again.
---@param id string|integer
function Tree:reload(id)
  self._loaded[id] = nil
  self:_flatten()
end

-- Close the node, or go to its parent.
function Tree:_collapse()
  local item = self:selected()
  if not item then
    return
  end
  if item.open then
    self:toggle(item.id, false)
    return
  end
  local parent = self._parent_of[item.id]
  if parent then
    self:select(parent.id)
  end
end

-- Open the node, or step into its first child.
function Tree:_expand()
  local item, index = self:selected()
  if not item or not item.branch then
    return
  end
  if not item.open then
    self:toggle(item.id, true)
  elseif self._items[index + 1] and self._items[index + 1].depth > item.depth then
    self:move(1)
  end
end

---Submit the node under the cursor: emits `submit` with the node and `ctx`.
---@param ctx table?
---@return table? result
function Tree:submit(ctx)
  local node = self:node()
  if node then
    return self:emit("submit", node, ctx)
  end
  return nil
end

Tree.ACTIONS = setmetatable({
  expand = function(self) self:_expand() end,
  collapse = function(self) self:_collapse() end,
  toggle = function(self)
    local item = self:selected()
    if item then
      self:toggle(item.id)
    end
  end,
  submit = function(self, ctx)
    local item = self:selected()
    if not item then
      return true
    end
    if item.branch and not self.opts.submit_branches then
      self:toggle(item.id)
      return true
    end
    return self:submit(ctx) or true
  end,
  toggle_mark = function(self)
    local item = self:selected()
    if item then
      self:toggle(item.id)
    end
  end,
}, { __index = List.ACTIONS })

function Tree:keys()
  return {
    l = "expand",
    ["<Right>"] = "expand",
    h = "collapse",
    ["<Left>"] = "collapse",
    o = "toggle",
  }
end

---An item: guides, the open or closed mark, the label, the detail.
---@param item table
---@param ctx { width: integer, selected: boolean }
---@return rb.ui.kit.Line
function Tree:render_item(item, ctx)
  if self.opts.render_item then
    return self.opts.render_item(item, ctx)
  end
  local base = ctx.selected and self:style("selected", "ui.list.selected") or self:style("item", "ui.list.item")
  local line = text.line()
  line:append(ctx.selected and "▌" or " ", ctx.selected and self:style("marker", "ui.list.marker") or base)
  line:append(" ", base)
  if item.depth > 0 then
    if self.opts.guides ~= false then
      line:append(item.prefix .. (item.last and "└ " or "├ "), self:style("guide", "ui.rule"))
    else
      line:append(string.rep(" ", (self.opts.indent or 2) * item.depth), base)
    end
  end
  if item.branch then
    line:append(item.open and "▾ " or "▸ ", self:style("toggle", "ui.accent"))
  else
    line:append("  ", base)
  end
  if item.icon then
    line:append(item.icon .. " ", base)
  end
  line:append(item.text or "", base)
  local detail_style = ctx.selected and "ui.list.selected.detail" or self:style("detail", "ui.list.detail")
  if item.detail and item.detail ~= "" then
    line:append("  " .. item.detail, detail_style)
  end
  local hint = item.hint and item.hint ~= "" and (" " .. item.hint .. " ") or nil
  local room = ctx.width - (hint and text.width(hint) or 0)
  line = line:truncate(room):pad(room, base)
  if hint then
    line:append(hint, detail_style)
  end
  return line
end

return Tree
