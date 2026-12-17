---@meta
-- The types of rb.ui.kit, for lua-language-server. `rustbucket types` writes them
-- beside the rest of the stubs. The reference is runtime/doc/kit.md.

---@alias rb.ui.kit.Level "ok"|"info"|"warn"|"err"
---@alias rb.ui.kit.Span { text: string, style?: string }
---@alias rb.ui.kit.Spans (string|rb.ui.kit.Span)[]
---@alias rb.ui.kit.KeySpec string|fun(ctx: rb.ui.WinCtx): any|false|{ [1]: string|fun(ctx: rb.ui.WinCtx): any, desc?: string }
---@alias rb.ui.kit.Action "close"|"cancel"|"submit"|"next"|"prev"|"first"|"last"|"page_down"|"page_up"|"scroll_down"|"scroll_up"|"scroll_half_down"|"scroll_half_up"|"focus_next"|"focus_prev"|"tab_next"|"tab_prev"|"tab_1"|"tab_2"|"tab_3"|"tab_4"|"tab_5"|"tab_6"|"tab_7"|"tab_8"|"tab_9"|"toggle_mark"|"toggle_help"|"expand"|"collapse"|"toggle"

---@class rb.ui.kit.Handle
---@field remove fun()

---@class rb.ui.kit.Object
---@field name string
---@field class rb.ui.kit.Object
---@field super rb.ui.kit.Object
local Object = {}

---A class that extends this one. `Class.new(...)` makes an instance and
---calls `init(...)` on it.
---@param name string
---@return table
function Object:extend(name) end

---@param class table
---@return boolean
function Object:is(class) end

---@class rb.ui.kit.Component: rb.ui.kit.Object
---@field opts table
---@field parent rb.ui.kit.Component?
---@field focused boolean
---@field ACTIONS? table<string, fun(self: rb.ui.kit.Component, ctx: table?): boolean?>
local Component = {}

---@param opts table?
function Component:init(opts) end
---@param ctx { area: { width: integer, height: integer }, state?: table }
---@return table node
function Component:render(ctx) end
---@return rb.ui.kit.Component[]
function Component:children() end
---@return rb.ui.kit.Component?
function Component:focused_child() end
---@param child rb.ui.kit.Component?
---@return rb.ui.kit.Component?
function Component:adopt(child) end
---@return table<string, rb.ui.kit.KeySpec>?
function Component:keys() end
---@return table<string, fun(self: rb.ui.kit.Component, ctx: table?): boolean?>
function Component:actions() end
---@param name rb.ui.kit.Action|string
---@return boolean
function Component:handles(name) end
---@param name rb.ui.kit.Action|string
---@param ctx table?
---@return boolean handled
---@return table? result A command result the action returned.
function Component:action(name, ctx) end
---@param event string
---@param fn fun(self: rb.ui.kit.Component, ...: any): boolean?
---@return rb.ui.kit.Handle
function Component:on(event, fn) end
---Emit `event`, bubbling up. A handler returning `false` stops it; one
---returning a table (a command result) stops it and `emit` returns the table.
---@param event string
---@param ... any
---@return table? result
function Component:emit(event, ...) end
---@return rb.ui.kit.Win?
function Component:window() end
function Component:redraw() end
---@param part string
---@param default string
---@return string
function Component:style(part, default) end
function Component:focus() end
function Component:blur() end

---@class rb.ui.kit.Line
---@field kind "line"
---@field spans rb.ui.kit.Span[]
---@field align? "left"|"center"|"right"
local Line = {}
---@param spans (rb.ui.kit.Spans|string)?
---@param opts { align?: "left"|"center"|"right" }?
---@return rb.ui.kit.Line
function Line.new(spans, opts) end
---@param text string
---@param style string?
---@return rb.ui.kit.Line
function Line:append(text, style) end
---@return string
function Line:text() end
---@return integer
function Line:width() end
---@param width integer
---@return rb.ui.kit.Line
function Line:truncate(width) end
---@param width integer
---@param style string?
---@return rb.ui.kit.Line
function Line:pad(width, style) end

