//! The messages before the first one the transcript holds. An open, an
//! attach and a rewind send the newest messages only; `rb.ui.transcript
//! .load_earlier` and a search ask for the rest, one request at a time and
//! once per first message, so a panel that asks at every frame while it
//! shows the top sends one request.

use super::*;
use rb_client::client::PendingReply;

/// How long after a request failed (the daemon refused it, or the link went
/// before it answered) the same request may go again.
pub(super) const RETRY_AFTER: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) struct EarlierLoad {
    /// Something asked since the loop last looked.
    pub wanted: bool,
    /// The session and first message last asked about. The same pair is not
    /// asked again: its page came (and moved the first message, or was
    /// dropped as stale) or came back missing. A failed request may go again
    /// once `retry_at` has passed and the loop said so (`retry`).
    asked: Option<(String, String)>,
    retry_at: Option<Instant>,
    retry: bool,
    /// The reply of the request in flight.
    pub reply: Option<PendingReply>,
    /// The search hit that still precedes the loaded transcript.
    target: Option<String>,
}

impl EarlierLoad {
    /// Forget the request in flight and what was asked: the transcript was
    /// sent anew, or the link was replaced.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// When a failed request may go again.
    pub fn retry_at(&self) -> Option<Instant> {
        self.retry_at
    }

    /// Whether the time to try a failed request again came: it may go at
    /// the next ask, and the loop draws a frame so the panel that wants it
    /// asks.
    pub fn tick(&mut self, now: Instant) -> bool {
        if self.retry_at.is_some_and(|at| at <= now) {
            self.retry_at = None;
            self.retry = true;
            return true;
        }
        false
    }

    fn failed(&mut self) {
        self.retry_at = Some(Instant::now() + RETRY_AFTER);
        self.retry = false;
    }
}

/// Wait for the reply of the request in flight; pending without one.
pub(super) async fn answer(
    reply: &mut Option<PendingReply>,
) -> std::result::Result<Vec<ServerEvent>, tokio::sync::oneshot::error::RecvError> {
    match reply {
        Some(reply) => reply.await,
        None => std::future::pending().await,
    }
}

impl TuiRuntime {
    /// Put the transcript cursor on a saved message. Reuse the ordinary
    /// page requests, one at a time, instead of blocking input on the log.
    pub(super) fn focus_saved_message(&mut self, message_id: String) {
        self.clear_search();
        self.surface.transcript_cursor = None;
        self.surface.mode = "normal".into();
        self.surface.focus = Some("transcript".into());
        self.lua_ui.earlier.target = Some(message_id);
        self.seek_saved_message();
    }

    fn seek_saved_message(&mut self) {
        use rb_ipc::ContentBlock;
        let Some(target) = self.lua_ui.earlier.target.take() else {
            return;
        };
        if self.surface.mode != "normal"
            || self.snapshot.observation.is_some()
            || self.surface.transcript_cursor.is_some()
        {
            return;
        }
        let transcript = &self.snapshot.transcript;
        let message = transcript.messages.iter().find(|m| m.id == target);
        // Tool results are drawn inside the call. Its navigable item is
        // the call id, and the call can be on the preceding page.
        let call = message.and_then(|m| {
            m.content.iter().find_map(|block| match block {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
                _ => None,
            })
        });
        let waiting = message.is_none()
            || call.as_ref().is_some_and(|id| {
                !transcript.messages.iter().any(|m| {
                    m.content
                        .iter()
                        .any(|b| matches!(b, ContentBlock::ToolUse { id: tool, .. } if tool == id))
                })
            });
        if waiting {
            self.lua_ui.earlier.target = Some(target);
            if transcript.earlier == 0 {
                self.lost_saved_message();
            } else {
                self.lua_ui.earlier.wanted = true;
            }
            return;
        }
        if let Some(id) = &call {
            self.surface.folds.insert(id.clone(), true);
        }
        let cursor = call.unwrap_or(target);
        self.surface.transcript_cursor = Some(cursor.clone());
        // The panel map still describes the previous transcript until draw.
        self.surface.pending_cursor_visibility = Some(cursor);
    }

