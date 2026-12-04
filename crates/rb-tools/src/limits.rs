//! Centralized resource limits for the built-in tools.
//!
//! These caps were previously scattered as per-tool magic numbers (and the
//! `read_file`/`edit_file` size caps even shared the name `MAX_FILE_BYTES`
//! despite holding different values). Collecting them here keeps the limits
//! discoverable and in one place. Each constant is referenced from its tool;
//! values and types are preserved exactly so behavior is unchanged.

/// `read_file` returns at most this many lines when the call sets no limit.
pub const READ_DEFAULT_LINES: usize = 2000;

/// `read_file` shows at most this many characters of one line, so a minified
/// bundle cannot fill a read with a single line.
pub const READ_MAX_LINE_CHARS: usize = 2000;

/// `read_file` stops adding lines once its output reaches this many bytes
/// (50 KiB) and ends with the offset to continue from. At 3 to 4 bytes per
/// token that is 12K to 17K tokens a read.
pub const READ_MAX_OUTPUT_BYTES: usize = 50 * 1024;

/// Hard cap on file size accepted by `edit_file` (5 MiB). Keeps memory
/// bounded and stops the model from accidentally pulling huge artifacts in.
pub const MAX_EDIT_FILE_BYTES: u64 = 5 * 1024 * 1024;

/// Maximum number of bytes accepted in a single `write_file` write (5 MiB).
pub const MAX_WRITE_BYTES: usize = 5 * 1024 * 1024;

/// Per-stream cap on captured `shell` output (4 MiB). `wait_with_output()`
/// buffers stdout and stderr without bound, so a high-volume command (`yes`,
/// `cat /dev/zero`) can exhaust memory before the wall-clock timeout fires.
/// We keep at most this many bytes per stream and mark the rest as truncated.
pub const MAX_STREAM_BYTES: usize = 4 * 1024 * 1024;

/// Number of unchanged lines `edit_file` keeps around each diff hunk. Standard
/// unified diff default; the transcript renderer relies on this matching so
/// hunks stay readable without scrolling.
pub const DIFF_CONTEXT_LINES: usize = 3;

/// A result carries its diff for the UI up to this many rows. Past it the
/// result text still gives the counts and the UI shows no diff.
pub const MAX_DISPLAY_DIFF_LINES: usize = 4000;

/// Bytes of line text a diff may carry in `ToolOutput.display`. Rows alone do
/// not bound it: a minified bundle is one line of megabytes.
pub const MAX_DISPLAY_DIFF_BYTES: usize = 512 * 1024;

/// Maximum number of distinct skills that can be loaded per session in a
/// single run. Prevents runaway skill loading from consuming the token
/// budget. The model can still list skills unlimitedly; only loads are
/// capped.
pub const MAX_LOADED_SKILLS_PER_SESSION: usize = 16;

/// Default `shell` `timeout_secs` when the model supplies none.
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;

/// Upper bound on a model-supplied `shell` `timeout_secs`. Without a cap, a
/// huge value effectively disables the timeout, letting a runaway command hang
/// the session indefinitely. Requests above this are clamped down to it.
pub const MAX_TIMEOUT_SECS: u64 = 300;

/// Default number of results `grep` returns (files, matching lines, or count
/// rows, depending on the output mode) when the model supplies no `limit`.
pub const GREP_DEFAULT_LIMIT: usize = 250;

/// Upper bound on a model-supplied `grep` `limit`.
pub const GREP_MAX_LIMIT: usize = 5000;

/// Upper bound on `grep` context lines before and after a match.
pub const GREP_MAX_CONTEXT: usize = 20;

/// `grep` shows at most this many characters of one line, so a minified
/// bundle cannot flood the transcript with a single match.
pub const GREP_MAX_LINE_CHARS: usize = 500;

/// `grep` stops collecting once its output reaches this many bytes, whatever
/// the result limit says. It sits below the daemon's default transcript cap
/// (`max_tool_result_chars`, 30,000) so a large result is cut at the end with
/// grep's own note instead of in the middle by the cap. It also keeps the tool
/// from building a huge string first.
pub const GREP_MAX_OUTPUT_BYTES: usize = 20_000;

/// Number of paths `glob` returns. Newest files come first, so the cap drops
/// the oldest.
pub const GLOB_MAX_RESULTS: usize = 200;

