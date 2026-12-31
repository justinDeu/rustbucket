//! What a client gets of a transcript: the newest messages when it opens,
//! attaches or sees a rewind, and the older ones a page at a time when it
//! asks (`LoadTranscript`). A long session opens without its whole history
//! crossing the socket, being parsed and laid out by the client.

use crate::Engine;
use anyhow::Result;
use rb_ipc::ServerEvent;
use rb_schema::transcript::{ContentBlock, TranscriptMessage};

/// About how many bytes of JSON of the newest messages an open, an attach or
/// a rewind sends. A screen of a session needs far less; a client that wants
/// more asks for it.
pub const TAIL_BYTES: usize = 256 * 1024;

/// The most bytes of JSON one page of older messages carries, whatever the
/// client asks for. Every frame stays far under [`rb_ipc::MAX_FRAME_BYTES`],
/// however long the session is.
pub const MAX_PAGE_BYTES: usize = 16 * 1024 * 1024;

/// The newest messages of a transcript and how many come before them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TranscriptTail {
    pub messages: Vec<TranscriptMessage>,
    pub earlier: usize,
}

impl TranscriptTail {
    /// The tail of `messages` a client gets at once.
    pub fn of(messages: &[TranscriptMessage]) -> Self {
        let start = page_start(messages, messages.len(), TAIL_BYTES);
        Self {
            messages: messages[start..].to_vec(),
            earlier: start,
        }
    }
}

/// Where the page that ends before `messages[end]` starts: the newest
/// messages before `end` whose JSON fits in `budget` bytes, and always one.
/// A page never starts on the results of calls made in the message before
/// it, so a call and its result reach the client together.
pub fn page_start(
    messages: &[impl std::borrow::Borrow<TranscriptMessage>],
    end: usize,
    budget: usize,
) -> usize {
    let mut start = end;
    let mut left = budget;
    while start > 0 {
        match rb_ipc::frame_size(messages[start - 1].borrow(), left) {
            Ok(size) => {
                left -= size;
                start -= 1;
            }
            Err(_) if start == end => {
                start -= 1;
                break;
            }
            Err(_) => break,
        }
    }
    while start > 0 && start < end && answers_calls(messages[start].borrow()) {
        start -= 1;
    }
    start
}

fn answers_calls(message: &TranscriptMessage) -> bool {
    message
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
}

/// The page of `messages` before the message `before`, and where it starts.
/// `None` when no message is `before`.
fn page_before(
    messages: &[TranscriptMessage],
    before: &str,
    budget: usize,
) -> Option<(Vec<TranscriptMessage>, usize)> {
    let end = messages.iter().position(|message| message.id == before)?;
    let start = page_start(messages, end, budget);
    Some((messages[start..end].to_vec(), start))
}