---@class rb.ui.kit.text
local text = {}
---@param s string
---@return integer
function text.width(s) end
---@param text string
---@param style string?
---@return rb.ui.kit.Span
function text.span(text, style) end
---@param s string
---@param width integer
---@param from_start boolean?
---@return string
function text.ellipsize(s, width, from_start) end
---@param s string
---@param width integer
---@param align ("left"|"right"|"center")?
---@return string
function text.pad(s, width, align) end
---@param spans (rb.ui.kit.Spans|string)?
---@param opts { align?: "left"|"center"|"right" }?
---@return rb.ui.kit.Line
function text.line(spans, opts) end
---@param value any
---@return boolean
function text.is_line(value) end
---@param content string|rb.ui.kit.Spans
---@param width integer
---@param opts { hang?: integer, mode?: "word"|"char" }?
---@return rb.ui.kit.Line[]
function text.wrap(content, width, opts) end
---@param width integer
---@param opts { text?: string, align?: "left"|"center"|"right", char?: string, style?: string, text_style?: string }?
---@return rb.ui.kit.Line
function text.rule(width, opts) end
---@param text string|integer
---@param level rb.ui.kit.Level?
---@return rb.ui.kit.Span
function text.badge(text, level) end
---@param rows { [1]: string, [2]: string|rb.ui.kit.Spans|rb.ui.kit.Line|nil, style?: string, key_style?: string }[]
---@param opts { width?: integer, key_width?: integer, gap?: integer, key_style?: string, value_style?: string }?
---@return rb.ui.kit.Line[]
function text.kv_lines(rows, opts) end
---@param rows { [1]: string, [2]: string|rb.ui.kit.Spans|rb.ui.kit.Line|nil, style?: string, key_style?: string }[]
---@param opts { width?: integer, key_width?: integer, gap?: integer, key_style?: string, value_style?: string }?
---@return table node
function text.kv(rows, opts) end
---@param lines table[]
---@return table node
function text.stack(lines) end

---@class rb.ui.kit.WinOpts: rb.ui.WinOpts
---@field style? "float"|"dialog"|"help"|"split"|"sidebar"|"dropdown"|"notification"|string
---@field child? rb.ui.kit.Component
---@field render? fun(self: rb.ui.kit.Win, ctx: rb.ui.WinCtx): table|rb.ui.kit.Component
---@field keys? table<string, rb.ui.kit.KeySpec|rb.ui.kit.Action>
---@field default_keys? boolean
---@field on_input? fun(ctx: rb.ui.WinCtx, ev: rb.ui.InputEvent): table?

---@class rb.ui.kit.Win: rb.ui.kit.Component
---@field id integer?
---@field child rb.ui.kit.Component?
---@field ctx rb.ui.WinCtx?
local Win = {}
---@param opts rb.ui.kit.WinOpts
---@return rb.ui.kit.Win
function Win.new(opts) end
---@return rb.ui.kit.Win
function Win:mount() end
---@return rb.ui.kit.Win
function Win:unmount() end
---@return rb.ui.kit.Win
function Win:close() end
---@return boolean
function Win:is_mounted() end
---@param patch rb.ui.kit.WinOpts
function Win:update(patch) end
function Win:show() end
function Win:hide() end
---@return rb.ui.WinInfo?
function Win:info() end

---@class rb.ui.kit.ScrollOpts
---@field rows? table[]|fun(width: integer): table[]
---@field follow? boolean
---@field scrollbar? boolean
---@field wrap? boolean
---@field empty? string
---@field styles? { scrollbar?: string, thumb?: string, empty?: string }

