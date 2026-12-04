//! The lines a host writes to `rustbucket run --input-format stream-json`,
//! one JSON object each, while the run goes on:
//!
//! ```json
//! {"type":"user_message","text":"now run the tests"}
//! {"type":"answer","approval_id":"a1","approved":true}
//! {"type":"answer_question","id":"q-1","choice":"trust"}
//! {"type":"interrupt"}
//! {"type":"shutdown"}
//! ```

use rb_schema::approval::ApprovalDecision;
use serde::Deserialize;

/// One line of input.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Control {
    /// Another message for the model. It waits for the turn that runs, and
    /// starts the next turn when that one ends.
    UserMessage {
        text: String,
        /// When the message reaches the model. Only `queue` exists: after
        /// the turn in progress.
        #[serde(default)]
        delivery: Option<String>,
    },
    /// The answer to an `approval_requested` event. Without `approval_id` it
    /// answers every approval still open.
    Answer {
        #[serde(default)]
        approval_id: Option<String>,
        #[serde(flatten)]
        decision: ApprovalDecision,
    },
    /// The answer to a `question` line: the id of the option picked, and
    /// the form's values for an option that submits them.
    AnswerQuestion {
        id: String,
        choice: String,
        #[serde(default)]
        values: Option<serde_json::Map<String, serde_json::Value>>,
    },
    /// Stop what the session is doing now: cancel the turn that runs, or
    /// deny the approvals it waits on. The run goes on with the next
    /// message.
    Interrupt,
    /// No more input, as the end of stdin says. Messages already read still
    /// run, and then the run ends.
    Shutdown,
}

/// The delivery a `user_message` may name.
const QUEUE: &str = "queue";

/// Read one line. `Ok(None)` for a blank line.
pub fn parse_line(line: &str) -> Result<Option<Control>, String> {
    let line = line.trim();
    if line.is_empty() {
        return Ok(None);
    }
    let control: Control =
        serde_json::from_str(line).map_err(|err| format!("not a control line ({err}): {line}"))?;
    if let Control::UserMessage {
        delivery: Some(delivery),
        ..
    } = &control
        && delivery != QUEUE
    {
        return Err(format!(
            "delivery {delivery:?} is not supported, only {QUEUE:?}: {line}"
        ));
    }
    Ok(Some(control))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::approval::ApprovalScope;

    fn parse(line: &str) -> Control {
        parse_line(line).expect("parses").expect("not blank")
    }

    #[test]
    fn a_question_is_answered_by_its_id_with_an_option() {
        let Control::AnswerQuestion { id, choice, values } = parse(
            r#"{"type":"answer_question","id":"q-1","choice":"accept","values":{"name":"shop"}}"#,
        ) else {
            panic!("an answer to a question");
        };
        assert_eq!((id.as_str(), choice.as_str()), ("q-1", "accept"));
        assert_eq!(values.unwrap()["name"], "shop");
    }

    #[test]
    fn a_user_message_carries_its_text() {
        let Control::UserMessage { text, delivery } =
            parse(r#"{"type":"user_message","text":"hi"}"#)
        else {
            panic!("a user message");
        };
        assert_eq!(text, "hi");
        assert_eq!(delivery, None);
    }

    #[test]
    fn only_the_queue_delivery_exists() {
        assert!(parse_line(r#"{"type":"user_message","text":"hi","delivery":"queue"}"#).is_ok());
        let err = parse_line(r#"{"type":"user_message","text":"hi","delivery":"now"}"#)
            .expect_err("steering is not here");
        assert!(err.contains("not supported"), "{err}");
    }

    #[test]
    fn an_answer_is_a_decision_with_the_approval_it_is_for() {
        let Control::Answer {
            approval_id,
            decision,
        } = parse(r#"{"type":"answer","approval_id":"a1","approved":true,"scope":"session"}"#)
        else {
            panic!("an answer");
        };
        assert_eq!(approval_id.as_deref(), Some("a1"));
        assert!(decision.approved);
        assert_eq!(decision.scope, ApprovalScope::Session);

        let Control::Answer {
            approval_id,
            decision,
        } = parse(r#"{"type":"answer","approved":false,"reason":"not that"}"#)
        else {
            panic!("an answer");
        };
        assert_eq!(approval_id, None);
        assert_eq!(decision.reason.as_deref(), Some("not that"));
    }

    #[test]
    fn interrupt_and_shutdown_take_no_fields() {
        assert!(matches!(
            parse(r#"{"type":"interrupt"}"#),
            Control::Interrupt
        ));
        assert!(matches!(parse(r#"{"type":"shutdown"}"#), Control::Shutdown));
    }

    #[test]
    fn blank_lines_are_skipped_and_nonsense_is_named() {
        assert!(parse_line("  \n").unwrap().is_none());
        assert!(parse_line("hello").unwrap_err().contains("hello"));
        assert!(parse_line(r#"{"type":"quiesce"}"#).is_err());
    }
}