impl Engine {
    /// Answer `LoadTranscript`: the page of `session_id`'s transcript before
    /// the message `before`. A turn holds a live session's record for as
    /// long as it runs, so while one does the page comes from the log: what
    /// comes before a message a client holds was saved when it was added.
    /// Only a message the log does not have yet waits for the record.
    pub async fn transcript_page(
        &self,
        session_id: &str,
        before: &str,
        max_bytes: Option<u64>,
    ) -> Result<Vec<ServerEvent>> {
        let budget = max_bytes
            .map_or(MAX_PAGE_BYTES, |bytes| {
                usize::try_from(bytes).unwrap_or(usize::MAX)
            })
            .min(MAX_PAGE_BYTES);
        let page = match self.get_session(session_id).await {
            Some(record) => {
                let held = record
                    .try_lock()
                    .ok()
                    .map(|live| page_before(&live.messages, before, budget));
                match held {
                    Some(page) => page,
                    None => {
                        let saved = self
                            .store
                            .peek(session_id)
                            .await
                            .ok()
                            .and_then(|saved| page_before(&saved.messages, before, budget));
                        match saved {
                            Some(page) => Some(page),
                            None => page_before(&record.lock().await.messages, before, budget),
                        }
                    }
                }
            }
            None => page_before(&self.store.peek(session_id).await?.messages, before, budget),
        };
        let (messages, earlier, missing) = match page {
            Some((messages, earlier)) => (messages, earlier, false),
            None => (Vec::new(), 0, true),
        };
        Ok(vec![ServerEvent::TranscriptPage {
            session_id: session_id.to_string(),
            before: before.to_string(),
            messages,
            earlier,
            missing,
        }])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(id: usize, bytes: usize) -> TranscriptMessage {
        let mut message = TranscriptMessage::user_text("x".repeat(bytes));
        message.id = format!("m{id}");
        message
    }

    fn call_then_result(id: usize) -> [TranscriptMessage; 2] {
        let mut call = TranscriptMessage::assistant_text("reading");
        call.id = format!("m{id}");
        call.content.push(ContentBlock::ToolUse {
            id: format!("c{id}"),
            name: "read_file".into(),
            input: serde_json::json!({ "path": "a" }),
            preview: None,
        });
        let result = serde_json::json!({
            "id": format!("m{}", id + 1),
            "role": "User",
            "content": [{
                "type": "tool_result",
                "tool_use_id": format!("c{id}"),
                "output": "x".repeat(1000),
            }],
            "created_at": 0,
        });
        [call, serde_json::from_value(result).unwrap()]
    }

    #[test]
    fn a_short_transcript_is_sent_whole() {
        let messages: Vec<_> = (0..10).map(|i| text(i, 100)).collect();
        let tail = TranscriptTail::of(&messages);
        assert_eq!(tail.earlier, 0);
        assert_eq!(tail.messages, messages);
    }

    #[test]
    fn a_long_transcript_sends_the_newest_messages_that_fit() {
        let messages: Vec<_> = (0..100).map(|i| text(i, 10_000)).collect();
        let tail = TranscriptTail::of(&messages);
        let bytes: usize = tail
            .messages
            .iter()
            .map(|m| rb_ipc::frame_size(m, usize::MAX).unwrap())
            .sum();
        assert!(bytes <= TAIL_BYTES, "{bytes}");
        assert!(
            bytes + 10_100 > TAIL_BYTES,
            "the tail is as full as it fits"
        );
        assert_eq!(tail.earlier + tail.messages.len(), 100);
        assert_eq!(tail.messages[..], messages[tail.earlier..]);
    }

    #[test]
    fn a_message_bigger_than_the_budget_still_goes() {
        let messages = vec![text(0, 10), text(1, TAIL_BYTES * 2)];
        let tail = TranscriptTail::of(&messages);
        assert_eq!(tail.earlier, 1);
        assert_eq!(tail.messages.len(), 1);
    }

    #[test]
    fn a_page_does_not_start_on_results_whose_calls_it_lacks() {
        let mut messages = Vec::new();
        for pair in 0..40 {
            messages.extend(call_then_result(pair * 2));
        }
        // A budget that fits the last result and a bit more cuts between a
        // call and its result, and moves back to take the call.
        let one = rb_ipc::frame_size(&messages[79], usize::MAX).unwrap();
        let start = page_start(&messages, 80, one + 10);
        assert_eq!(start, 78);
        assert!(!answers_calls(&messages[start]));
    }

    #[test]
    fn paging_back_ends_with_every_message_once() {
        let mut messages: Vec<_> = (0..30).map(|i| text(i, 12_000)).collect();
        messages.extend(call_then_result(30));
        messages.extend((32..60).map(|i| text(i, 50)));
        let mut held = messages[TranscriptTail::of(&messages).earlier..].to_vec();
        let mut pages = 0;
        while let Some((page, earlier)) = page_before(&messages, &held[0].id, 5000) {
            if page.is_empty() {
                assert_eq!(earlier, 0);
                break;
            }
            assert_eq!(earlier + page.len() + held.len(), messages.len());
            held.splice(0..0, page);
            pages += 1;
        }
        assert_eq!(held, messages);
        assert!(pages > 1);
    }
}
