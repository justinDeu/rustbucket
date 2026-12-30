//! API descriptors of the bindings the UI host installs.

use mlua::Lua;
use rb_lua::doc::{FnDoc, Phase, VmKind, register_all};

pub(super) fn register(lua: &Lua) -> mlua::Result<()> {
    register_all(lua, descriptors())
}

fn descriptors() -> Vec<FnDoc> {
    let mut docs = Vec::new();
    let mut add = |doc: FnDoc| docs.push(doc.vms(&[VmKind::Ui]));

    // rb.ui.state
    add(FnDoc::sig(
        "rb.ui.state.set_panel",
        "fun(panel_id: string, value: json)",
        "Keep a value for a panel. It outlives a frame and is passed back to the panel's renderer as `state`. A long list under `item_map` may be sent whole (`item_map = {...}`), or as `item_map_keep = n` with `item_map_tail = {...}` to keep the first n entries of the list sent before and append the tail (optional `item_map_len` is the expected length afterwards). With `item_map_unchanged = true` and no list, the last list stays. `get_panel` returns the list in the whole and tail forms.",
    ));
    add(FnDoc::sig(
        "rb.ui.state.get_panel",
        "fun(panel_id: string): json",
        "The value kept for a panel, or `nil`.",
    ));
    add(FnDoc::sig(
        "rb.ui.state.clear_panel",
        "fun(panel_id: string)",
        "Forget the value kept for a panel.",
    ));

    // rb.ui.viewport
    add(FnDoc::sig(
        "rb.ui.viewport.fixed_height",
        "fun(item_count: integer, item_height: integer, viewport_height: integer, scroll_offset: integer): table",
        "The window of items to draw when every item is the same height. Rows are integers up to 4,294,967,295.",
    ));
    add(FnDoc::sig(
        "rb.ui.viewport.variable_height",
        "fun(item_heights: integer[], viewport_height: integer, scroll_offset: integer): table",
        "The window of items to draw when each has its own height.",
    ));
    add(FnDoc::sig(
        "rb.ui.viewport.compensate_growth",
        "fun(scroll_offset: integer, prev_total: integer, new_total: integer): integer",
        "The scroll offset that keeps the same rows in view after the content grew.",
    ));

    // rb.ui.text, rb.ui.markdown, rb.ui.highlight
    add(FnDoc::sig(
        "rb.ui.text.graphemes",
        "fun(s: string): string[]",
        "Split text into extended grapheme clusters, keeping combining marks and emoji together.",
    ));
    add(FnDoc::sig(
        "rb.ui.text.width",
        "fun(s: string): integer",
        "The display width of a string in terminal cells.",
    ));
    add(FnDoc::sig(
        "rb.ui.text.search_ranges",
        "fun(text: string, query: string): integer[][]",
        "Find non-overlapping case-insensitive matches for transcript highlighting. Each pair gives the first and last byte in the original text, both inclusive and starting at 1 as in `string.find`. An empty query returns an empty list.",
    ));
    add(FnDoc::sig(
        "rb.ui.text.hash",
        "fun(s: string, upto: integer?): integer",
        "An integer cache key for a string, or for its first `upto` bytes.",
    ));
    add(FnDoc::sig(
        "rb.ui.text.wrap",
        "fun(spans: (string|table)[], width: integer, opts: { mode: string? }?): table[], integer[]",
        "Wrap styled spans into rows. `opts.mode` is `word` (default) or `char`. Returns the rows and each row's display width.",
    ));
    add(FnDoc::sig(
        "rb.ui.text.wrap_plain",
        "fun(text: string, width: integer, opts: { mode: string? }?): string[]",
        "Wrap one string into rows.",
    ));
    add(FnDoc::sig(
        "rb.ui.text.wrap_input",
        "fun(text: string, width: integer): string[]",
        "Wrap text into the rows the main input box wraps it into: at the last space that fits, inside a word wider than a row, and at each newline. At least one row.",
    ));
    add(FnDoc::sig(
        "rb.ui.text.ellipsize",
        "fun(s: string, max: integer, from_start: boolean?): string",
        "Cut a string to `max` terminal cells with a `…` where text was left out. `from_start` cuts the front instead, so the end of a path stays.",
    ));
    add(FnDoc::sig(
        "rb.ui.markdown.diagram",
        "fun(lang: string, source: string, width: integer): table?",
        "Request an enabled diagram preview. Returns text, a picture id and rows, or a status message.",
    ));
    add(FnDoc::sig(
        "rb.ui.markdown.diagram_health",
        "fun(): string[]",
        "The diagram features of this terminal.",
    ));
    add(FnDoc::sig(
        "rb.ui.markdown.parse",
        "fun(text: string, from: integer?): { blocks: table[], stable: integer, next: integer }",
        "Parse the Markdown of `text` from a byte offset into blocks. `stable` counts the leading blocks that appending cannot change.",
    ));
    add(FnDoc::sig(
        "rb.ui.markdown.rows",
        "fun(text: string, width: integer): table[]",
        "The rows of a finished Markdown text. The result is cached: do not change it.",
    ));
    add(FnDoc::sig(
        "rb.ui.markdown.new_stream",
        "fun(): table",
        "The state for one growing text. Hold one per stream and pass it to every `stream_rows` call.",
    ));
    add(FnDoc::sig(
        "rb.ui.markdown.stream_rows",
        "fun(stream: table, text: string, width: integer, first: table?, rest: table?): table[]",
        "The rows of the text so far, with `first` or `rest` spans in front. Only the unstable tail is laid out again.",
    ));
    add(FnDoc::sig(
        "rb.ui.markdown.layout_block",
        "fun(block: table, width: integer, state: table, out: table[]): table[]",
        "Lay out one block into `out`. Replace it to change a construct, then call `clear_cache`.",
    ));
    add(FnDoc::sig(
        "rb.ui.markdown.prefix_rows",
        "fun(rows: table[], first: table?, rest: table?, out: table[]): table[]",
        "Prepend spans to every line row: `first` on the first, `rest` on the others.",
    ));
    add(FnDoc::sig(
        "rb.ui.markdown.syntax_style",
        "fun(group: string): string",
        "The style name for a highlight group.",
    ));
    add(FnDoc::sig(
        "rb.ui.markdown.shell_tokens",
        "fun(tokens: table[]): table[]",
        "Split the shell grammar's `argument` runs by word into `number`, `path` and `argument` tokens.",
    ));
    add(FnDoc::sig(
        "rb.ui.markdown.clear_cache",
        "fun()",
        "Forget every cached layout.",
    ));
    add(FnDoc::sig(
        "rb.ui.highlight.lines",
        "fun(lang: string, code: string, from: integer?): table[]?",
        "One token list per line of `code`, each token `{ text, group }`. `nil` when the language is unknown.",
    ));
    add(FnDoc::sig(
        "rb.ui.highlight.stream",
        "fun(lang: string, lines: string[]): table[]?",
        "Highlight separate lines as one stream. `nil` when the language is unknown.",
    ));
    add(FnDoc::sig(
        "rb.ui.highlight.language",
        "fun(name: string): string?",
        "The canonical name of a language, or `nil`.",
    ));
    add(FnDoc::sig(
        "rb.ui.highlight.language_for_path",
        "fun(path: string): string?",
        "The language of a file by its extension, or `nil`.",
    ));

    // rb.ui.layout
    add(FnDoc::sig(
        "rb.ui.layout.register",
        "fun(id: string, spec: table)",
        "Register a layout tree. Panel leaves accept `when` and optional `measure` Lua function source: `function(state, width) return rows end`. A fresh restricted VM evaluates it each frame; zero hides, positive integers request bounded height, errors retain the declared constraint.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.ui.layout.replace",
        "fun(id: string, spec: table)",
        "Replace a registered layout.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.ui.layout.patch",
        "fun(id: string, spec: table)",
        "Change fields of a registered layout.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.ui.layout.activate",
        "fun(id: string)",
        "Switch to a layout.",
    ));
    add(FnDoc::sig(
        "rb.ui.layout.active",
        "fun(): string",
        "The id of the layout the screen is drawn from.",
    ));
    add(FnDoc::sig(
        "rb.ui.layout.list",
        "fun(): { id: string, owner: string }[]",
        "The layouts, by id, with the plugin, user or project that registered each.",
    ));
    add(FnDoc::sig(
        "rb.ui.layout.clear",
        "fun()",
        "Remove every layout.",
    ));

    // rb.ui.panel
    add(FnDoc::sig(
        "rb.ui.panel.register",
        "fun(id: string, spec: table)",
        "Register a panel with its `render` function and size hints. Optional `prepare(ctx)` returns intrinsic rows and a render closure for vertical `fit_content` leaves.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.ui.panel.replace",
        "fun(id: string, spec: table)",
        "Replace a registered panel.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.ui.panel.patch",
        "fun(id: string, spec: table)",
        "Change fields of a registered panel.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.ui.panel.disable",
        "fun(id: string)",
        "Switch a panel off.",
    ));
    add(FnDoc::sig(
        "rb.ui.panel.list",
        "fun(): { id: string, owner: string, replaced_by: string? }[]",
        "The panels, by id, with the owner that registered each and, when another owner replaced it, the one that holds it now.",
    ));
    add(FnDoc::sig(
        "rb.ui.panel.clear",
        "fun()",
        "Remove every panel.",
    ));

    // rb.ui.statusline
    add(FnDoc::sig(
        "rb.ui.statusline.register",
        "fun(id: string, spec: table)",
        "Register a statusline: the segment ids on its left, center and right.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.ui.statusline.patch",
        "fun(id: string, spec: table)",
        "Change the sides of a registered statusline.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.ui.statusline.segment",
        "fun(id: string, spec: { label: string, render: fun(state: table): table|string? })",
        "Register a statusline segment.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.ui.statusline.render",
        "fun(id: string, state: table, width: integer?): table",
        "Compose a statusline against a state table, as the status panel does.",
    ));
    add(FnDoc::sig(
        "rb.ui.statusline.segment_render",
        "fun(name: string, state: table): { text: string, style: string? }?",
        "Run one registered statusline segment against a state table. `nil` when no segment has that name or it renders no text.",
    ));

    // rb.ui.question
    add(FnDoc::sig(
        "rb.ui.question.view",
        "fun(): table",
        "The view-model of the question in front, or `nil` when none waits. Built in Rust from the question (`v = 1`): `id`, `kind` (`trust`, `grant`, `plugin`, `elicitation` or `model`), `title`, `body`, `source`, `url`, `default`, `options` (`{ { id, label, submits } }`), `fields` (`{ { name, title, description, type, required, default, values, labels, min, max, format } }`) and, for the model's `ask`, `items` (`{ { header, question, type, options = { { label, description, preview, recommended } }, allow_other, placeholder, multiline } }`). The card's own state (what is picked, what is typed) belongs to whoever draws it.",
    ));
    add(FnDoc::sig(
        "rb.ui.question.answer",
        "fun(id: string, answer: { choice: string, values: table? }): boolean, string?",
        "Answer the waiting question `id` with `choice`, one of its option ids, and the option's `values` when it submits them: for a question of kind `model`, `values = { answers = { ... } }`, one entry per item in order (`answer`, with `other` and `note` where they go). Returns `true` when the answer was sent, or `nil, err` when no such question waits or the answer is not one a call can send. The daemon checks every answer against its question; a refused answer leaves the question waiting and arrives as an error. `decline` sends the default instead.",
    ));
    add(FnDoc::sig(
        "rb.ui.question.decline",
        "fun(id: string): boolean, string?",
        "Answer the waiting question `id` with its default: what a run with nobody to ask picks, and what the card's Esc sends. Returns `true`, or `nil, err` when no such question waits.",
    ));

    // rb.ui.renderer
    add(FnDoc::sig(
        "rb.ui.renderer.register",
        "fun(id: string, spec: table)",
        "Register a transcript renderer for a block kind.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.ui.renderer.replace",
        "fun(id: string, spec: table)",
        "Replace a registered renderer.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.ui.renderer.disable",
        "fun(id: string)",
        "Switch a renderer off.",
    ));
    add(FnDoc::sig(
        "rb.ui.renderer.render",
        "fun(kind: string, block: table, ctx: table): table",
        "Render a block through the renderer registered for its kind.",
    ));

    add(FnDoc::sig(
        "rb.ui.renderer.generation",
        "fun(): integer",
        "Opaque presentation revision. Changes when a renderer is registered, replaced, disabled or cleared; caches should compare equality, not interpret its value.",
    ));
    add(FnDoc::sig(
        "rb.ui.renderer.height",
        "fun(node: table, width: integer): integer",
        "The painter's intrinsic flow height for a validated render tree at width, excluding floats. Lines are already laid out and do not wrap.",
    ));
    // rb.ui.keymap
    add(FnDoc::sig(
        "rb.ui.keymap.set",
        "fun(mode: string, key: string, action: string|table, opts: { context: string?, desc: string? }?)",
        "Bind a key sequence in a mode to an action. The binding belongs to the file or plugin that makes the call and takes its slot by rank: the user's files, then plugins from the session, the project, the user and the bundled set. A taken key is never an error. The claimant of the highest rank holds it, equal ranks go to the one that loaded first, and `rb.ui.keymap.list` and `/keys` show who lost. `desc` is the line `/keys` prints. An action that starts with / runs that slash command. A child's view uses the same modes and bindings as the main view. There, input.interrupt_queue (Esc, in any mode that binds it) returns from the input to main and interrupts no turn, and cancel_or_exit and input.clear_or_cancel (Ctrl-C) interrupt the child's turn, never the main session's, and never quit: with the child idle a double press goes up a level. agent.back visits the immediate parent. The ways out input.clear_or_cancel, cancel_or_exit (also input.cancel), quit and suspend run ahead of the palette, search and code-block mode (not ahead of the pickers, help, the jobs and MCP views, which keep fixed keys). insert, normal, approval, search and codeblock should each keep a key bound to quit, cancel_or_exit or input.clear_or_cancel; a mode without one loads with a warning and Ctrl+C still runs input.clear_or_cancel there. Modal modes: search (search.cancel, search.commit, search.delete_char, search.toggle_thinking; an unbound printable key types into the query) and codeblock (codeblock.prev, codeblock.next, codeblock.copy, codeblock.cancel). A binding in search or codeblock mode is a single key. rb.ui.keymap.clear() keeps the default bindings of search and codeblock; clear('search') drops one mode. The approval quiet gap and the card-on-screen check apply to every approval key.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.ui.keymap.unset",
        "fun(mode: string, key: string, opts: { context: string? }?)",
        "Leave a key empty. It records the wish at the caller's rank, so a key bound by a plugin or by the bundled defaults stays empty unless something of a higher rank binds it. Without a context it empties the key in every context of the mode. Replaces `disable`.",
    ));
    add(FnDoc::sig(
        "rb.ui.keymap.clear",
        "fun(mode: string?)",
        "Drop the bindings of every lower rank, now and as they load, except those of the modal modes search and codeblock, which keep their defaults. The caller's own earlier bindings go too; the ones it makes afterwards stay. With a mode, drop that mode's bindings, a modal mode included.",
    ));
    add(FnDoc::sig(
        "rb.ui.keymap.lookup",
        "fun(mode: string, action: string|table): string[]",
        "The key sequences bound to an action in a mode, as they are shown to the user. Keys left empty with `unset` and bindings limited to a context are left out.",
    ));
    add(FnDoc::sig(
        "rb.ui.keymap.list",
        "fun(): { mode: string, key: string, context: string?, action: string?, owner: string, desc: string?, shadowed: { owner: string, action: string? }[] }[]",
        "Every key somebody claimed, one row per slot of mode, key and context. `owner` is who holds the slot (`user`, `project` or `plugin:<name>`), `action` is nil when the holder left the key empty, and `shadowed` lists the claimants that lost it, highest rank first.",
    ));

    // rb.ui.command
    add(FnDoc::sig(
        "rb.ui.command.register",
        "fun(name: string, spec: table)",
        "Register a presentation command, run from the input as `/name`.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.ui.command.replace",
        "fun(name: string, spec: table)",
        "Replace a registered command.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.ui.command.disable",
        "fun(name: string)",
        "Switch a command off.",
    ));

    add(FnDoc::sig(
        "rb.ui.command.list",
        "fun(): { name: string, description: string, source: string, group: string?, offline_only: boolean, usage: string, aliases: string[], args: { name: string, required: boolean, description: string? }[], arg_hint: string? }[]",
        "The enabled commands that show in the palette and in help, by name. `group` is the heading help lists the command under, `usage` the line that calls it (`/rename <title>`). Commands the daemon lists (skills, MCP prompts, plugin commands) are among them once the session has told the UI.",
    ));

    // rb.ui.theme
    add(FnDoc::sig(
        "rb.ui.theme.register",
        "fun(id: string, spec: { palette?: table, styles?: table, links?: table<string, string>, extends?: string })",
        "Register a theme: a `palette` of named colors (`bg` and `fg` are required, paint every cell no style colors, and an `extends` theme inherits them) and named `styles`. A color word is a palette key, then one of Neovim's color names, so `\"red\"` is no terminal color. `ansi:N` is the terminal's. An unknown word in `styles` or a palette key that names nothing is an error. `links` maps a style name the theme does not define to the one it draws as (`[\"ui.picker.border\"] = \"ui.border\"`); a link's target resolves through every layer of its own.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.ui.theme.replace",
        "fun(id: string, spec: table)",
        "Replace a registered theme.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.ui.theme.resolve",
        "fun(name: string): string[]",
        "The names style `name` passes through in the active theme, itself first, down to the one that has a style or leads nowhere.",
    ));
    add(FnDoc::sig(
        "rb.ui.theme.generation",
        "fun(): integer",
        "A number bumped by every theme register, replace, `rb.ui.hl.set` and switch. A cache of styled rows keys on it; open windows render again once after a bump.",
    ));
    add(FnDoc::sig(
        "rb.ui.theme.set_theme",
        "fun(id: string)",
        "Make a theme the active one. An id with `-` or `_` names the same theme. A theme not \
         registered yet is loaded from `ui/themes/<id>.lua` on the runtime path.",
    ));
    add(FnDoc::sig(
        "rb.ui.theme.active",
        "fun(): string",
        "The id of the active theme. A cache of layouts keys on it.",
    ));
    add(FnDoc::sig(
        "rb.ui.theme.list",
        "fun(): string[]",
        "The ids of the registered themes, sorted.",
    ));

    // rb.ui.hl — the highlight layers.
    add(FnDoc::sig(
        "rb.ui.hl.set",
        "fun(name: string, spec: { fg?: string, bg?: string, sp?: string, bold?: boolean, italic?: boolean, underline?: boolean, undercurl?: boolean, strikethrough?: boolean, reverse?: boolean, dim?: boolean, link?: string, default?: boolean })",
        "Set highlight group `name`. Without `default` it is the user layer: it beats the active theme and survives theme switches. With `default` it declares the group (how a plugin does): the first default of a name stands, and the theme and user layers shadow it whatever the order of the sets. `link` names the group this one draws as, which resolves through every layer of its own. `false` clears a modifier over what lies under it in a stack, `NONE` clears a color, and an empty spec clears the user entry (`:hi clear Name`).",
    ));
    add(FnDoc::sig(
        "rb.ui.hl.get",
        "fun(name: string, opts: { link: boolean }?): table?",
        "The resolved spec of group `name`, or nil when no layer defines it. With `{ link = true }`, the winning entry as it stands: its own pairs, or its `link`.",
    ));
    add(FnDoc::sig(
        "rb.ui.hl.list",
        "fun(): string[]",
        "Every group name a layer defines — the user's, the active theme's, the defaults' — sorted.",
    ));
    add(FnDoc::sig(
        "rb.ui.hl.inspect",
        "fun(name: string): { layer: \"user\"|\"theme\"|\"default\"|\"none\", link_chain: string[], resolved: table }",
        "What resolving group `name` found: the layer the winning entry came from, the names the walk passed through (a link adds its target) and the resolved spec.",
    ));

    // rb.ui.welcome
    add(FnDoc::sig(
        "rb.ui.welcome.render",
        "fun(ctx: { state: table?, area: { width: integer, height: integer }? }): table",
        "The node of the first screen, shown while the conversation is empty. Replace it from init.lua to restyle the screen.",
    ));

    // The message layer (runtime/msg/ui/msg.lua). The reference is
    // runtime/doc/msg.md.
    add(FnDoc::sig(
        "rb.ui.msg.emit",
        "fun(msg: rb.ui.Msg): string|integer",
        "Emit a message and return its id. The same id again replaces that message where it sits: one history entry, and a shown message is updated in place rather than shown twice.",
    ));
    add(FnDoc::sig(
        "rb.ui.msg.notify",
        "fun(msg: rb.ui.Msg): string|integer",
        "`vim.notify` parity: emit with `kind = \"notify\"`, whatever kind the table names.",
    ));
    add(FnDoc::sig(
        "rb.ui.msg.auto_timeout",
        "fun(msg: rb.ui.Msg): integer",
        "How long a message with no `timeout_ms` of its own stays: the level's base time (4 s info, 6 s warn, 10 s error) and 70 ms for each character past the first 30, at most 30 s.",
    ));
    add(FnDoc::sig(
        "rb.ui.msg.update",
        "fun(id: string|integer, patch: table)",
        "Patch the message `id`: `progress` merges field by field, everything else replaces. A shown message's view hears of it and its timer starts again.",
    ));
    add(FnDoc::sig(
        "rb.ui.msg.dismiss",
        "fun(id: string|integer?)",
        "Take the message `id` down, or every shown message when `id` is nil. The history keeps what it holds, marked dismissed.",
    ));
    add(FnDoc::sig(
        "rb.ui.msg.history",
        "fun(query: rb.ui.msg.HistoryQuery|fun(msg: rb.ui.Msg): boolean?): rb.ui.Msg[]",
        "The messages the history holds, newest first, that the query accepts. The query's fields are a route filter's, plus `limit`; it may itself be a function that takes each record.",
    ));
    add(FnDoc::sig(
        "rb.ui.msg.clear",
        "fun()",
        "Empty the history ring. What a view shows stays up, and ids already handed out stay used.",
    ));
    add(FnDoc::sig(
        "rb.ui.msg.on",
        "fun(fn: fun()): { remove: fun() }",
        "Be told after every change: `emit`, `update`, `dismiss` and `clear` all report, once the change is in. Returns a handle with a `remove`. A listener runs inside the core and must not emit.",
    ));
    add(FnDoc::sig(
        "rb.ui.msg.view.register",
        "fun(name: string, view: rb.ui.msg.View)",
        "Register view `name`, a table of `show`, `update` and `dismiss`; registering a name again replaces the view.",
    ));
    add(FnDoc::sig(
        "rb.ui.msg.clear",
        "fun()",
        "Empty the history ring. What a view shows stays shown.",
    ));

    // The kit's flat entry points (runtime/kit/ui/kit.lua).
    add(FnDoc::sig(
        "rb.ui.select",
        "fun(items: any[], opts: rb.ui.SelectOpts?, on_choice: fun(item: any?, index: integer?, ctx: table): table?): rb.ui.kit.Win|string",
        "Ask for one of `items`, as `vim.ui.select`. Up to 12 items open a menu, more the native picker. `on_choice` gets the item and its index, or nil when cancelled; what it returns is a command result. Replace it to choose your way everywhere.",
    ));
    add(FnDoc::sig(
        "rb.ui.prompt",
        "fun(opts: rb.ui.PromptOpts?, on_done: fun(value: string?, ctx: table): table?): rb.ui.kit.Win",
        "Ask for a line of text, as `vim.ui.input`. `on_done` gets the value on Enter, or nil on Esc or Ctrl-c; what it returns is a command result. Replace it to ask your way everywhere.",
    ));
    add(FnDoc::sig(
        "rb.ui.confirm",
        "fun(opts: rb.ui.ConfirmOpts, on_choice: fun(index: integer?, ctx: table): table?): rb.ui.kit.Win",
        "Ask for one of a few choices, as Neovim's `confirm()`: `&` marks a hotkey. `on_choice` gets the index, or nil on Esc or Ctrl-c; what it returns is a command result. Replace it to ask your way everywhere.",
    ));

    add(FnDoc::sig(
        "rb.ui.input.geometry",
        "fun(width: integer, presentation: table?): table",
        "Native input frame insets, prefix_width and content_width in terminal cells. A `presentation` table (the merged geometry keys of one input state, `{ border, prompt, footer_hints, padding, frame }`) folds over the base `rb.opt.ui.input` options; without one the base geometry answers.",
    ));
    // rb.ui.input, rb.ui.mouse
    add(FnDoc::sig(
        "rb.ui.input.layout",
        "fun(text: string, cursor: integer?, width: integer, height: integer): table",
        "Wrap the input buffer for a width and say which rows to show and where the cursor is.",
    ));
    add(FnDoc::sig(
        "rb.ui.mouse.enable",
        "fun()",
        "Capture the mouse, so the wheel scrolls the transcript.",
    ));
    add(FnDoc::sig(
        "rb.ui.mouse.disable",
        "fun()",
        "Hand the mouse back to the terminal, which then selects text without Shift.",
    ));
    add(FnDoc::sig(
        "rb.ui.mouse.enabled",
        "fun(): boolean",
        "Whether the mouse is captured.",
    ));

    // rb.ui.tool_label: callable, with `set` bound where it is made
    add(FnDoc::sig(
        "rb.ui.tool_label",
        "fun(name: string): string",
        "The name a tool shows under in the transcript.",
    ));

    // rb.ui.hook, rb.ui.replace, rb.ui.surface
    add(FnDoc::sig(
        "rb.ui.hook.set",
        "fun(name: string, fn: fun(vm: table, ctx: table), opts: { key: string?, version: integer? }?)",
        "Register a hook of a surface. `name` is `<surface>.<hook>`; `key` narrows it to one call (`shell` for a tool call); `version` is the surface version the hook was written against, and a mismatch is a load error. The hook runs before lower-rank hooks and the built-in: return `nil` to fall through to `ctx.default()`, `false` to draw nothing, or a node, which stands. See runtime/doc/surfaces.md.",
    ));
    add(FnDoc::sig(
        "rb.ui.hook.del",
        "fun(name: string, key: string?): integer",
        "Take the hooks the caller set on `name` — on `key`, or on every key when no key is given — and return how many went.",
    ));
    add(FnDoc::sig(
        "rb.ui.hook.list",
        "fun(): table",
        "Every registered hook as `{ name, key, owner, version, calls, max_us, over_budget, disabled, last_error }`.",
    ));
    add(FnDoc::sig(
        "rb.ui.hook.generation",
        "fun(): integer",
        "The hook generation, moved by every set, del and disable. Part of the cache key of a hook result.",
    ));
    add(FnDoc::sig(
        "rb.ui.hook.call",
        "fun(name: string, key: string, vm: table, builtin: fun?, width: integer?): any",
        "Run the chain of `name` on `key` over `vm` to `builtin` (the built-in draw), the wrapper every hook call goes through: caching, budgets and the error path included. `width` defaults to the screen width.",
    ));
    add(FnDoc::sig(
        "rb.ui.replace",
        "fun(id: string, spec: table)",
        "Take a surface over: `spec.show(vm, ctx)` draws the whole surface. The surface must allow it (`replace = true` in its definition), and the claim settles by rank like every other slot.",
    ));
    add(FnDoc::sig(
        "rb.ui.restore",
        "fun(id: string): boolean",
        "Take a surface's replacement down and draw the built-in again. Whether one was there.",
    ));
    add(FnDoc::sig(
        "rb.ui.surface.define",
        "fun(id: string, spec: { version: integer, groups: string[], option: table, hooks: table, replace: boolean? })",
        "Define a surface: the vm `version` hooks declare, the highlight group parts it owns, its option defaults (the whole option table of a surface no file under `runtime/ui/options/` backs), and its hooks as `<hook> = \"row\" | \"card\" | { class = ..., keys = ... }`. `replace = true` lets `rb.ui.replace` take it over.",
    ));
    add(FnDoc::sig(
        "rb.ui.surface.get",
        "fun(id: string): table?",
        "The definition of a surface: `version`, `groups`, `option`, `hooks`, `replace`, `owner`, `source`, and `replacement` — the owner key of the replacement that took it over, `nil` when the built-in draws. `nil` when no such surface.",
    ));
    add(FnDoc::sig(
        "rb.ui.surface.list",
        "fun(): string[]",
        "The ids of the defined surfaces.",
    ));
    add(FnDoc::sig(
        "rb.ui.surface.opt",
        "fun(surface: string, key: string, vm: table): any",
        "An option value of a surface: the effective `rb.opt.ui.<surface>` (the spec file's defaults with the user's patches) over the definition's declared defaults. A function value runs through the hook wrapper, with the file's default as its fallback.",
    ));
    add(FnDoc::sig(
        "rb.ui.surface.opt_generation",
        "fun(): integer",
        "A number that moves whenever any option is patched. A script that caches what options resolved to keys the cache on it.",
    ));

    // rb.dictation
    add(FnDoc::sig(
        "rb.dictation.setup",
        "fun(opts: table)",
        "Configure dictation: the recorder, the model and refinement.",
    ));
    add(FnDoc::sig(
        "rb.dictation.enable",
        "fun()",
        "Turn dictation on.",
    ));
    add(FnDoc::sig(
        "rb.dictation.disable",
        "fun()",
        "Turn dictation off. A recording in flight keeps going until the UI action dictation.cancel runs, which /dictation off does.",
    ));
    add(FnDoc::sig(
        "rb.dictation.enabled",
        "fun(): boolean",
        "Whether dictation is on.",
    ));
    add(FnDoc::sig(
        "rb.dictation.set_model",
        "fun(name: string?)",
        "Choose the speech model, or the default with `nil`.",
    ));
    add(FnDoc::sig(
        "rb.dictation.refine_enable",
        "fun()",
        "Turn transcript refinement on.",
    ));
    add(FnDoc::sig(
        "rb.dictation.refine_disable",
        "fun()",
        "Turn transcript refinement off.",
    ));
    add(FnDoc::sig(
        "rb.dictation.doctor",
        "fun(): string",
        "Check what dictation needs and return the report as text.",
    ));
    add(FnDoc::sig(
        "rb.dictation.available",
        "fun(): boolean",
        "Whether this UI can record. False in an isolated UI such as the headless driver, which has no microphone.",
    ));
    add(FnDoc::sig(
        "rb.dictation.install_help",
        "fun(): string",
        "How to install the recorder and the speech engine, as text.",
    ));
    docs
}

#[cfg(test)]
mod tests {
    use crate::lua::UiLuaHost;

    #[test]
    fn every_ui_binding_has_a_descriptor() {
        let host = UiLuaHost::new().expect("host");
        host.load_stdlib().expect("stdlib");
        let coverage = rb_lua::doc::check(&host.lua).expect("check");
        assert!(coverage.is_complete(), "{coverage:#?}");
    }
}
