//! Tool arguments that did not parse: the message the model gets and the
//! short marker kept in their place.

pub(super) const TRUNCATED_TOOL_ARGS_MESSAGE: &str = "Tool arguments were not valid JSON. This usually means your previous \
     response was cut off at the output token limit while emitting this tool \
     call. Retry with a smaller, more targeted call — for an edit, change only \
     the lines that differ instead of rewriting a whole block.";

/// Upper bound on the unparseable raw argument buffer kept on a
/// malformed tool_use. A truncated multi-KB edit must not be carried
/// through transcript history and IPC verbatim.
const MALFORMED_ARGS_MARKER_CHARS: usize = 200;

/// Trim an unparseable tool-argument buffer down to a short marker. The
/// full buffer is invalid JSON anyway; the dispatch loop turns any
/// non-object input into a recoverable tool error.
pub(super) fn truncate_malformed_args(raw: &str) -> String {
    if raw.chars().count() <= MALFORMED_ARGS_MARKER_CHARS {
        raw.to_string()
    } else {
        let mut out: String = raw.chars().take(MALFORMED_ARGS_MARKER_CHARS).collect();
        out.push('…');
        out
    }
}
