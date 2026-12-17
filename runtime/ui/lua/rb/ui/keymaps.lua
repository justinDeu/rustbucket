-- Default keymaps.

-- Input bindings (always active unless in approval mode) --------------------

rb.ui.keymap.set("insert", "<Enter>", "input.submit", {
  desc = "Submit the current input. During a turn it steers: the message joins the turn at its next step",
})

rb.ui.keymap.set("insert", "<A-Enter>", "input.queue", {
  desc = "Queue the input: it is sent when the running turn ends",
})

rb.ui.keymap.set("insert", "<C-Enter>", "input.send_now", {
  desc = "Stop the running turn and send the input now",
})

rb.ui.keymap.set("insert", "<S-Enter>", "input.insert_newline", {
  desc = "Insert a newline at the cursor",
})

rb.ui.keymap.set("insert", "<C-j>", "input.insert_newline", {
  desc = "Insert a newline at the cursor",
})

-- Ctrl+C and Ctrl+Z are the ways out and a no-op, bound in every mode that has
-- keys. They run ahead of the palette, search and code-block
-- mode. A mode that keeps no binding to `quit`, `cancel_or_exit` or
-- `input.clear_or_cancel` gets a load warning, and Ctrl+C still leaves there.
-- `input.clear_or_cancel` closes the palette, else clears the
-- input, else cancels the turn or quits (twice within
-- `rb.opt.ui.timing.cancel_double_press_ms`). `suspend` stops the process as a
-- shell does; the default swallows Ctrl+Z.
for _, mode in ipairs({ "insert", "normal", "approval", "search", "codeblock" }) do
  rb.ui.keymap.set(mode, "<C-c>", "input.clear_or_cancel", {
    desc = "Close the picker or palette, clear the input, cancel the turn, or quit",
  })
  rb.ui.keymap.set(mode, "<C-z>", "noop", {
    desc = "Swallowed. Bind it to `suspend` to stop the process",
  })
end

rb.ui.keymap.set("insert", "<C-p>", "command_palette", {
  desc = "Open command palette",
})

-- The completion popup owns the plain keys while it is open (Tab, Enter,
-- Esc, Up, Down). C-n moves from the home row beside them; C-p stays the
-- palette, so `autocomplete.prev` is Up or a binding of your own.
rb.ui.keymap.set("insert", "<C-n>", "autocomplete.next", {
  desc = "Select the next completion when the popup is open",
})

rb.ui.keymap.set("insert", "<C-g>", "input.edit", {
  desc = "Edit the input in $EDITOR",
})

rb.ui.keymap.set("insert", "<C-v>", "input.paste_image", {
  desc = "Attach a clipboard image. Backspace after its label removes it",
})

rb.ui.keymap.set("insert", "<A-v>", "input.paste_image", {
  desc = "Attach the image on the clipboard",
})

rb.ui.keymap.set("insert", "<C-f>", "search.enter", {
  desc = "Search the current transcript from the oldest match",
})

rb.ui.keymap.set("insert", "<C-r>", "search.reverse", {
  desc = "Search the current transcript from the newest match",
})

rb.ui.keymap.set("insert", "<Backspace>", "input.delete_before", {
  desc = "Delete previous character",
})

rb.ui.keymap.set("insert", "<Delete>", "input.delete_at", {
  desc = "Delete character under cursor",
})
rb.ui.keymap.set("insert", "<Up>", "input.move_up", {
  desc = "Move cursor up one line",
})

rb.ui.keymap.set("insert", "<Down>", "input.move_down", {
  desc = "Move cursor down one line",
})

rb.ui.keymap.set("insert", "<Left>", "input.move_left", {
  desc = "Move cursor left one character",
})

rb.ui.keymap.set("insert", "<Right>", "input.move_right", {
  desc = "Move cursor right one character",
})

rb.ui.keymap.set("insert", "<Home>", "input.move_start", {
  desc = "Move cursor to start of line",
})

rb.ui.keymap.set("insert", "<End>", "input.move_end", {
  desc = "Move cursor to end of line",
})


rb.ui.keymap.set("insert", "<C-w>", "input.delete_word_before", {
  desc = "Delete word before cursor",
})

rb.ui.keymap.set("insert", "<C-y>", "copy.last_message", {
  desc = "Copy last assistant message to clipboard",
})

rb.ui.keymap.set("insert", "<C-S-y>", "copy.code_block_mode", {
  desc = "Enter code block selection mode to copy a specific block",
})

rb.ui.keymap.set("insert", "<PageUp>", "transcript.page_up", {
  desc = "Scroll transcript up by one page",
})

