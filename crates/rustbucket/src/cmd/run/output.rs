//! What `rustbucket run` prints and how it exits.
//!
//! The stream is the session's own: the `SessionEvent`s the daemon sends
//! over its socket, each printed whole, with the session and the turn the
//! socket's short form leaves out, so a line stands alone for `jq` or `grep`.
//! The turn's `result` is one of them. The run adds an event only when the
//! daemon could not send the result.

use rb_ipc::stream::{Event, FailureKind, ResultSubtype, SessionEvent, TurnResult, unix_ms_now};

pub const EXIT_OK: i32 = 0;
/// The run failed: the provider, the daemon or the session.
pub const EXIT_ERROR: i32 = 1;
/// The command line, the configuration or a name in it was wrong.
pub const EXIT_USAGE: i32 = 2;
/// A tool call needed an answer under `--on-ask fail`.
pub const EXIT_NEEDS_INPUT: i32 = 3;
/// A limit stopped the turn: `--max-turns` or `--timeout`.
pub const EXIT_LIMIT: i32 = 4;
/// 128 plus SIGINT.
pub const EXIT_CANCELLED: i32 = 130;
/// 128 plus SIGTERM.
pub const EXIT_TERMINATED: i32 = 143;

/// How the run exits after a turn that ended with `result`. A signal the run
/// got decides on its own: the process that was sent SIGTERM exits as one
/// that was.
pub fn exit_code(result: &TurnResult, signal: Option<i32>) -> i32 {
    if let Some(signal) = signal {
        return 128 + signal;
    }
    match result.subtype {
        ResultSubtype::Success => EXIT_OK,
        ResultSubtype::Cancelled => EXIT_CANCELLED,
        ResultSubtype::Error => match result.failure_kind {
            Some(FailureKind::NeedsInput) => EXIT_NEEDS_INPUT,
            Some(FailureKind::MaxTurns | FailureKind::Timeout) => EXIT_LIMIT,
            Some(FailureKind::ConfigError) => EXIT_USAGE,
            _ => EXIT_ERROR,
        },
    }
}

/// An event of the stream as a line of JSON, whole.
pub fn event_line(event: &SessionEvent) -> serde_json::Result<String> {
    serde_json::to_string(event)
}

/// The `result` the run makes when the daemon sent none: a turn that never
/// started or never ended. `seq` follows the last event the run saw.
pub fn synthesized(session_id: Option<&str>, seq: u64, result: TurnResult) -> SessionEvent {
    SessionEvent {
        v: rb_ipc::EVENT_VERSION,
        seq,
        ts: Some(unix_ms_now()),
        session_id: session_id.unwrap_or_default().to_string(),
        turn_id: None,
        parent_tool_use_id: None,
        event: Event::Result(result),
        wire: Default::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(subtype: ResultSubtype, kind: Option<FailureKind>) -> TurnResult {
        let mut result = TurnResult::failed(FailureKind::Internal, "x");
        result.subtype = subtype;
        result.failure_kind = kind;
        result
    }

    #[test]
    fn each_way_a_turn_ends_has_its_own_exit_status() {
        let code = |subtype, kind| exit_code(&result(subtype, kind), None);
        assert_eq!(code(ResultSubtype::Success, None), 0);
        assert_eq!(
            code(ResultSubtype::Error, Some(FailureKind::AuthError)),
            1,
            "a failed provider is a run error"
        );
        assert_eq!(code(ResultSubtype::Error, Some(FailureKind::Internal)), 1);
        assert_eq!(
            code(ResultSubtype::Error, Some(FailureKind::ConfigError)),
            2
        );
        assert_eq!(code(ResultSubtype::Error, Some(FailureKind::NeedsInput)), 3);
        assert_eq!(code(ResultSubtype::Error, Some(FailureKind::MaxTurns)), 4);
        assert_eq!(code(ResultSubtype::Error, Some(FailureKind::Timeout)), 4);
        assert_eq!(code(ResultSubtype::Cancelled, None), 130);
    }

    #[test]
    fn a_signal_sets_the_exit_status_whatever_the_result_says() {
        let done = result(ResultSubtype::Success, None);
        assert_eq!(exit_code(&done, Some(libc::SIGINT)), EXIT_CANCELLED);
        assert_eq!(exit_code(&done, Some(libc::SIGTERM)), EXIT_TERMINATED);
    }

    #[test]
    fn the_result_line_is_the_event_with_its_envelope() {
        let event = synthesized(Some("s1"), 7, result(ResultSubtype::Success, None));
        let line: serde_json::Value = serde_json::from_str(&event_line(&event).unwrap()).unwrap();
        assert_eq!(line["v"], 2);
        assert_eq!(line["seq"], 7);
        assert_eq!(line["session_id"], "s1");
        assert_eq!(line["type"], "result");
        assert_eq!(line["subtype"], "success");
        assert!(line["ts"].as_u64().is_some_and(|ts| ts > 1_700_000_000_000));
        assert!(
            line.get("sid").is_none(),
            "the socket's short form stays inside"
        );
    }
}