---@class rb.ui.kit.Scroll: rb.ui.kit.Component
---@field top integer
local Scroll = {}
---@param opts rb.ui.kit.ScrollOpts?
---@return rb.ui.kit.Scroll
function Scroll.new(opts) end
---@param rows table[]|fun(width: integer): table[]
function Scroll:set_rows(rows) end
---@param rows table[]
function Scroll:append(rows) end
---@return { top: integer, height: integer, total: integer, at_end: boolean }
function Scroll:info() end
---@param top integer
---@return boolean moved
function Scroll:scroll_to(top) end
---@param delta integer
---@return boolean moved
function Scroll:scroll_by(delta) end
function Scroll:to_top() end
function Scroll:to_end() end
---@param top integer
---@param height integer
---@param total integer
---@param track_style string?
---@param thumb_style string?
---@return table node
function Scroll.bar(top, height, total, track_style, thumb_style) end

---@class rb.ui.kit.ListItem
---@field id? string|integer
---@field text? string
---@field detail? string
---@field hint? string
---@field icon? string
---@field section? string
---@field disabled? boolean
---@field separator? boolean
---@field value? any

---@class rb.ui.kit.ListOpts
---@field items? rb.ui.kit.ListItem[]
---@field key? fun(item: rb.ui.kit.ListItem): any
---@field render_item? fun(item: rb.ui.kit.ListItem, ctx: { width: integer, selected: boolean, marked: boolean, focused: boolean, multi: boolean }): table
---@field multi? boolean
---@field wrap_cursor? boolean
---@field empty? string
---@field selected? any
---@field scrolloff? integer
---@field scrollbar? boolean
---@field styles? { item?: string, selected?: string, section?: string, disabled?: string, detail?: string, marker?: string, empty?: string }

---@class rb.ui.kit.List: rb.ui.kit.Component
---@field cursor integer
---@field top integer
local List = {}
---@param opts rb.ui.kit.ListOpts?
---@return rb.ui.kit.List
function List.new(opts) end
---@param items rb.ui.kit.ListItem[]
---@param selected any?
function List:set_items(items, selected) end
---@return rb.ui.kit.ListItem[]
function List:items() end
---@return rb.ui.kit.ListItem?, integer?
function List:selected() end
---@param key any
---@param quiet boolean?
---@return boolean
function List:select(key, quiet) end
---@param delta integer
function List:move(delta) end
---@return rb.ui.kit.ListItem[]
function List:marked() end
function List:toggle_mark() end
---Emits `submit` with the item (or the marked items) and `ctx`; returns a handler's command result.
---@param ctx table?
---@return table?
function List:submit(ctx) end
---@param item rb.ui.kit.ListItem
---@param ctx { width: integer, selected: boolean, marked: boolean, focused: boolean, multi: boolean }
---@return table node
function List:render_item(item, ctx) end

---@class rb.ui.kit.Tab
---@field id string
---@field label string
---@field badge? string|integer
---@field badge_level? rb.ui.kit.Level
---@field component rb.ui.kit.Component

---@class rb.ui.kit.Tabs: rb.ui.kit.Component
---@field index integer
local Tabs = {}
---@param opts { tabs: rb.ui.kit.Tab[], active?: string|integer, styles?: { active?: string, inactive?: string, indicator?: string, rule?: string } }
---@return rb.ui.kit.Tabs
function Tabs.new(opts) end
---@param tabs rb.ui.kit.Tab[]
function Tabs:set_tabs(tabs) end
---@return rb.ui.kit.Tab[]
function Tabs:tabs() end
---@return rb.ui.kit.Tab?
function Tabs:active() end
---@param id string
---@return rb.ui.kit.Tab?, integer?
function Tabs:tab(id) end
---@param id string|integer
---@param quiet boolean?
---@return boolean
function Tabs:select(id, quiet) end
---@param id string
---@param badge string|integer|nil
---@param level rb.ui.kit.Level?
function Tabs:set_badge(id, badge, level) end
---@param delta integer
function Tabs:cycle(delta) end

