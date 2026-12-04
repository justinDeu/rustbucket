-- The transcript view: the message is a command's answer, and the
-- transcript is where it belongs. `show` puts the block in the transcript
-- through `rb.ui.transcript.report`, drawn by the `content.command_notice`
-- renderer — exactly where a UI with no msg layer puts it. No window, no
-- timer to serve: the message is history the moment it is reported.
--
-- A message with a `node` reports the node; one with text only reports the
-- text as the block's first line. `update` and `dismiss` do nothing: an
-- answer is said once.

local M = {}

---Report the message in the transcript.
function M.show(msg)
  if type(msg.node) == "table" then
    rb.ui.transcript.report(msg.node)
  elseif type(msg.text) == "string" and msg.text ~= "" then
    rb.ui.transcript.report({ text = msg.text })
  end
end

function M.update() end

function M.dismiss() end

return M
