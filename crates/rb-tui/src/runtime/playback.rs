//! Pace only the transcript's visible prose. Commands, hooks and other
//! panels always have the full stream and the actual committed message.
use crate::state::TuiSnapshot;
use rb_client::view::StreamingBlock;
use rb_ipc::{ContentBlock, ServerEvent};
use std::time::{Duration, Instant};
use unicode_segmentation::UnicodeSegmentation;

pub(super) const FRAME: Duration = Duration::from_millis(16);
// Smooth over short variations in packet size. When a large burst arrives,
// raise the speed enough to drain it within this many seconds of UI time.
const RESPONSE: f64 = 0.12;
const MAX_LAG: f64 = 0.32;

pub(super) fn is_delta(event: &ServerEvent) -> bool {
    match event {
        ServerEvent::ChildObservation {
            snapshot: false,
            ended: false,
            events,
            ..
        } => !events.is_empty() && events.iter().all(is_delta),
        ServerEvent::AssistantTextDelta { .. }
        | ServerEvent::AssistantThinkingDelta { .. }
        | ServerEvent::AssistantToolUseDelta { .. }
        | ServerEvent::ToolOutputDelta { .. } => true,
        _ => false,
    }
}

#[derive(Default)]
pub(super) struct Playback {
    session: Option<String>,
    finished: Option<String>,
    pace: Pace,
}

impl Playback {
    pub fn next(&self) -> Option<Instant> {
        self.pace.next
    }

    pub fn visible_bytes(&self) -> Option<usize> {
        self.next().map(|_| self.pace.shown)
    }

    pub fn finished_id(&self) -> Option<&str> {
        self.finished.as_deref()
    }

    // Observe boundaries before reduction. A whole answer, including the
    // finish event, can arrive in the same batch before we draw even once.
    pub fn observe(&mut self, snapshot: &TuiSnapshot, event: &ServerEvent) {
        let events = if snapshot.observation.is_some() {
            match crate::events::child_events(snapshot, event) {
                Some((false, events)) => events,
                Some((true, _)) => {
                    *self = Self::default();
                    return;
                }
                None => return,
            }
        } else {
            std::slice::from_ref(event)
        };
        let session = snapshot.input_session_id().unwrap_or_default();
        // On reattach the current block may contain a large, already
        // visible prefix. A block boundary within a child batch resets it.
        let mut seen = match snapshot.displayed_transcript().streaming.blocks.last() {
            Some(StreamingBlock::Text { text }) => text.len(),
            _ => 0,
        };
        for event in events {
            match event {
                ServerEvent::AssistantTextDelta { text } if !text.is_empty() => {
                    self.start_if_needed(session, seen);
                }
                ServerEvent::AssistantMessageFinished { message }
                    if matches!(message.content.last(), Some(ContentBlock::Text { .. }))
                        && message.content.iter().all(|b| {
                            matches!(b, ContentBlock::Thinking { .. } | ContentBlock::Text { .. })
                        }) =>
                {
                    // Some providers send only a final message.
                    self.start_if_needed(session, seen);
                    self.finished = Some(message.id.clone());
                    seen = 0;
                }
                ServerEvent::AssistantMessageStart
                | ServerEvent::AssistantMessageFinished { .. }
                | ServerEvent::AssistantToolUseStart { .. }
                | ServerEvent::AssistantThinkingDelta { .. }
                | ServerEvent::TurnCancelled { .. }
                | ServerEvent::SessionOpened { .. }
                | ServerEvent::SessionRewound { .. }
                | ServerEvent::Error { .. } => {
                    *self = Self::default();
                    seen = 0;
                }
                _ => {}
            }
        }
    }

    fn start_if_needed(&mut self, session: &str, seen: usize) {
        if self.session.as_deref() != Some(session) || self.finished.is_some() {
            *self = Self {
                session: Some(session.to_owned()),
                pace: Pace {
                    shown: seen,
                    received: seen,
                    ..Default::default()
                },
                finished: None,
            };
        }
    }

    pub fn advance(&mut self, snapshot: &TuiSnapshot, now: Instant) {
        let Some(session) = &self.session else { return };
        let transcript = snapshot.displayed_transcript();
        let text = if session != snapshot.input_session_id().unwrap_or_default() {
            None
        } else if let Some(id) = &self.finished {
            transcript
                .messages
                .last()
                .filter(|m| m.id == *id)
                .and_then(|m| match m.content.last()? {
                    ContentBlock::Text { text } => Some(text),
                    _ => None,
                })
        } else {
            match transcript.streaming.blocks.last() {
                Some(StreamingBlock::Text { text }) => Some(text),
                _ => None,
            }
        };
        if let Some(text) = text
            && text.len() >= self.pace.received
            && text.is_char_boundary(self.pace.received)
            && text.is_char_boundary(self.pace.shown)
        {
            self.pace.reveal(text, now);
            if self.next().is_some() || self.finished.is_none() {
                return;
            }
        }
        *self = Self::default();
    }
}

#[derive(Default)]
struct Pace {
    received: usize,
    shown: usize,
    pending: usize,
    arrived: Option<Instant>,
    painted: Option<Instant>,
    // Rates are graphemes per second. Keep fractional steps between
    // frames so 90 characters/s doesn't get rounded down to 62.5.
    incoming: f64,
    speed: f64,
    fraction: f64,
    next: Option<Instant>,
}