---@class rb.ui.kit.Column
---@field key string
---@field title? string
---@field width? integer|string|{ grow: integer }
---@field min? integer
---@field max? integer
---@field align? "left"|"right"|"center"
---@field style? string|fun(row: table): string?
---@field format? fun(value: any, row: table): string|rb.ui.kit.Span

---@class rb.ui.kit.Table: rb.ui.kit.List
local Table = {}
---@param opts { columns: rb.ui.kit.Column[], rows?: table[], selectable?: boolean, sort?: { key: string, desc?: boolean }, gap?: integer, header?: boolean, empty?: string, key?: fun(row: table): any, styles?: { header?: string, rule?: string, row?: string, selected?: string } }
---@return rb.ui.kit.Table
function Table.new(opts) end
---@param rows table[]
function Table:set_rows(rows) end
---@return table[]
function Table:rows() end
---@param key string
---@param desc boolean?
function Table:sort_by(key, desc) end
---@param width integer
---@return rb.ui.kit.Line
function Table:header(width) end

---@class rb.ui.kit.GaugeOpts
---@field ratio? number
---@field value? number
---@field max? number
---@field label? string
---@field label_width? integer
---@field text? string
---@field width? integer
---@field levels? { warn?: number, err?: number }
---@field styles? { label?: string, track?: string, ok?: string, warn?: string, err?: string, text?: string }

---@class rb.ui.kit.Gauge: rb.ui.kit.Component
local Gauge = {}
---@param opts rb.ui.kit.GaugeOpts?
---@return rb.ui.kit.Gauge
function Gauge.new(opts) end
---@return number?
function Gauge:ratio() end
---@param ratio number?
---@param max number?
function Gauge:set(ratio, max) end

---@class rb.ui.kit.gauge
---@field max_width integer
local gauge = {}
---@param ratio number?
---@param width integer
---@param opts { style?: string, track?: string, levels?: { warn?: number, err?: number } }?
---@return rb.ui.kit.Span[]
function gauge.bar(ratio, width, opts) end
---@param ratio number?
---@param levels { warn?: number, err?: number }?
---@return string
function gauge.level_style(ratio, levels) end

---@class rb.ui.kit.Spinner: rb.ui.kit.Component
---@field spinning boolean
local Spinner = {}
---@param opts { label?: string, styles?: { frame?: string, label?: string } }?
---@return rb.ui.kit.Spinner
function Spinner.new(opts) end
---@return { frame: string, interval_ms: integer }
function Spinner:clock() end
---@return string
function Spinner:frame() end
---@param label string?
---@param glyph string?
function Spinner:stop(label, glyph) end
---@param label string?
function Spinner:start(label) end

---@class rb.ui.kit.Box
---@field child rb.ui.kit.Component|table
---@field name? string
---@field size? integer|string|{ grow: integer }
---@field min? integer
---@field max? integer
---@field border? "none"|"plain"|"rounded"|"double"|"thick"|"horizontal"
---@field title? string
---@field padding? integer|integer[]
---@field hidden? boolean

---@class rb.ui.kit.Layout: rb.ui.kit.Component
---@field boxes rb.ui.kit.Box[]
---@field dir "col"|"row"
---@field focus_index integer
local Layout = {}
---@param name string
---@return rb.ui.kit.Box?
function Layout:box(name) end
---@param name string
---@param hidden boolean?
function Layout:toggle(name, hidden) end
---@param name string
function Layout:maximize(name) end

---@class rb.ui.kit.layout
local layout = {}
---@param opts { gap?: integer, [integer]: rb.ui.kit.Box|rb.ui.kit.Component|table }
---@return rb.ui.kit.Layout
function layout.col(opts) end
---@param opts { gap?: integer, [integer]: rb.ui.kit.Box|rb.ui.kit.Component|table }
---@return rb.ui.kit.Layout
function layout.row(opts) end