/// Background shell jobs one session may have running at once. A call past
/// the limit fails with a message that says to stop one first.
pub const MAX_RUNNING_JOBS_PER_SESSION: usize = 8;

/// Background shell jobs running across every session of the daemon.
pub const MAX_RUNNING_JOBS_TOTAL: usize = 32;

/// Size of one background job's output file (16 MiB). Past it the daemon
/// keeps draining the pipes so the command never blocks, writes one marker
/// line and discards the rest.
pub const MAX_JOB_LOG_BYTES: u64 = 16 * 1024 * 1024;

/// Finished jobs a session keeps in its registry, so `job_output` and the
/// jobs view still know them. Older ones drop out; their logs stay on disk.
pub const MAX_RETAINED_FINISHED_JOBS: usize = 32;

/// Most bytes one `job_output` call returns. Output past it is skipped from
/// the front: the newest is the useful part of a log.
pub const MAX_JOB_READ_BYTES: u64 = 24 * 1024;

/// Longest `job_output` may wait for news (seconds).
pub const MAX_JOB_WAIT_SECS: u64 = 300;

/// The limits a session's tools work to, where a user may move them with
/// `rb.opt.tools`. The engine puts one in the session's [`crate::ToolState`]
/// for each turn; a tool reads it with [`ToolLimits::of`], and a caller that
/// set none gets the constants above.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolLimits {
    /// `read_file` returns at most this many lines when the call sets no
    /// `limit` (`tools.read_file.max_lines`).
    pub read_max_lines: usize,
    /// `read_file` stops adding lines once its output reaches this many
    /// bytes (`tools.read_file.max_bytes`).
    pub read_max_bytes: usize,
    /// Skills one session may load (`tools.use_skill.max_loaded`).
    pub max_loaded_skills: usize,
}

impl Default for ToolLimits {
    fn default() -> Self {
        Self {
            read_max_lines: READ_DEFAULT_LINES,
            read_max_bytes: READ_MAX_OUTPUT_BYTES,
            max_loaded_skills: MAX_LOADED_SKILLS_PER_SESSION,
        }
    }
}

impl ToolLimits {
    /// The limits of `options`, each clamped into the range the option
    /// accepts, so a value that skipped the collector cannot take a tool past
    /// the bounds.
    pub fn from_options(options: &rb_schema::config::ToolOptions) -> Self {
        use rb_schema::config_tools as k;
        Self {
            read_max_lines: k::READ_MAX_LINES.clamp_usize(options.read_file.max_lines),
            read_max_bytes: k::READ_MAX_BYTES.clamp_usize(options.read_file.max_bytes),
            max_loaded_skills: k::USE_SKILL_MAX_LOADED.clamp_usize(options.use_skill.max_loaded),
        }
    }

    /// The limits in `state`, or the defaults.
    pub fn of(state: &crate::ToolState) -> Self {
        state.get::<Self>().copied().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_are_the_constants_and_the_schema_agrees() {
        let defaults = ToolLimits::default();
        let from_schema = ToolLimits::from_options(
            &rb_schema::config::ToolOptions::with_max_result_chars(30_000),
        );
        assert_eq!(defaults, from_schema);
        assert_eq!(defaults.read_max_lines, 2000);
        assert_eq!(defaults.read_max_bytes, 50 * 1024);
        assert_eq!(defaults.max_loaded_skills, 16);
    }

    #[test]
    fn options_are_clamped() {
        let mut options = rb_schema::config::ToolOptions::with_max_result_chars(1);
        options.read_file.max_lines = 1;
        options.read_file.max_bytes = usize::MAX;
        options.use_skill.max_loaded = 0;
        let limits = ToolLimits::from_options(&options);
        assert_eq!(limits.read_max_lines, 50);
        assert_eq!(limits.read_max_bytes, 2 * 1024 * 1024);
        assert_eq!(limits.max_loaded_skills, 1);
    }

    #[test]
    fn a_state_without_limits_gives_the_defaults() {
        assert_eq!(
            ToolLimits::of(&crate::ToolState::new()),
            ToolLimits::default()
        );
        let mut state = crate::ToolState::new();
        let custom = ToolLimits {
            read_max_lines: 77,
            ..ToolLimits::default()
        };
        state.insert(custom);
        assert_eq!(ToolLimits::of(&state), custom);
    }
}