rb.ui.keymap.set("insert", "<PageDown>", "transcript.page_down", {
  desc = "Scroll transcript down by one page",
})

rb.ui.keymap.set("insert", "<C-End>", "transcript.scroll_bottom", {
  desc = "Jump the transcript to the bottom and follow live output",
})


-- Enter normal (transcript navigation) mode from insert -----------------------

rb.ui.keymap.set("insert", "<Esc>", "input.interrupt_queue", {
  desc = "Interrupt for oldest queued input, or enter transcript navigation",
})


-- Thinking blocks: one line or the full text, in place, with no mode change.
for _, mode in ipairs({ "insert", "normal" }) do
  rb.ui.keymap.set(mode, "<C-o>", "transcript.thinking_toggle", {
    desc = "Show or fold all thinking, in place",
  })
end


-- Normal mode (transcript navigation + folding) -------------------------------
--
-- A capital-letter binding is the lowercase key plus shift: `G`, `<S-g>` and
-- `<S-G>` are one chord, and `g` is another. The runtime builds the same
-- chord however the terminal reports the key.

rb.ui.keymap.set("normal", "?", "help.open", {
  desc = "Show the commands and keys",
})

rb.ui.keymap.set("normal", "j", "transcript.cursor_next", {
  desc = "Move cursor to the next transcript item",
})

rb.ui.keymap.set("normal", "k", "transcript.cursor_prev", {
  desc = "Move cursor to the previous transcript item",
})

rb.ui.keymap.set("normal", "gg", "transcript.cursor_first", {
  desc = "Jump to the first transcript item",
})

rb.ui.keymap.set("normal", "<S-g>", "transcript.cursor_last", {
  desc = "Jump to the last transcript item",
})

rb.ui.keymap.set("normal", "<C-d>", "transcript.half_page_down", {
  desc = "Scroll transcript down half a page",
})

rb.ui.keymap.set("normal", "<C-u>", "transcript.half_page_up", {
  desc = "Scroll transcript up half a page",
})

rb.ui.keymap.set("normal", "<PageDown>", "transcript.page_down", {
  desc = "Scroll transcript down by one page",
})

rb.ui.keymap.set("normal", "<PageUp>", "transcript.page_up", {
  desc = "Scroll transcript up by one page",
})

rb.ui.keymap.set("normal", "<C-End>", "transcript.scroll_bottom", {
  desc = "Jump the transcript to the bottom and follow live output",
})

rb.ui.keymap.set("normal", "za", "transcript.toggle_fold", {
  desc = "Toggle the fold under the cursor",
})

rb.ui.keymap.set("normal", "<Space>", "transcript.toggle_fold", {
  desc = "Toggle the fold under the cursor",
})

rb.ui.keymap.set("normal", "o", "transcript.toggle_fold", {
  desc = "Toggle (open) the fold under the cursor",
})

rb.ui.keymap.set("normal", "c", "transcript.toggle_fold", {
  desc = "Toggle (close) the fold under the cursor",
})

rb.ui.keymap.set("normal", "z<S-r>", "transcript.open_all_folds", {
  desc = "Open all folds in the transcript",
})

rb.ui.keymap.set("normal", "z<S-m>", "transcript.close_all_folds", {
  desc = "Close all folds in the transcript",
})

rb.ui.keymap.set("normal", "i", "mode.insert_return", {
  desc = "Return to insert mode",
})

rb.ui.keymap.set("normal", "a", "mode.insert_return", {
  desc = "Return to insert mode",
})

rb.ui.keymap.set("normal", "<Enter>", "mode.insert_return", {
  desc = "Return to insert mode",
})

rb.ui.keymap.set("normal", "<Esc>", "input.interrupt_queue", {
  desc = "Interrupt for oldest queued input, or return to the input box",
})


-- Search navigation (only meaningful with an active committed query) ----------

rb.ui.keymap.set("normal", "n", "search.next", {
  desc = "Continue the search (older after Ctrl-R, newer after Ctrl-F)",
})

rb.ui.keymap.set("normal", "<S-n>", "search.prev", {
  desc = "Go the opposite way (newer after Ctrl-R, older after Ctrl-F)",
})


-- Approval mode ---------------------------------------------------------------
--
-- The native card's one-key choices, as its bottom border lists them: `y`
-- approves this call, `a` takes the always line (the standing grant `tab`
-- set), `n` denies, `t` denies with words the model reads as the call's
-- result, `e` edits the call's argument, `d` unfolds the whole body and `?`
-- shows the reviewer's rows (rule ids, the call id). The quiet gap after a
-- card appears, and the check that the card on screen is the card being
-- answered, apply to every one of these before it acts.

