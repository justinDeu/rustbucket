//! UI Lua runtime host.
//!
//! Bridges Lua presentation config (rb.ui.*) into the Rust registries built
//! in wave 4. It stands on `rb_lua`, as the daemon-side host does.
//!
//! The files below each hold one part of the host and take the module's
//! names with `use super::*`.

use anyhow::{Result, anyhow};
use mlua::{Lua, Table, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::{
    actions::{ActionRegistry, UiAction},
    claims::ClaimOwner,
    commands::{
        ArgComplete, CommandArgKind, CommandArgSpec, CommandRegistry, CommandSpec, DuringTurn,
    },
    diagnostics::UiDiagnostics,
    keymap::{KeyBindingKey, KeySequence, KeymapRegistry, canonical_char_key},
    layout::{
        LayoutNode, LayoutRegistry, LayoutSpec, PanelConstraint, PanelNode, SplitDirection,
        SplitNode,
    },
    panels::{PanelRegistry, PanelSpec},
    render_tree::{RenderBudget, RenderNode, validate_render_tree},
    renderer::{BuiltinRenderer, RendererRegistry, RendererSpec},
    state::{CachedSnapshot, TuiSnapshot},
    theme::{ThemeRegistry, UiColor, UiStyle, UiTheme},
};

mod ac_surface;
mod api;
mod api_docs;
mod approval_surface;
pub(crate) use approval_surface::ApprovalVmRev;
mod budget;
mod config;
mod defer;
mod host;
mod item_map;
mod json;
pub use item_map::ItemMapUpdate;
mod keys;
pub(crate) use keys::display_key_sequence;
mod measure;
mod parse_specs;
pub(crate) use parse_specs::{HlPair, hl_spec_pairs};
mod plugins;
mod register;
mod registries;
mod render_node;
mod stale;
mod statusline_layout;
mod test_api;
mod text_api;

pub use ac_surface::{
    AcItemData, AcPopupCall, AcPopupDraw, AcRow, AcRowsCall, AcSpan, ac_builtin_row,
};
/// The decision one `rb.ui.approval.answer` call names, built against a
/// card by [`build_decision`].
pub(crate) use api::build_decision;
pub use api::{
    Answer, AnswerSpec, BUILT_IN_SOURCES, ClipboardCopy, CompletionSources, DEFAULT_TOAST_MS,
    EffectQueue, EventHandlers, HandlerError, InputMirror, IpcClaim, LiveTree, MAX_OVERLAYS,
    MentionSources, Outgoing, PickerAlign, PickerColumn, PickerItem, PickerItems, PickerPlacement,
    PickerPresentation, PickerRender, PickerSpec, RowCache, SubmitHooks, SubmitOutcome, Toast,
    ToastLevel, UI_EVENTS, UiEffect, UrlOpener, variant_name,
};
pub use api::{
    FocusTop, MAX_TIMERS, MAX_WINDOWS, RedrawMode, Timer, TimerTable, WinBackdrop, WinCall,
    WinCallbacks, WinCtxArgs, WinFooter, WinFrame, WinKey, WinKeyAction, WinMouseEvent,
    WinMouseKind, WinSpec, WinStyleNames, WinTable,
};
pub use budget::UiLuaBudget;
pub(crate) use budget::with_deadline;
pub use host::{QuestionCardDraw, UiLuaHost};
pub use json::lua_value_to_json_serde;
pub(crate) use plugins::load_read_only;
#[cfg(test)]
pub(crate) use plugins::test_support;
pub use plugins::{
    Bundle, SetAuthority, UiBuild, UiLoadPlan, UiLoadProblem, UiLoaded, UiPlugin, UiPluginSources,
    load, plugin_set_key,
};
pub use rb_lua::CallbackTable;
pub use registries::{
    AC_COLUMNS, AutocompleteOptions, CommandResult, MsgClaim, PanelRenderSplits, PickerOptions,
    ScrollbarOptions, SegmentRender, StatuslineGroup, StatuslineInsert, StatuslineProblem,
    StatuslineProblemKind, StatuslineRegistry, StatuslineSegmentSpec, StatuslineSpec, UiOptions,
    UiRegistries, UiTiming,
};
pub use render_node::render_node_from_lua_value;
pub use stale::ConfigStamp;
pub use test_api::{UiSpecRun, run_ui_specs};

use api::*;
use json::*;
pub(crate) use keys::parse_lua_key;
use keys::*;
pub(crate) use keys::{is_built_in_action, resolve_action};
use measure::*;
use parse_specs::*;
use render_node::*;

#[cfg(test)]
mod api_tests;
#[cfg(test)]
mod channel_tests;
#[cfg(test)]
mod history_loading_tests;
#[cfg(test)]
mod jobs_tests;
#[cfg(test)]
mod kit_tests;
#[cfg(test)]
mod markdown_proptests;
#[cfg(test)]
mod markdown_tests;
#[cfg(test)]
mod mcp_tests;
#[cfg(test)]
mod notes_tests;
#[cfg(test)]
mod plugin_tests;
#[cfg(test)]
mod sidebar_resize_tests;
#[cfg(test)]
mod statusline_tests;
#[cfg(test)]
mod surface_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod theme_tests;
#[cfg(test)]
mod transcript_generation_tests;