---@class rb.ui.kit.keys
---@field actions table<string, string>
---@field defaults table<string, rb.ui.kit.KeySpec|rb.ui.kit.Action>
local keys = {}
---@param ... table<string, any>?
---@return table<string, any>
function keys.merge(...) end
---@param keys table<string, any>
---@param run fun(name: string, ctx: table): table?
---@param handles fun(name: string): boolean
---@param explicit table<string, boolean>?
---@return table<string, any>
function keys.host_keys(keys, run, handles, explicit) end
---The keys with a `desc`, grouped by it: `{ key = "j/k", desc = "move" }`.
---@param keys table<string, any>
---@return { key: string, desc: string }[]
function keys.groups(keys) end
---@param keys table<string, any>
---@return rb.ui.kit.Line?
function keys.footer(keys) end
---@param key string
---@return string
function keys.label(key) end

---@class rb.ui.kit.MenuItemOpts
---@field key? string
---@field desc? string
---@field value? any
---@field id? string|integer
---@field icon? string
---@field disabled? boolean
---@field section? string

---@class rb.ui.kit.MenuOpts: rb.ui.kit.ListOpts
---@field items? (rb.ui.kit.ListItem|string)[]
---@field hotkeys? boolean

---@class rb.ui.kit.Menu: rb.ui.kit.List
local Menu = {}
---@param opts rb.ui.kit.MenuOpts?
---@return rb.ui.kit.Menu
function Menu.new(opts) end
---@param text string
---@param opts rb.ui.kit.MenuItemOpts?
---@return rb.ui.kit.ListItem
function Menu.item(text, opts) end
---@param text string?
---@return rb.ui.kit.ListItem
function Menu.separator(text) end
---@param index integer
---@param ctx table?
---@return table? result
function Menu:pick(index, ctx) end

---@class rb.ui.kit.TreeNode
---@field id string|integer
---@field text string
---@field detail? string
---@field hint? string
---@field icon? string
---@field children? rb.ui.kit.TreeNode[]|true
---@field open? boolean
---@field value? any

---@class rb.ui.kit.TreeOpts
---@field nodes? rb.ui.kit.TreeNode[]
---@field children? fun(node: rb.ui.kit.TreeNode): rb.ui.kit.TreeNode[]
---@field guides? boolean
---@field indent? integer
---@field submit_branches? boolean
---@field selected? string|integer
---@field empty? string
---@field render_item? fun(item: table, ctx: table): table
---@field styles? { guide?: string, toggle?: string, item?: string, selected?: string, detail?: string, marker?: string }

---@class rb.ui.kit.Tree: rb.ui.kit.List
local Tree = {}
---@param opts rb.ui.kit.TreeOpts?
---@return rb.ui.kit.Tree
function Tree.new(opts) end
---@param nodes rb.ui.kit.TreeNode[]
function Tree:set_nodes(nodes) end
---@return rb.ui.kit.TreeNode?
function Tree:node() end
---@param node rb.ui.kit.TreeNode
---@return boolean
function Tree:has_children(node) end
---@param node rb.ui.kit.TreeNode
---@return rb.ui.kit.TreeNode[]
function Tree:node_children(node) end
---@param id string|integer
---@return boolean
function Tree:is_open(id) end
---@param id string|integer
---@param open boolean?
---@return boolean changed
function Tree:toggle(id, open) end
---@param id string|integer
function Tree:reload(id) end

---@class rb.ui.kit.MarkdownOpts
---@field text? string
---@field follow? boolean
---@field scrollbar? boolean
---@field empty? string
---@field styles? { scrollbar?: string, thumb?: string, empty?: string }

---@class rb.ui.kit.Markdown: rb.ui.kit.Scroll
local Markdown = {}
---@param opts rb.ui.kit.MarkdownOpts?
---@return rb.ui.kit.Markdown
function Markdown.new(opts) end
---@param s string
function Markdown:set_text(s) end
---@return string
function Markdown:text() end

---@class rb.ui.InputEvent
---@field id string
---@field kind "change"|"submit"|"cancel"
---@field value string
---@field cursor integer