rb.ui.keymap.set("approval", "y", "approval.respond", {
  desc = "Approve this call",
})

rb.ui.keymap.set("approval", "a", "approval.respond_always", {
  desc = "Approve and always allow what the always line shows",
})

rb.ui.keymap.set("approval", "<Tab>", "approval.cycle_grant", {
  desc = "Cycle the always line's breadth and scope",
})

rb.ui.keymap.set("approval", "n", "approval.deny", {
  desc = "Deny the call",
})

rb.ui.keymap.set("approval", "t", "approval.deny_with_reason", {
  desc = "Deny with words the model reads as the call's result",
})

rb.ui.keymap.set("approval", "s", "approval.respond_session", {
  desc = "Approve for this session",
})

rb.ui.keymap.set("approval", "c", "approval.comment", {
  desc = "Approve once with a comment the model reads after the result",
})

rb.ui.keymap.set("approval", "e", "approval.edit", {
  desc = "Edit the plan, command or content in $EDITOR",
})

rb.ui.keymap.set("approval", "<C-g>", "approval.edit", {
  desc = "Edit the plan, command or content in $EDITOR",
})

rb.ui.keymap.set("approval", "d", "approval.toggle_details", {
  desc = "Show the whole command or diff, folded again when repeated",
})

rb.ui.keymap.set("approval", "?", "approval.details", {
  desc = "Show the call id, the matched rules and the mode",
})

for number = 1, 9 do
  rb.ui.keymap.set("approval", tostring(number), "approval.choose_" .. number, {
    desc = "Answer with option " .. number .. " of the card",
  })
end

rb.ui.keymap.set("approval", "<Esc>", "input.interrupt_queue", {
  desc = "Interrupt the turn for the oldest queued input",
})

rb.ui.keymap.set("approval", "j", "approval.scroll_down", {
  desc = "Scroll the card down",
})

rb.ui.keymap.set("approval", "<Down>", "approval.scroll_down", {
  desc = "Scroll the card down",
})

rb.ui.keymap.set("approval", "k", "approval.scroll_up", {
  desc = "Scroll the card up",
})

rb.ui.keymap.set("approval", "<Up>", "approval.scroll_up", {
  desc = "Scroll the card up",
})

rb.ui.keymap.set("approval", "<C-d>", "approval.page_down", {
  desc = "Page the card down",
})

rb.ui.keymap.set("approval", "<C-u>", "approval.page_up", {
  desc = "Page the card up",
})

-- Child control stays available while a batch is waiting for decisions.
rb.ui.keymap.set("approval", "g", "agents.control", {
  desc = "Select a running agent and change its live permission mode",
})

-- Transcript search ------------------------------------------------------------
--
-- Every key that is not bound here and types a character adds it to the query.

rb.ui.keymap.set("search", "<Esc>", "search.cancel", {
  desc = "Cancel the search and return to the draft",
})

rb.ui.keymap.set("search", "<Enter>", "search.commit", {
  desc = "Jump to the match, then use n to continue or N to go back",
})

rb.ui.keymap.set("search", "<Backspace>", "search.delete_char", {
  desc = "Delete the last character of the query",
})

rb.ui.keymap.set("search", "<C-o>", "search.toggle_thinking", {
  desc = "Include or skip collapsed thinking for this search",
})

for _, key in ipairs({ "<C-r>", "<Up>" }) do
  rb.ui.keymap.set("search", key, "search.prev", {
    desc = "Select an older match",
  })
end

for _, key in ipairs({ "<C-f>", "<Down>" }) do
  rb.ui.keymap.set("search", key, "search.next", {
    desc = "Select a newer match",
  })
end


-- Code block selection ---------------------------------------------------------

for _, key in ipairs({ "<Up>", "k" }) do
  rb.ui.keymap.set("codeblock", key, "codeblock.prev", {
    desc = "Highlight the previous code block",
  })
end

for _, key in ipairs({ "<Down>", "j" }) do
  rb.ui.keymap.set("codeblock", key, "codeblock.next", {
    desc = "Highlight the next code block",
  })
end

rb.ui.keymap.set("codeblock", "<Enter>", "codeblock.copy", {
  desc = "Copy the highlighted code block",
})

for _, key in ipairs({ "<Esc>", "q", "c" }) do
  rb.ui.keymap.set("codeblock", key, "codeblock.cancel", {
    desc = "Leave without copying",
  })
end