impl Pace {
    fn reveal(&mut self, text: &str, now: Instant) {
        let frame = FRAME.as_secs_f64();
        let prior = self.pending;
        if text.len() > self.received {
            // Count only new text. The actual cut below always uses the
            // current string, including clusters split across deltas.
            let added = text[self.received..].graphemes(true).count();
            self.received = text.len();
            self.pending += added;
            let elapsed = self
                .arrived
                .replace(now)
                .map(|t| now.saturating_duration_since(t).as_secs_f64());
            self.incoming = match elapsed {
                Some(dt) if dt < MAX_LAG => {
                    // Time-weighted average of the previous estimate and
                    // added / dt, well-defined even for coincident arrivals.
                    (RESPONSE * self.incoming + added as f64) / (RESPONSE + dt)
                }
                _ => 0.0,
            };
            self.speed = self
                .incoming
                .max(1.0 / frame)
                .max(self.pending as f64 / MAX_LAG);
        }
        if self.pending == 0 || self.next.is_some_and(|due| now < due) {
            return;
        }
        let elapsed = self
            .painted
            .replace(now)
            .map_or(0.0, |t| now.saturating_duration_since(t).as_secs_f64());
        // A late redraw can catch up on old text. Time spent waiting for
        // the provider is never credit to dump a newly arrived packet.
        let budget = (self.fraction + elapsed * self.speed).clamp(1.0, prior as f64 + 1.0);
        let step = budget.floor() as usize;
        self.fraction = budget.fract();
        let remaining = &text[self.shown..];
        if step >= self.pending {
            self.shown = text.len();
        } else {
            self.shown += remaining
                .grapheme_indices(true)
                .nth(step)
                .map_or(remaining.len(), |(byte, _)| byte);
        }
        self.pending = if self.shown == text.len() {
            0
        } else {
            self.pending - step
        };
        self.next = (self.pending > 0).then_some(now + FRAME);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_small_burst_types_one_grapheme_at_a_time_then_sleeps() {
        let mut pace = Pace::default();
        let now = tokio::time::Instant::now().into_std();
        let text = "á👩‍🔧🇨🇦b";
        for (tick, expected) in ["á", "á👩‍🔧", "á👩‍🔧🇨🇦", text].into_iter().enumerate()
        {
            let at = now + FRAME * tick as u32;
            pace.reveal(text, at);
            assert_eq!(&text[..pace.shown], expected);
            pace.reveal(text, at + FRAME / 2);
            assert_eq!(&text[..pace.shown], expected);
        }
        assert_eq!(pace.next, None);
    }

    #[tokio::test(start_paused = true)]
    async fn speed_tracks_the_input_rate_and_preserves_fractional_steps() {
        let mut pace = Pace::default();
        let now = tokio::time::Instant::now().into_std();
        let mut text = String::new();
        // Four frames per packet, from 94 to 1,500 graphemes/s and back.
        let mut tick = 0;
        for packet in [6, 96, 12] {
            let mut steps = vec![];
            for i in 0..120 {
                if i % 4 == 0 {
                    text.push_str(&"x".repeat(packet));
                }
                let before = pace.shown;
                pace.reveal(&text, now + FRAME * tick);
                tick += 1;
                if i >= 80 {
                    steps.push(pace.shown - before);
                }
            }
            assert!(steps.iter().all(|n| *n > 0 && *n < packet), "{steps:?}");
            assert!(
                steps.iter().sum::<usize>().abs_diff(packet * 10) <= 1,
                "{steps:?}"
            );
        }
        pace.reveal(&text, now + FRAME * tick + Duration::from_millis(320));
        assert_eq!(pace.shown, text.len());
        assert_eq!(pace.next, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_large_delta_after_a_stall_never_uses_a_byte_cutoff_or_idle_credit() {
        let mut pace = Pace::default();
        let now = tokio::time::Instant::now().into_std();
        pace.reveal("ab", now);
        let text = format!("ab{}", "界".repeat(1200));
        let arrival = now + Duration::from_secs(2);
        pace.reveal(&text, arrival);
        assert_eq!(&text[..pace.shown], "ab界");
        for tick in 1..=20 {
            let before = pace.shown;
            pace.reveal(&text, arrival + FRAME * tick);
            assert!(text.is_char_boundary(pace.shown));
            assert!((1..=183).contains(&(pace.shown - before)));
        }
        assert_eq!(pace.shown, text.len());
        assert_eq!(pace.next, None);
    }

    #[tokio::test(start_paused = true)]
    async fn watching_a_child_skips_backfill_and_keeps_parent_events_separate() {
        let now = tokio::time::Instant::now().into_std();
        let mut snapshot = TuiSnapshot::from(crate::state::SessionView {
            session_id: Some("main".into()),
            ..Default::default()
        });
        snapshot.begin_observation("watch".into(), "child".into());
        let mut playback = Playback::default();
        let update = |initial, text: &str| ServerEvent::ChildObservation {
            observer_id: "watch".into(),
            parent_session_id: "main".into(),
            child_session_id: "child".into(),
            snapshot: initial,
            events: vec![ServerEvent::AssistantTextDelta { text: text.into() }],
            ended: false,
            earlier: 0,
        };
        for (initial, text) in [(true, "existing"), (false, "abcdef")] {
            let event = update(initial, text);
            assert_eq!(is_delta(&event), !initial);
            playback.observe(&snapshot, &event);
            rb_client::view::reduce(&mut snapshot.view, event).unwrap();
            playback.advance(&snapshot, now);
            if initial {
                assert_eq!(playback.next(), None);
            }
        }
        assert_eq!(playback.visible_bytes(), Some("existinga".len()));
        let cancel = ServerEvent::TurnCancelled {
            session_id: "main".into(),
        };
        playback.observe(&snapshot, &cancel);
        assert!(playback.next().is_some());
        snapshot.observation = None;
        playback.advance(&snapshot, now);
        assert!(playback.next().is_none());
    }
}