---@class rb.ui.kit.InputOpts
---@field id? string
---@field prompt? string
---@field default? string
---@field placeholder? string
---@field multiline? boolean
---@field min_height? integer
---@field max_height? integer
---@field focus? boolean
---@field history? string
---@field secret? boolean
---@field max_bytes? integer
---@field on_change? fun(value: string, ctx: table)
---@field on_submit? fun(value: string, ctx: table): table?
---@field on_cancel? fun(value: string, ctx: table)
---@field styles? { input?: string, prompt?: string, placeholder?: string }

---@class rb.ui.kit.Input: rb.ui.kit.Component
---@field id string
local Input = {}
---@param opts rb.ui.kit.InputOpts?
---@return rb.ui.kit.Input
function Input.new(opts) end
---@return string
function Input:value() end
---@return integer?
function Input:cursor() end
---@param value string
---@param cursor integer?
function Input:set_value(value, cursor) end
function Input:clear() end
---@param patch rb.ui.kit.InputOpts
function Input:update(patch) end
---@param ev rb.ui.InputEvent
---@param ctx table
---@return table? result
function Input:handle(ev, ctx) end
---@param root rb.ui.kit.Component?
---@return table<string, rb.ui.kit.Input>
function Input.collect(root) end
---@param root fun(): rb.ui.kit.Component?
---@param user (fun(ctx: table, ev: rb.ui.InputEvent): table?)?
---@return fun(ctx: table, ev: rb.ui.InputEvent): table?
function Input.dispatcher(root, user) end

---@class rb.ui.PromptOpts
---@field prompt? string
---@field default? string
---@field placeholder? string
---@field multiline? boolean
---@field max_height? integer
---@field history? string
---@field secret? boolean
---@field max_bytes? integer
---@field width? integer|string
---@field win? rb.ui.kit.WinOpts

---@class rb.ui.kit.Prompt: rb.ui.kit.Win
---@field input rb.ui.kit.Input
---@field done boolean
local Prompt = {}
---@param opts rb.ui.PromptOpts?
---@param on_done fun(value: string?, ctx: table): table?
---@return rb.ui.kit.Prompt
function Prompt.new(opts, on_done) end
---@param opts rb.ui.PromptOpts?
---@param on_done fun(value: string?, ctx: table): table?
---@return rb.ui.kit.Prompt
function Prompt.open(opts, on_done) end

---@class rb.ui.PickOpts
---@field preset? string
---@field title? string
---@field items any[]|fun(query: string): any[]
---@field preview? fun(item: table): table
---@field preview_pos? "right"|"bottom"|"hidden"
---@field toggle? string
---@field on_select? fun(item: table, ctx: table): table?
---@field on_tab? fun(item: table, ctx: table): table?
---@field on_cancel? fun(ctx: table): table?
---@field on_highlight? fun(item: table, ctx: table)
---@field selected? integer
---@field initial_query? string
---@field fuzzy? boolean
---@field match? "fuzzy"|"words"
---@field keys? table<string, function|{ [1]: function, desc?: string }>
---@field choose? string
---@field cancel? string
---@field paste? boolean
---@field multi? boolean
---@field max_height? integer
---@field win? rb.ui.kit.WinOpts

---@class rb.ui.kit.Pick: rb.ui.kit.Win
---@field picker_id string
---@field preview_on boolean
local Pick = {}
---@param opts rb.ui.PickOpts?
---@return rb.ui.kit.Pick
function Pick.new(opts) end
---Open a picker in a kit window, in one of the layout presets.
---@param opts rb.ui.PickOpts?
---@return rb.ui.kit.Pick
function Pick.open(opts) end
---Hide the preview pane, or show it again where the preset puts it.
function Pick:toggle_preview() end

---@class rb.ui.kit.ConfirmChoice
---@field label string
---@field key string?
---@field at integer?

