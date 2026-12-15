-- Only a TUI with an empty prompt asks for a suggestion. Take the text
-- from the saved reply so clients cannot supply an arbitrary model prompt.
rb.plugin.setup(function(opts)
  local previous
  rb.rpc.register("next", function(params)
    if type(params) ~= "table" or type(params.id) ~= "string" or params.id == previous then
      return {}
    end
    local messages = rb.session.transcript().messages
    local answer
    for i = #messages, 1, -1 do
      local message = messages[i]
      local role = message.role:lower()
      if role == "user" then break end
      if role == "assistant" then
        if message.id == params.id then answer = message end
        break
      end
    end
    if not answer or previous == answer.id then return {} end
    local text
    for _, block in ipairs(answer.content) do
      if block.type == "tool_use" then return {} end
      if block.type == "text" and block.text:find("%S") then text = block.text end
    end
    if not text then return {} end
    previous = answer.id
    -- Limit the excerpt by code point so a long answer stays valid UTF-8.
    text = text:sub(utf8.offset(text, -1500) or 1)
    local ok, result = pcall(rb.model.complete, {
      model = opts.model, max_tokens = 48, timeout_ms = 4000,
      system = "Predict one short follow-up the user might type in response to this coding assistant reply. "
        .. "Use their language. Return only the message, with no quotes or commands. "
        .. "Do not give consent or authorize actions. If unclear, return NONE.",
      prompt = text,
    })
    if not ok then return {} end
    local hint = result.text:match("^%s*(.-)%s*$")
    if hint == "" or hint == "NONE" or #hint > 300 or hint:find("%c") or hint:find("^[/!]") then
      return {}
    end
    return { text = hint }
  end)
end)
