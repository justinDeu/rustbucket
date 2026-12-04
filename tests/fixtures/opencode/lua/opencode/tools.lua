-- Compact semantic read/search cards. Expanded cards and errors deliberately
-- fall through to the native renderer: output, diffs, denial details and folds
-- remain available, and no tool result is rewritten or inferred.
local M = {}
-- Only authoritative FileDiff payloads can become a split diff. At the
-- narrower content width the shipped unified renderer remains authoritative.
function M.split_diff(block, ctx)
  local result = ctx.result
  local files = result and result.display and result.display.diff
  if (ctx.width or 0) <= 120 or not files or #files == 0 or result.is_error
    or (ctx.fold and not ctx.fold.open) then return nil end
  local width = math.floor((ctx.width - 3) / 2)
  local rows = {}
  local function cell(value)
    value = rb.ui.text.ellipsize(tostring(value or ''):gsub('%c', ' '), width)
    return value .. string.rep(' ', math.max(0, width - rb.ui.text.width(value)))
  end
  local function pair(left, right, ls, rs)
    if #rows >= 80 then return end
    rows[#rows + 1] = { kind = 'line', spans = {
      { text = cell(left), style = ls or 'body.dim' },
      { text = ' │ ', style = 'body.dim' },
      { text = cell(right), style = rs or 'body.dim' },
    } }
  end
  for _, file in ipairs(files) do
    if #rows >= 80 then break end
    pair(file.path, file.path, 'oc.heading', 'oc.heading')
    for _, hunk in ipairs(file.hunks or {}) do
      if #rows >= 80 then break end
      pair('@@ -' .. tostring(hunk.old_start), '@@ +' .. tostring(hunk.new_start))
      local removed, added = {}, {}
      local function flush()
        for i = 1, math.max(#removed, #added) do
          pair(removed[i], added[i], 'diff.del', 'diff.ins')
        end
        removed, added = {}, {}
      end
      for _, line in ipairs(hunk.lines or {}) do
        if #rows >= 80 or #removed + #added >= 160 then break end
        if line.kind == 'remove' then removed[#removed + 1] = '- ' .. line.text
        elseif line.kind == 'add' then added[#added + 1] = '+ ' .. line.text
        else
          flush()
          pair('  ' .. line.text, '  ' .. line.text)
        end
      end
      flush()
    end
  end
  if #rows >= 80 then
    rows[#rows + 1] = { kind = 'text', text = '… diff preview limited to 80 rows', style = 'body.dim' }
  end
  return { kind = 'card', border = 'none', style = 'ui.tool.output', children = rows }
end
function M.setup()
  rb.opt.ui.transcript = {
    roles = {
      user = { prefix = '┃  ', continuation = '┃  ', padding_top = 1,
        padding_bottom = 1, band = true },
      assistant = { prefix = '', continuation = '', padding_top = 0,
        padding_bottom = 1, band = false },
    },
  }
  -- `tool.call` takes the whole card, keyed by tool name; nil falls through
  -- to the built-in card, and a drawn card owns the call's result.
  local function split_diff_hook(vm, ctx)
    if not vm.result then return nil end
    return M.split_diff({ id = vm.id, name = vm.tool }, {
      width = ctx.width,
      result = vm.result,
      fold = vm.fold,
    })
  end
  rb.ui.hook.set('tool.call', split_diff_hook, { key = 'edit_file' })
  rb.ui.hook.set('tool.call', split_diff_hook, { key = 'write_file' })
  local labels = { read_file = 'Read', glob = 'Glob', grep = 'Grep' }
  for name, label in pairs(labels) do
    rb.ui.hook.set('tool.call', function(vm, ctx)
      local result = vm.result
      if result and result.is_error then return nil end
      local args = vm.input
      if type(args) ~= 'table' then return nil end
      local target = args.path or args.pattern or ''
      if name == 'grep' or name == 'glob' then
        target = (args.pattern or '') .. ' in ' .. (args.path or '.')
      end
      local text = label .. ' ' .. tostring(target):gsub('%c', ' ')
      local width = math.max(1, (ctx.width or 80) - 6)
      if vm.fold and vm.fold.open then
        if name ~= 'read_file' or not result or type(result.text) ~= 'string' then return nil end
        local rows = { { kind = 'line', spans = { { text = text, style = 'ui.tool.label' } } } }
        for i, spans in ipairs(rb.ui.text.wrap({ { text = result.text:sub(1, 65536), style = 'body.dim' } }, width)) do
          if i > 80 then
            rows[#rows + 1] = { kind = 'text', text = '… output preview limited to 80 rows', style = 'body.dim' }
            break
          end
          rows[#rows + 1] = { kind = 'line', spans = spans }
        end
        return { kind = 'card', border = 'none', style = 'ui.tool.output', children = rows }
      end
      return { kind = 'line', spans = {
        { text = '   ' .. (result and '✓ ' or '~ '), style = result and 'oc.muted' or 'oc.mode' },
        { text = rb.ui.text.ellipsize(text, width), style = 'body.dim' },
      } }
    end)
  end
end
return M