---@class rb.ui.kit.ConfirmOpts
---@field layout? "row"|"column"
---@field cancel? string
---@field message? string|(string|{ text: string, style?: string })[]
---@field choices? string[]
---@field default? integer|false
---@field styles? { message?: string, button?: string, selected?: string, key?: string, selected_key?: string }

---@class rb.ui.ConfirmOpts: rb.ui.kit.ConfirmOpts
---@field title? string
---@field width? integer
---@field win? rb.ui.kit.WinOpts

---@class rb.ui.kit.Confirm: rb.ui.kit.Component
---@field index integer
---@field chosen integer?
local Confirm = {}
---@param opts rb.ui.kit.ConfirmOpts?
---@return rb.ui.kit.Confirm
function Confirm.new(opts) end
---@param choice string
---@return rb.ui.kit.ConfirmChoice
function Confirm.parse(choice) end
---@param opts rb.ui.ConfirmOpts
---@param on_choice fun(index: integer?, ctx: table): table?
---@return rb.ui.kit.Win
function Confirm.open(opts, on_choice) end
---@param choices string[]
---@param default integer|false|nil
function Confirm:set_choices(choices, default) end
---@return rb.ui.kit.ConfirmChoice[]
function Confirm:choices() end
---@param index integer
---@param ctx table?
---@return table? result
function Confirm:choose(index, ctx) end
---@param delta integer
function Confirm:move(delta) end
---@return rb.ui.kit.Line
function Confirm:buttons() end
---@return integer
function Confirm:preferred_width() end

---@class rb.ui.SelectOpts
---@field prompt? string
---@field format_item? fun(item: any): string|rb.ui.kit.ListItem
---@field kind? string
---@field picker? boolean
---@field selected? integer

---@class rb.ui.kit.Select
---@field menu_max integer
local Select = {}
---@param items any[]
---@param opts rb.ui.SelectOpts?
---@param on_choice fun(item: any?, index: integer?, ctx: table): table?
---@return rb.ui.kit.Win|string
function Select.open(items, opts, on_choice) end

---@class rb.ui.kit.HintRow
---@field key string
---@field desc? string
---@field action? string
---@field more? integer

---@class rb.ui.kit.KeyHintsOpts
---@field keys? table<string, rb.ui.kit.KeySpec>
---@field rows? rb.ui.kit.HintRow[]
---@field layout? "row"|"column"
---@field max_rows? integer
---@field styles? { key?: string, desc?: string, group?: string, more?: string }

---@class rb.ui.kit.KeyHints: rb.ui.kit.Component
local KeyHints = {}
---@param opts rb.ui.kit.KeyHintsOpts?
---@return rb.ui.kit.KeyHints
function KeyHints.new(opts) end
---@param rows rb.ui.kit.HintRow[]
function KeyHints:set_rows(rows) end
---@param keys table<string, rb.ui.kit.KeySpec>
function KeyHints:set_keys(keys) end
---@param row rb.ui.kit.HintRow
---@return string
function KeyHints.describe(row) end
---@return { key: string, what: string, group: boolean }[]
function KeyHints:entries() end
---@return integer
function KeyHints:preferred_width() end

---@class rb.ui.kit.ClueOpts
---@field max_rows integer
---@field min_width integer
---@field max_width integer
---@field row integer
---@field col integer
---@field zindex integer
---@field win rb.ui.kit.WinOpts

---@class rb.ui.kit.clue
---@field opts rb.ui.kit.ClueOpts
---@field win rb.ui.kit.Win?
---@field hints rb.ui.kit.KeyHints?
local clue = {}
---@param ctx { typed?: string, next?: rb.ui.kit.HintRow[] }
---@return rb.ui.kit.Win?
function clue.show(ctx) end
function clue.hide() end
---@return boolean
function clue.visible() end

