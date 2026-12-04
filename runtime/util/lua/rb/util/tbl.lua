local M = {}

---Copy every field of `source` into `target`, in place. A `nil` source copies nothing.
---@param target table
---@param source table|nil
---@return table target
function M.extend(target, source)
  for key, value in pairs(source or {}) do
    target[key] = value
  end
  return target
end

---Copy a value and every table inside it. Shared tables stay shared in the copy,
---and a cycle is copied once. Metatables are not copied. Functions and userdata are kept as they are.
---@generic T
---@param value T
---@return T
function M.deep_copy(value)
  local seen = {}
  local function copy(v)
    if type(v) ~= "table" then
      return v
    end
    if seen[v] then
      return seen[v]
    end
    local out = {}
    seen[v] = out
    for key, inner in pairs(v) do
      out[copy(key)] = copy(inner)
    end
    return out
  end
  return copy(value)
end

---Show a value on one line: lists as `[a, b]`, maps as `{ key: value }` with sorted keys, strings quoted, `nil` as `null`.
---@param value any
---@return string
function M.inspect(value)
  local value_type = type(value)
  if value_type == "table" then
    local is_array = true
    local max_index = 0
    for key, _ in pairs(value) do
      if type(key) ~= "number" then
        is_array = false
        break
      end
      if key > max_index then
        max_index = key
      end
    end
    local parts = {}
    if is_array then
      for index = 1, max_index do
        parts[#parts + 1] = M.inspect(value[index])
      end
      return "[" .. table.concat(parts, ", ") .. "]"
    end
    local keys = {}
    for key, _ in pairs(value) do
      keys[#keys + 1] = tostring(key)
    end
    table.sort(keys)
    for _, key in ipairs(keys) do
      parts[#parts + 1] = string.format("%s: %s", key, M.inspect(value[key]))
    end
    return "{ " .. table.concat(parts, ", ") .. " }"
  elseif value_type == "string" then
    return string.format("%q", value)
  elseif value == nil then
    return "null"
  end
  return tostring(value)
end

return M