    fn lost_saved_message(&mut self) {
        if self.lua_ui.earlier.target.take().is_some() {
            self.host_notice(super::lua_ui::HostNotice::notify(crate::lua::Toast {
                text: "Could not load that message. Search again to refresh the results.".into(),
                level: crate::lua::ToastLevel::Warn,
                timeout_ms: None,
                desktop: false,
                source: "ui".into(),
            }));
        }
    }

    /// Send the request `rb.ui.transcript.load_earlier` asked for: the page
    /// of messages before the first one the transcript holds, unless one is
    /// in flight, that one was asked about already, or nothing comes before
    /// it. The TUI asks for as much as the daemon sends in one page: each
    /// page rebuilds the transcript panel's index once.
    pub(super) async fn load_earlier(&mut self) {
        let earlier = &mut self.lua_ui.earlier;
        if !std::mem::take(&mut earlier.wanted) || earlier.reply.is_some() {
            return;
        }
        // The transcript on show: the session's, or a child's in its view. A
        // live child's view holds all of it; a finished child's pages in
        // what comes before its saved tail.
        let (session_id, transcript) = match &self.snapshot.observation {
            Some(observation) => (
                Some(observation.child_session_id.clone()),
                &observation.view.transcript,
            ),
            None => (self.snapshot.session_id.clone(), &self.snapshot.transcript),
        };
        let (Some(session_id), Some(first)) = (session_id, transcript.messages.first()) else {
            self.lost_saved_message();
            return;
        };
        let asking = (session_id, first.id.clone());
        if transcript.earlier == 0 || (earlier.asked.as_ref() == Some(&asking) && !earlier.retry) {
            self.lost_saved_message();
            return;
        }
        let request = ClientRequest::LoadTranscript {
            session_id: asking.0.clone(),
            before: asking.1.clone(),
            max_bytes: None,
        };
        match self.client.request_later(request).await {
            Ok(reply) => {
                earlier.reply = Some(reply);
                earlier.retry = false;
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not ask for earlier messages");
                earlier.failed();
            }
        }
        earlier.asked = Some(asking);
        if earlier.reply.is_none() {
            self.lost_saved_message();
        }
    }

    /// The reply of the request for earlier messages came. A page goes
    /// through the reducer like any event. A refusal, or a link that closed
    /// first, leaves the transcript as it is and the same request may go
    /// again after [`RETRY_AFTER`]: it is not a line in the transcript.
    pub(super) async fn earlier_answered(
        &mut self,
        answer: std::result::Result<Vec<ServerEvent>, tokio::sync::oneshot::error::RecvError>,
    ) -> Result<()> {
        self.lua_ui.earlier.reply = None;
        let events = match answer {
            Ok(events) => events,
            Err(_) => {
                tracing::warn!("the link closed before the daemon sent earlier messages");
                self.lua_ui.earlier.failed();
                self.lost_saved_message();
                return Ok(());
            }
        };
        for event in events {
            match event {
                // What was asked stays asked: a page the reducer took moved
                // the first message, which asks anew; one it dropped as stale
                // would only come again.
                ServerEvent::TranscriptPage { .. } => {
                    let before = self.snapshot.transcript.earlier;
                    self.handle_server_event(event).await?;
                    if self.snapshot.transcript.earlier < before {
                        self.seek_saved_message();
                    } else {
                        self.lost_saved_message();
                    }
                }
                ServerEvent::Error { .. } => {
                    tracing::warn!("the daemon refused to send earlier messages");
                    self.lua_ui.earlier.failed();
                    self.lost_saved_message();
                }
                other => tracing::debug!(
                    event = other.kind_name(),
                    "unexpected answer to LoadTranscript"
                ),
            }
        }
        Ok(())
    }
}