---@class rb.ui.kit.PanelOpts
---@field captures_keys? boolean
---@field keys? table<string, rb.ui.kit.KeySpec|rb.ui.kit.Action>
---@field default_keys? boolean
---@field mode? string
---@field redraw? "state"|"manual"|"frame"
---@field label? string
---@field description? string
---@field group? string
---@field focusable? boolean
---@field min_width? integer
---@field min_height? integer
---@field input_context? string
---@field on_input? fun(ctx: table, ev: rb.ui.InputEvent): table?

---@class rb.ui.kit.Panel: rb.ui.kit.Component
---@field id string
---@field child rb.ui.kit.Component
local Panel = {}
---@return boolean
function Panel:is_focused() end

---Bind the panel's keys again after its component tree changed them: keys
---that went are unset, new or changed ones are set. Runs on the components'
---`keys_changed` event; safe to call by hand.
function Panel:rebind() end

---@class rb.ui.kit.styles
---@field presets table<string, rb.ui.WinOpts>
---@field defaults { border: rb.ui.Border, title_pos: rb.ui.Pos, footer_pos: rb.ui.Pos, padding: integer|integer[], backdrop: false|integer|string|nil }
local styles = {}
---@return table
function styles.config() end
---@param name string?
---@return table
function styles.resolve(name) end

---@class rb.ui.kit
---@field Component rb.ui.kit.Component
---@field Line rb.ui.kit.Line
---@field Win rb.ui.kit.Win
---@field Layout rb.ui.kit.Layout
---@field Scroll rb.ui.kit.Scroll
---@field List rb.ui.kit.List
---@field Tabs rb.ui.kit.Tabs
---@field Table rb.ui.kit.Table
---@field Gauge rb.ui.kit.Gauge
---@field Spinner rb.ui.kit.Spinner
---@field Menu rb.ui.kit.Menu
---@field Tree rb.ui.kit.Tree
---@field Markdown rb.ui.kit.Markdown
---@field Input rb.ui.kit.Input
---@field Prompt rb.ui.kit.Prompt
---@field pick rb.ui.kit.Pick
---@field Pick rb.ui.kit.Pick
---@field Confirm rb.ui.kit.Confirm
---@field Select rb.ui.kit.Select
---@field KeyHints rb.ui.kit.KeyHints
---@field Panel rb.ui.kit.Panel
---@field clue rb.ui.kit.clue
---@field text rb.ui.kit.text
---@field layout rb.ui.kit.layout
---@field keys rb.ui.kit.keys
---@field styles rb.ui.kit.styles
---@field gauge rb.ui.kit.gauge
---@field class { Object: rb.ui.kit.Object, Component: rb.ui.kit.Component, is_component: fun(value: any): boolean, with_area: fun(ctx: table, width: integer, height: integer): table }
---@field defaults { keys: table<string, rb.ui.kit.KeySpec|rb.ui.kit.Action> }
rb.ui.kit = {}

---The `zindex` above every open window.
---@return integer
function rb.ui.kit.zindex() end

---Register `component` as layout panel `id`, its keys bound in the panel's
---context. Call it while the files load.
---@param id string
---@param component rb.ui.kit.Component
---@param opts rb.ui.kit.PanelOpts?
---@return rb.ui.kit.Panel
function rb.ui.kit.panel(id, component, opts) end

---One of `items`, as `vim.ui.select`. Replace it to choose your way.
---@param items any[]
---@param opts rb.ui.SelectOpts?
---@param on_choice fun(item: any?, index: integer?, ctx: table): table?
---@return rb.ui.kit.Win|string
function rb.ui.select(items, opts, on_choice) end

---A line of text, as `vim.ui.input`. Replace it to ask your way.
---@param opts rb.ui.PromptOpts?
---@param on_done fun(value: string?, ctx: table): table?
---@return rb.ui.kit.Win
function rb.ui.prompt(opts, on_done) end

---One of a few choices, as Neovim's `confirm()`. Replace it to ask your way.
---@param opts rb.ui.ConfirmOpts
---@param on_choice fun(index: integer?, ctx: table): table?
---@return rb.ui.kit.Win
function rb.ui.confirm(opts, on_choice) end
