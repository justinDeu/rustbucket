//! Server event reducer for the TUI: the session view takes the event (see
//! [`rb_client::view::reduce`]), and the terminal keeps the live tail of the
//! tool call that runs.

use crate::diagnostics::UiDiagnostics;
use crate::state::*;
use rb_ipc::{ContentBlock, ServerEvent};

/// Reduce a server event into the TUI snapshot.
pub fn reduce_server_event(
    snapshot: &mut TuiSnapshot,
    _diagnostics: &mut UiDiagnostics,
    event: ServerEvent,
) -> anyhow::Result<()> {
    if let Some((initial, events)) = child_events(snapshot, &event) {
        if initial {
            snapshot.observation_live_output.clear();
        }
        for event in events {
            reduce_live_output(&mut snapshot.observation_live_output, event);
        }
    } else if !matches!(event, ServerEvent::ChildObservation { .. }) {
        reduce_live_output(&mut snapshot.live_output, &event);
    }
    rb_client::view::reduce(&mut snapshot.view, event)
}

/// The initial snapshot and live updates must pass the same watch checks
/// for playback and live tool output as they do for the transcript.
pub(crate) fn child_events<'a>(
    snapshot: &TuiSnapshot,
    event: &'a ServerEvent,
) -> Option<(bool, &'a [ServerEvent])> {
    let ServerEvent::ChildObservation {
        observer_id,
        parent_session_id,
        child_session_id,
        snapshot: initial,
        events,
        ..
    } = event
    else {
        return None;
    };
    snapshot
        .observation
        .as_ref()
        .is_some_and(|o| {
            !o.ended
                && o.observer_id == *observer_id
                && o.parent_session_id == *parent_session_id
                && o.child_session_id == *child_session_id
                && snapshot.session_id.as_ref() == Some(parent_session_id)
                && (*initial != o.initialized)
        })
        .then_some((*initial, events.as_slice()))
}

fn reduce_live_output(live_output: &mut Vec<crate::live_output::LiveOutput>, event: &ServerEvent) {
    match event {
        ServerEvent::ToolOutputDelta {
            tool_use_id,
            text,
            skipped_bytes,
        } => {
            let live = &mut *live_output;
            let index = match live.iter().position(|l| &l.tool_use_id == tool_use_id) {
                Some(index) => index,
                None => {
                    live.push(crate::live_output::LiveOutput::new(tool_use_id.clone()));
                    live.len() - 1
                }
            };
            live[index].push(text, *skipped_bytes);
        }
        // A result replaces the live tail of its call.
        ServerEvent::MessageAdded { message } => {
            for block in &message.content {
                if let ContentBlock::ToolResult { tool_use_id, .. } = block {
                    live_output.retain(|live| &live.tool_use_id != tool_use_id);
                }
            }
        }
        // The view starts its streaming state over on these, and the tails
        // of the calls it streamed go with it.
        ServerEvent::AssistantMessageStart
        | ServerEvent::AssistantMessageFinished { .. }
        | ServerEvent::TurnCancelled { .. }
        | ServerEvent::SessionRewound { .. }
        | ServerEvent::Error { .. } => live_output.clear(),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_ipc::*;

    fn reduce_one(snap: &mut TuiSnapshot, event: ServerEvent) {
        reduce_server_event(snap, &mut UiDiagnostics::default(), event).unwrap();
    }

    #[test]
    fn output_deltas_build_the_tail_of_the_running_call() {
        let mut snap = TuiSnapshot::default();
        for text in ["one\ntw", "o\n", "thr"] {
            reduce_one(
                &mut snap,
                ServerEvent::ToolOutputDelta {
                    tool_use_id: "call-1".into(),
                    text: text.into(),
                    skipped_bytes: 0,
                },
            );
        }
        let live = &snap.live_output;
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].display_lines(), vec!["one", "two", "thr"]);
    }

    #[test]
    fn each_call_keeps_its_own_tail_and_its_result_clears_it() {
        let mut snap = TuiSnapshot::default();
        for id in ["a", "b"] {
            reduce_one(
                &mut snap,
                ServerEvent::ToolOutputDelta {
                    tool_use_id: id.into(),
                    text: format!("from {id}\n"),
                    skipped_bytes: 0,
                },
            );
        }
        assert_eq!(snap.live_output.len(), 2);

        reduce_one(
            &mut snap,
            ServerEvent::MessageAdded {
                message: TranscriptMessage {
                    id: "m".into(),
                    role: Role::Tool,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "a".into(),
                        output: "status: 0".into(),
                        is_error: false,
                        tool_name: Some("shell".into()),
                        input: None,
                        display: None,
                        modified_by: Vec::new(),
                        cleared_at: None,
                        images: Vec::new(),
                    }],
                    created_at: 0,
                },
            },
        );

        let left: Vec<&str> = snap
            .live_output
            .iter()
            .map(|l| l.tool_use_id.as_str())
            .collect();
        assert_eq!(left, vec!["b"], "the result of a replaces only a's tail");
    }

    #[test]
    fn a_new_assistant_message_and_a_cancel_drop_stale_tails() {
        let mut snap = TuiSnapshot::default();
        reduce_one(
            &mut snap,
            ServerEvent::ToolOutputDelta {
                tool_use_id: "a".into(),
                text: "x\n".into(),
                skipped_bytes: 0,
            },
        );
        reduce_one(&mut snap, ServerEvent::AssistantMessageStart);
        assert!(snap.live_output.is_empty());
        reduce_one(
            &mut snap,
            ServerEvent::ToolOutputDelta {
                tool_use_id: "a".into(),
                text: "y\n".into(),
                skipped_bytes: 0,
            },
        );
        reduce_one(
            &mut snap,
            ServerEvent::TurnCancelled {
                session_id: "s".into(),
            },
        );
        assert!(snap.live_output.is_empty());
    }
}
