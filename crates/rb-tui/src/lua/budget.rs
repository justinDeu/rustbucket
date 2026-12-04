//! Wall-clock ceilings for user Lua and their enforcement.

use super::*;

/// Per-callback wall-clock ceilings for user Lua.
///
/// These are *runaway-detection* limits, not per-frame performance targets.
/// The `with_deadline` hook (issue #57) raises "render budget exceeded" once a
/// call runs past its ceiling, so a value that is too tight would abort a
/// legitimate-but-slow render (a large transcript legitimately takes tens of ms
/// in a debug build) and flip the panel to its error fallback. Size each ceiling
/// so ordinary work finishes comfortably under it while genuinely stuck Lua —
/// an infinite loop, which never returns — still trips it within one budget's
/// worth of wall-clock time. Prior to #57 these were advisory only (checked at
/// call boundaries, never enforced mid-call), which is why the historical
/// single-digit-ms values were viable.
#[derive(Clone, Debug)]
pub struct UiLuaBudget {
    pub status_segment_ms: u64,
    pub transcript_block_ms: u64,
    pub panel_render_ms: u64,
    pub layout_predicate_ms: u64,
    pub command_callback_ms: u64,
    /// Wall-clock ceiling of one `row`-class surface hook call. Sized like a
    /// status segment: ordinary rows draw in well under a millisecond, and
    /// the soft budget of `rb.opt.ui.hooks.budget_row_ms` reports slowness
    /// long before this stops it.
    pub hook_row_ms: u64,
    /// Wall-clock ceiling of one `card`-class surface hook call, sized like a
    /// transcript block.
    pub hook_card_ms: u64,
    pub max_render_bytes: usize,
}

impl Default for UiLuaBudget {
    fn default() -> Self {
        Self {
            status_segment_ms: 250,
            transcript_block_ms: 500,
            panel_render_ms: 1_000,
            layout_predicate_ms: 250,
            command_callback_ms: 2_000,
            hook_row_ms: 250,
            hook_card_ms: 500,
            max_render_bytes: 64 * 1024,
        }
    }
}

/// Run `f` and raise "render budget exceeded" in any Lua it runs once
/// `deadline` has passed. The deadline is `rb_lua::deadline`'s: an
/// instruction-count hook on every thread of the VM. It turns "wall clock
/// exceeded" into a normal Lua error that unwinds through the call and comes
/// back here as `Err`, which the caller's failure path (record_failure,
/// cached-node fallback, auto-disable) already handles.
pub(crate) fn with_deadline<F, R>(lua: &Lua, deadline: Instant, f: F) -> Result<R>
where
    F: FnOnce() -> mlua::Result<R>,
{
    rb_lua::deadline::with_deadline(lua, deadline, "render budget exceeded", f).map_err(lua_err)
}
