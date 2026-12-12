//! An extract of the last answer, local to this terminal. A turn can spend
//! minutes at an approval or produce several intermediate answers before
//! it actually finishes. Only TurnReady starts the quiet period.

use rb_ipc::{ContentBlock, Role, ServerEvent, TranscriptMessage};
use std::time::{Duration, Instant};

const QUIET: Duration = Duration::from_secs(120);

#[derive(Default, Debug)]
pub(crate) enum Recap {
    #[default]
    Off,
    Answer(String),
    Waiting {
        due: Instant,
        text: String,
    },
    Shown(String),
}

impl Recap {
    pub fn observe(&mut self, event: &ServerEvent, now: Instant) {
        match event {
            ServerEvent::SessionOpened { .. }
            | ServerEvent::AttachAccepted { .. }
            | ServerEvent::SessionRewound { .. }
            | ServerEvent::Subscribed { .. }
            | ServerEvent::SessionClosed { .. }
            | ServerEvent::TurnCancelled { .. }
            | ServerEvent::TurnLimitReached { .. }
            | ServerEvent::Error { .. }
            | ServerEvent::AssistantMessageStart => *self = Self::Off,
            ServerEvent::MessageAdded { message } if message.role == Role::User => {
                *self = Self::Off;
            }
            ServerEvent::AssistantMessageFinished { message }
            | ServerEvent::MessageAdded { message }
                if message.role == Role::Assistant =>
            {
                *self = extract(message).map(Self::Answer).unwrap_or_default();
            }
            ServerEvent::TurnReady { .. } => {
                if let Self::Answer(text) = self {
                    *self = Self::Waiting {
                        due: now + QUIET,
                        text: std::mem::take(text),
                    };
                }
            }
            _ => {}
        }
    }

    /// Activity postpones a pending recap or dismisses a visible one.
    pub fn activity(&mut self, now: Instant) -> bool {
        match self {
            Self::Waiting { due, .. } => *due = now + QUIET,
            Self::Shown(_) => {
                *self = Self::Off;
                return true;
            }
            _ => {}
        }
        false
    }

    pub fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Waiting { due, .. } => Some(*due),
            _ => None,
        }
    }

    pub fn display(&mut self, now: Instant, available: bool) -> Option<&str> {
        if let Self::Waiting { due, text } = self
            && now >= *due
        {
            *self = if available {
                Self::Shown(std::mem::take(text))
            } else {
                Self::Off
            };
        }
        match self {
            Self::Shown(text) if available => Some(text),
            _ => None,
        }
    }
}

/// Extract an outcome and, when present, a caveat or next step. Leave
/// reasoning, snippets and tool arguments out. Only scan a bounded prefix.
fn extract(message: &TranscriptMessage) -> Option<String> {
    let mut answer = String::new();
    for block in &message.content {
        match block {
            ContentBlock::Text { text } => {
                let room = 8192usize.saturating_sub(answer.len());
                if room == 0 {
                    break;
                }
                answer.push_str(&text[..text.floor_char_boundary(room.min(text.len()))]);
                answer.push('\n');
            }
            ContentBlock::ToolUse { .. } => return None,
            _ => {}
        }
    }
    if answer.trim().chars().count() <= 140 {
        return None;
    }
    let mut fence = false;
    let mut first = None;
    let mut follow = None;
    for raw in answer.lines() {
        let line = raw.trim();
        if line.starts_with("```") || line.starts_with("~~~") {
            fence = !fence;
            continue;
        }
        if fence || line.starts_with(['#', '|']) || raw.starts_with("    ") {
            continue;
        }
        let line = line
            .trim_start_matches(['-', '*', ' '])
            .replace("**", "")
            .replace('`', "");
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.len() < 12 {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if first.is_none() {
            first = Some(line);
        } else if [
            "remaining",
            "next",
            "blocked",
            "failed",
            "still",
            "warning",
            "needs",
            "pending",
            "unverified",
            "not run",
        ]
        .iter()
        .any(|word| lower.contains(word))
        {
            // An unresolved caveat matters more than an earlier green check.
            follow = Some(line);
            break;
        } else if follow.is_none() && lower.contains("passed") {
            follow = Some(line);
        }
    }
    let mut text = first?;
    let cap = if follow.is_some() { 112 } else { 208 };
    if let Some((end, _)) = text.char_indices().nth(cap) {
        text.truncate(end);
        text.push('…');
    }
    if let Some(line) = follow {
        text.push_str(" · ");
        text.extend(line.chars().take(96));
        if line.chars().nth(96).is_some() {
            text.push('…');
        }
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer() -> ServerEvent {
        ServerEvent::AssistantMessageFinished {
            message: TranscriptMessage::new(
                Role::Assistant,
                vec![ContentBlock::Text {
                    text: format!(
                        "## Report\nMigrated the parser.\n```rs\n{}\n```\nStill waiting for the server.",
                        "private example ".repeat(12)
                    ),
                }],
            ),
        }
    }

    #[test]
    fn prefer_an_outstanding_problem_to_a_passing_check() {
        let message = TranscriptMessage::new(
            Role::Assistant,
            vec![ContentBlock::Text {
                text: format!(
                    "Updated the parser.\nAll unit tests passed.\n{}\nIntegration is still blocked.",
                    "Implementation details. ".repeat(8)
                ),
            }],
        );
        assert_eq!(
            extract(&message).as_deref(),
            Some("Updated the parser. · Integration is still blocked.")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_time_starts_on_completion_and_activity_dismisses_the_recap_once() {
        let now = tokio::time::Instant::now().into_std();
        let ready = ServerEvent::TurnReady {
            session_id: "test".into(),
        };
        let mut recap = Recap::default();
        recap.observe(&answer(), now);
        assert!(recap.deadline().is_none());
        recap.observe(&ready, now);
        let later = now + Duration::from_secs(75);
        recap.activity(later);
        assert_eq!(recap.display(now + QUIET, true), None);
        assert_eq!(
            recap.display(later + QUIET, true),
            Some("Migrated the parser. · Still waiting for the server.")
        );
        assert!(recap.activity(later + QUIET));
        recap.observe(&ready, later + QUIET);
        assert_eq!(recap.display(later + QUIET * 3, true), None);
    }

    #[tokio::test(start_paused = true)]
    async fn no_recap_when_blocked_superseded_or_cancelled() {
        let now = tokio::time::Instant::now().into_std();
        let ready = ServerEvent::TurnReady {
            session_id: "t".into(),
        };
        let mut recap = Recap::default();
        for stop in [
            ServerEvent::AssistantMessageStart,
            ServerEvent::TurnCancelled {
                session_id: "t".into(),
            },
        ] {
            recap.observe(&answer(), now);
            recap.observe(&stop, now);
            recap.observe(&ready, now);
            assert_eq!(recap.display(now + QUIET, true), None);
        }
        recap.observe(&answer(), now);
        recap.observe(&ready, now);
        assert_eq!(recap.display(now + QUIET, false), None);
        assert_eq!(recap.deadline(), None);
    }
}
