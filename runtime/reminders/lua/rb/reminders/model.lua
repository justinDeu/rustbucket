-- The user switched the model or the reasoning effort. The earlier assistant
-- messages in the transcript came from another model, which the new one
-- cannot tell on its own.
--
-- The seam never dedups a queued note, so A to B, B to A, A to B is three
-- notes.

local M = {}

M.KEY = "model"

-- The name of a model. Two providers can serve one model name, and then the
-- provider is part of the name.
local function names(from, to)
  if from.model == to.model and from.provider ~= to.provider then
    return from.provider .. "/" .. from.model, to.provider .. "/" .. to.model
  end
  return from.model, to.model
end

-- The note for a change, or nil when nothing the model could notice changed.
function M.text(from, to)
  local effort = to.effort and to.effort ~= "" and to.effort or nil
  if from.provider ~= to.provider or from.model ~= to.model then
    local was, now = names(from, to)
    local text = "The user switched the model from " .. was .. " to " .. now
    if effort then
      text = text .. " (effort " .. effort .. ")"
    end
    return text .. ". Earlier assistant messages came from " .. was .. "."
  end
  if effort and effort ~= from.effort then
    if from.effort and from.effort ~= "" then
      return "The user changed the reasoning effort from " .. from.effort .. " to " .. effort .. "."
    end
    return "The user set the reasoning effort to " .. effort .. "."
  end
  return nil
end

function M.install()
  rb.on("model.changed", function(ctx)
    if ctx.by ~= "user" then
      return
    end
    local text = M.text(ctx.from, ctx.to)
    if text then
      rb.inject.queue({ key = M.KEY, text = text })
    end
  end)
end

return M
