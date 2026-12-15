local input = require("rb.ui.panels.input")
if type(input) ~= "table" then return end

local generation, answer = 0, nil
local function clear()
  generation, answer = generation + 1, nil
  input.suggestion, input.visible_suggestion = nil, nil
end

rb.ui.on("server.event", function(event)
  if event.type == "TurnReady" then
    local id, current = answer, generation
    answer = nil
    if not id or rb.ui.input.get().text ~= "" then return end
    rb.ui.request("suggestions", "next", { id = id }, {
      timeout_ms = 5000,
      on_reply = function(reply, err)
        if not err and generation == current and rb.ui.input.get().text == ""
          and type(reply) == "table" and type(reply.text) == "string" then
          input.suggestion = reply.text
          rb.ui.request_redraw()
        end
      end,
    })
  else
    clear()
    if event.type == "AssistantMessageFinished" then
      answer = event.payload.message.id
    end
  end
end, { types = {
  "AssistantMessageStart", "AssistantMessageFinished", "TurnCancelled", "TurnLimitReached",
  "Error", "TurnReady", "SessionOpened", "SessionRewound", "AttachAccepted", "Subscribed",
} })
rb.ui.on("turn.started", clear)

rb.ui.action.register("suggestions.accept", function()
  local hint = input.visible_suggestion
  if hint and rb.ui.input.get().text == "" then
    clear()
    rb.ui.input.set(hint)
  end
end)
rb.ui.keymap.set("insert", "<Tab>", "suggestions.accept", { desc = "Insert the suggested reply" })
