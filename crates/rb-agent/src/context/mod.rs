//! What the loop puts in front of the model from a long conversation.
//! Today that is compaction: the older part summarized, the rest kept.

pub mod compact;

use crate::session::SessionRecord;
use anyhow::Result;
use compact::{CompactionContext, CompactionOutcome, CompactionSettings};
use rb_providers::ProviderMessage;
use rb_schema::transcript::{CompactionTrigger, Role, TranscriptMessage};

/// The transform between the stored transcript and the request messages,
/// and when the loop compacts. The loop keeps its own guards around it: one
/// compaction per request, and no automatic compaction for the rest of a
/// turn once one failed.
#[async_trait::async_trait]
pub trait ContextPolicy: Send + Sync {
    /// The history a provider request carries.
    fn request_messages(&self, transcript: &[TranscriptMessage]) -> Vec<ProviderMessage>;
    /// Whether the next request should be preceded by a compaction.
    /// `reserve` is the output reserved for the reply.
    fn should_compact(&self, session: &SessionRecord, reserve: Option<u32>) -> bool;
    /// Whether a request the provider refused as too long is compacted and
    /// sent once more.
    fn compacts_on_overflow(&self) -> bool;
    /// The model's context window, when the policy knows it.
    fn context_window(&self) -> Option<u32> {
        None
    }
    /// Summarize the older part of `session` and record the boundary.
    async fn compact(
        &self,
        ctx: &CompactionContext<'_>,
        session: &mut SessionRecord,
        trigger: CompactionTrigger,
        focus: Option<&str>,
    ) -> Result<CompactionOutcome>;
}

/// Compaction as the engine runs it for every session. The request starts
/// from the latest compaction boundary even when automatic compaction is
/// off, since a manual `/compact` leaves one. With `auto` off it never
/// compacts on its own.
pub struct CompactingPolicy {
    pub settings: CompactionSettings,
}

#[async_trait::async_trait]
impl ContextPolicy for CompactingPolicy {
    fn request_messages(&self, transcript: &[TranscriptMessage]) -> Vec<ProviderMessage> {
        compact::provider_messages(transcript)
    }

    fn should_compact(&self, session: &SessionRecord, reserve: Option<u32>) -> bool {
        self.settings.should_compact(session, reserve)
    }

    fn compacts_on_overflow(&self) -> bool {
        self.settings.auto
    }

    fn context_window(&self) -> Option<u32> {
        self.settings.context_window
    }

    async fn compact(
        &self,
        ctx: &CompactionContext<'_>,
        session: &mut SessionRecord,
        trigger: CompactionTrigger,
        focus: Option<&str>,
    ) -> Result<CompactionOutcome> {
        compact::compact(ctx, &self.settings, session, trigger, focus).await
    }
}

/// No compaction: every message but the display-only ones goes to the
/// model as stored. For a library host whose sessions never compact.
pub struct PassThrough;

#[async_trait::async_trait]
impl ContextPolicy for PassThrough {
    fn request_messages(&self, transcript: &[TranscriptMessage]) -> Vec<ProviderMessage> {
        transcript
            .iter()
            .filter(|message| !matches!(message.role, Role::System))
            .map(|message| ProviderMessage {
                role: message.role,
                content: message.content.clone(),
            })
            .collect()
    }

    fn should_compact(&self, _session: &SessionRecord, _reserve: Option<u32>) -> bool {
        false
    }

    fn compacts_on_overflow(&self) -> bool {
        false
    }

    async fn compact(
        &self,
        _ctx: &CompactionContext<'_>,
        _session: &mut SessionRecord,
        _trigger: CompactionTrigger,
        _focus: Option<&str>,
    ) -> Result<CompactionOutcome> {
        Ok(CompactionOutcome::NothingToCompact)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::transcript::ContentBlock;

    #[test]
    fn pass_through_sends_every_message_but_display_ones_and_never_compacts() {
        let transcript = vec![
            TranscriptMessage::user_text("hello"),
            TranscriptMessage::system_text("a note for the user"),
            TranscriptMessage::assistant_text("hi"),
        ];
        let messages = PassThrough.request_messages(&transcript);
        let roles: Vec<Role> = messages.iter().map(|m| m.role).collect();
        assert_eq!(roles, vec![Role::User, Role::Assistant]);
        assert!(matches!(
            &messages[1].content[..],
            [ContentBlock::Text { text }] if text == "hi"
        ));

        let mut session = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
        session.messages = transcript;
        assert!(!PassThrough.should_compact(&session, None));
        assert!(!PassThrough.compacts_on_overflow());
    }

    #[test]
    fn compacting_policy_with_auto_off_never_compacts_on_its_own() {
        let policy = CompactingPolicy {
            settings: CompactionSettings {
                auto: false,
                threshold: 0.0,
                context_window: Some(1000),
                ..CompactionSettings::default()
            },
        };
        let mut session = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
        session.messages = vec![TranscriptMessage::user_text("hello")];
        assert!(!policy.should_compact(&session, None));
        assert!(!policy.compacts_on_overflow());
    }
}
