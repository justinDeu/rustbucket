-- The UI half of the vim plugin: the normal-mode keys, the mode segment and
-- the cursor shape. The state machine is `vim.dispatch`
-- (`lua/vim/dispatch.lua`); every key here is one call into it.
--
-- Insert mode keeps the runtime's own keys: nothing is bound there, so
-- Esc still interrupts or enters normal mode exactly as it always did.

local dispatch = require("vim.dispatch")

-- One binding per key, each with its own closure that names the key.
local function feed(key)
  return function()
    dispatch.feed(key)
  end
end

-- A key the runtime owns (search, folds, help, paging): it goes where it
-- always went, unless a vim count, operator or visual range is open.
local function forward(key, action)
  return function()
    dispatch.key_or_forward(key, action)
  end
end

-- Every other printable character is bound too: the character a find or a
-- replace waits for (`f"`, `r(`), the object an operator's i/a names
-- (`ci"`, `ca(`) and the character a count is typed for all reach the
-- dispatcher. With no vim state open, a key the runtime owns still goes
-- where it always went. `g` and `z` stay unbound: they open two-key
-- sequences (our `gg`, the runtime's `za` and fold keys) that a single-key
-- binding would cut off. `<` and `>` cannot be named as single keys (the
-- notation reads them as the start of `<…>`), so the angle-bracket objects
-- are out.
local RUNTIME_CHARS = {
  n = "search.next",
  N = "search.prev",
  ["?"] = "help.open",
}
for code = 33, 126 do
  local key = string.char(code)
  if key ~= "g" and key ~= "z" and key ~= "<" and key ~= ">" then
    rb.ui.keymap.set("normal", key, forward(key, RUNTIME_CHARS[key]), {
      desc = "Vim: the character a count, operator or find waits for; else "
        .. (RUNTIME_CHARS[key] and "the key's own action" or "nothing"),
    })
  end
end

-- Left-right motions.
for _, key in ipairs({ "h", "l", "<Left>", "<Right>" }) do
  local word = (key == "h" or key == "<Left>") and "left" or "right"
  rb.ui.keymap.set("normal", key, feed(key), {
    desc = "Move the input cursor " .. word,
  })
end

-- Up and down keep the column, as vim's j and k do.
for _, key in ipairs({ "j", "k", "<Up>", "<Down>" }) do
  local word = (key == "j" or key == "<Down>") and "down" or "up"
  rb.ui.keymap.set("normal", key, feed(key), {
    desc = "Move the input cursor " .. word .. ", keeping the column",
  })
end

-- Word and line motions.
rb.ui.keymap.set("normal", "w", feed("w"), { desc = "Next word start" })
rb.ui.keymap.set("normal", "W", feed("W"), { desc = "Next WORD start" })
rb.ui.keymap.set("normal", "b", feed("b"), { desc = "Previous word start" })
rb.ui.keymap.set("normal", "B", feed("B"), { desc = "Previous WORD start" })
rb.ui.keymap.set("normal", "e", feed("e"), { desc = "End of word" })
rb.ui.keymap.set("normal", "E", feed("E"), { desc = "End of WORD" })
rb.ui.keymap.set("normal", "0", feed("0"), { desc = "Start of line (with a count: the digit)" })
rb.ui.keymap.set("normal", "^", feed("^"), { desc = "First non-blank of the line" })
rb.ui.keymap.set("normal", "$", feed("$"), { desc = "End of line" })
rb.ui.keymap.set("normal", "gg", feed("gg"), { desc = "First line (with a count: that line)" })
rb.ui.keymap.set("normal", "G", feed("G"), { desc = "Last line (with a count: that line)" })

-- Find: the next key names the character.
rb.ui.keymap.set("normal", "f", feed("f"), { desc = "To the next occurrence of a character" })
rb.ui.keymap.set("normal", "F", feed("F"), { desc = "To the previous occurrence of a character" })
rb.ui.keymap.set("normal", "t", feed("t"), { desc = "Before the next occurrence of a character" })
rb.ui.keymap.set("normal", "T", feed("T"), { desc = "After the previous occurrence of a character" })
rb.ui.keymap.set("normal", ";", feed(";"), { desc = "Repeat the last find" })
rb.ui.keymap.set("normal", ",", feed(","), { desc = "Repeat the last find the other way" })

-- Counts: a leading digit starts one, 0 alone is the line start.
for digit = 1, 9 do
  local key = tostring(digit)
  rb.ui.keymap.set("normal", key, feed(key), {
    desc = "Count digit: the next motion or operator runs this many times",
  })
end

-- Operators take a motion, a doubled form or a text object.
rb.ui.keymap.set("normal", "d", feed("d"), { desc = "Delete: waits for a motion, d, or an object" })
rb.ui.keymap.set("normal", "c", feed("c"), { desc = "Change: waits for a motion, c, or an object" })
rb.ui.keymap.set("normal", "y", feed("y"), { desc = "Yank: waits for a motion, y, or an object" })

-- Deletes and changes with no motion to name.
rb.ui.keymap.set("normal", "x", feed("x"), { desc = "Delete the character under the cursor" })
rb.ui.keymap.set("normal", "X", feed("X"), { desc = "Delete the character before the cursor" })
rb.ui.keymap.set("normal", "D", feed("D"), { desc = "Delete to the end of the line" })
rb.ui.keymap.set("normal", "C", feed("C"), { desc = "Change to the end of the line" })

-- Registers, undo, repeat.
rb.ui.keymap.set("normal", "p", feed("p"), { desc = "Paste the register after the cursor" })
rb.ui.keymap.set("normal", "P", feed("P"), { desc = "Paste the register before the cursor" })
rb.ui.keymap.set("normal", "u", feed("u"), { desc = "Undo the last change of the input" })
rb.ui.keymap.set("normal", "<C-r>", feed("<C-r>"), { desc = "Redo" })
rb.ui.keymap.set("normal", ".", feed("."), { desc = "Repeat the last change" })

-- Case, joins and replace.
rb.ui.keymap.set("normal", "~", feed("~"), { desc = "Switch the case of the character" })
rb.ui.keymap.set("normal", "J", feed("J"), { desc = "Join the line with the next" })
rb.ui.keymap.set("normal", "r", feed("r"), { desc = "Replace the character: waits for one" })

-- Ways into insert mode.
rb.ui.keymap.set("normal", "i", feed("i"), { desc = "Insert at the cursor" })
rb.ui.keymap.set("normal", "a", feed("a"), { desc = "Insert after the cursor" })
rb.ui.keymap.set("normal", "I", feed("I"), { desc = "Insert at the first non-blank" })
rb.ui.keymap.set("normal", "A", feed("A"), { desc = "Insert at the end of the line" })
rb.ui.keymap.set("normal", "o", feed("o"), { desc = "Open a line below and insert" })
rb.ui.keymap.set("normal", "O", feed("O"), { desc = "Open a line above and insert" })

-- Visual mode: the motions extend the selection.
rb.ui.keymap.set("normal", "v", feed("v"), { desc = "Visual mode: select characters" })

-- Enter submits as it does in insert mode.
rb.ui.keymap.set("normal", "<Enter>", feed("<Enter>"), {
  desc = "Submit the current input. During a turn it steers",
})

-- Esc leaves visual mode or a count; in plain normal mode it does what it
-- always did: interrupt for the oldest queued input, or return to insert.
rb.ui.keymap.set("normal", "<Esc>", feed("<Esc>"), {
  desc = "Leave visual mode or a pending count, else the input's own Esc",
})

-- Keys the runtime keeps when no vim state is open.
rb.ui.keymap.set("normal", "n", forward("n", "search.next"), {
  desc = "Next transcript search match",
})
rb.ui.keymap.set("normal", "N", forward("N", "search.prev"), {
  desc = "Previous transcript search match",
})
rb.ui.keymap.set("normal", "?", forward("?", "help.open"), {
  desc = "Show the commands and keys",
})
rb.ui.keymap.set("normal", "<Space>", forward("<Space>", "transcript.toggle_fold"), {
  desc = "Toggle the fold under the cursor",
})
rb.ui.keymap.set("normal", "<C-d>", forward("<C-d>", "transcript.half_page_down"), {
  desc = "Scroll the transcript down half a page",
})
rb.ui.keymap.set("normal", "<C-u>", forward("<C-u>", "transcript.half_page_up"), {
  desc = "Scroll the transcript up half a page",
})
rb.ui.keymap.set("normal", "<PageDown>", forward("<PageDown>", "transcript.page_down"), {
  desc = "Scroll the transcript down one page",
})
rb.ui.keymap.set("normal", "<PageUp>", forward("<PageUp>", "transcript.page_up"), {
  desc = "Scroll the transcript up one page",
})

-- The runtime's Ctrl bindings of insert mode keep their meaning in normal
-- mode: they edit the input or the session (the $EDITOR, the palette, the
-- paste), not the text, so they are not vim's keys. A pending count or
-- operator is dropped and the action runs. `<C-r>` is the one Ctrl key the
-- plugin owns: redo, in normal mode only.
local OWNED_KEYS = {
  ["<C-g>"] = "input.edit",
  ["<C-p>"] = "command_palette",
  ["<C-v>"] = "input.paste_image",
  ["<A-v>"] = "input.paste_image",
  ["<C-f>"] = "search.enter",
  ["<C-w>"] = "input.delete_word_before",
  ["<C-y>"] = "copy.last_message",
  ["<C-S-y>"] = "copy.code_block_mode",
  ["<C-j>"] = "input.insert_newline",
  ["<C-Enter>"] = "input.send_now",
  ["<A-Enter>"] = "input.queue",
}
for key, action in pairs(OWNED_KEYS) do
  rb.ui.keymap.set("normal", key, function()
    dispatch.key_owned(action)
  end, {
    desc = "The input's own key; a pending count or operator is dropped",
  })
end

-- The mode segment: what vim calls the state of the input, next to the
-- runtime's own mode chip. Nothing in insert mode.
rb.ui.statusline.segment("vim", {
  render = function(state)
    local mine = dispatch.state
    if mine.mode == "normal" and mine.visual then
      return { text = " -- VISUAL -- ", style = "ui.statusline.mode.visual" }
    end
    local mode = (state.ui or {}).mode
    if mode == "normal" and mine.mode == "normal" then
      return { text = " -- NORMAL -- ", style = "ui.statusline.mode.normal" }
    end
    return nil
  end,
})

-- The surface mode is the truth; the dispatcher follows it.
rb.ui.on("mode.changed", function(ctx)
  dispatch.on_mode(ctx.to)
end)

-- The runtime started one of its own key sequences (a `z` prefix): a
-- character our side was waiting for will not arrive.
rb.ui.on("keys.pending", function()
  dispatch.on_keys_pending()
end)

rb.plugin.setup(function(opts)
  opts = opts or {}
  dispatch.setup(opts)
  if opts.segment ~= false then
    rb.ui.statusline.insert("default", "left", "vim", { after = "mode" })
  end
end)
