//! The delivery point of the injection seam: once per provider request,
//! after the transcript has its pending tail and before the request is
//! built, the turn collects the notes for the model, runs them through
//! [`crate::inject::build`], and stores the note message that comes back.
//!
//! It also decides how the note messages of a model render
//! ([`NoteRender`]): from the model's capabilities the first time a note
//! goes to it, and kept with the session after that.

use super::{EventSink, RunTurnOptions, TurnSetup};
use crate::hooks::notify_added;
use crate::inject::{self, DeliveryInput};
use crate::session::{SessionLog, SessionRecord};
use crate::tool_facts::{CallSite, tool_call_ctx};
use anyhow::Result;
use rb_providers::{ModelCaps, NoteRender};
use rb_schema::event::TurnEvent;
use rb_schema::hook::{HookEvent, InjectCtx, InjectReason, Note, ToolOutcomeInfo};
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};
use std::path::Path;

/// How the note messages of `model` render in this session: as the session
/// recorded it, or what the model's capabilities say. A model nobody knows
/// is tried with system messages; the first refusal switches it to text.
pub(super) fn note_render(
    session: &SessionRecord,
    model: &str,
    caps: Option<ModelCaps>,
) -> NoteRender {
    if let Some(render) = session.note_render.get(model) {
        return *render;
    }
    match caps {
        Some(caps) if !caps.system_messages => NoteRender::Text,
        _ => NoteRender::System,
    }
}

/// Whether a provider error says the model takes no system messages in the
/// conversation (Anthropic: `role 'system' is not supported on this model`).
pub(super) fn system_role_refused(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}").to_lowercase();
    text.contains("role 'system' is not supported")
        || text.contains("role \"system\" is not supported")
        || text.contains("system role is not supported")
}

/// The tool calls of the batch that just ran: the calls of the newest
/// assistant message, when results follow it.
fn last_batch(
    setup: &TurnSetup,
    session_id: &str,
    turn_id: &str,
    transcript: &[TranscriptMessage],
) -> Vec<ToolOutcomeInfo> {
    let Some(at) = transcript
        .iter()
        .rposition(|message| message.role == Role::Assistant)
    else {
        return Vec::new();
    };
    let results: Vec<(&str, bool)> = transcript[at + 1..]
        .iter()
        .filter(|message| message.role == Role::Tool)
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                is_error,
                ..
            } => Some((tool_use_id.as_str(), *is_error)),
            _ => None,
        })
        .collect();
    let mode = setup.current_mode();
    let site = CallSite {
        session_id,
        turn_id,
        mode: mode.into(),
        cwd: &setup.cwd,
        agent: setup.active_agent.as_ref().map(|agent| agent.name.as_str()),
    };
    transcript[at]
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse {
                id, name, input, ..
            } => {
                let (_, is_error) = results.iter().find(|(rid, _)| rid == id)?;
                let paths = setup
                    .tools
                    .get(name)
                    .map(|tool| {
                        tool_call_ctx(&site, tool.descriptor(), name, id, input)
                            .resources
                            .into_iter()
                            .map(|resource| resource.path)
                            .collect()
                    })
                    .unwrap_or_default();
                Some(ToolOutcomeInfo {
                    tool_use_id: id.clone(),
                    name: name.clone(),
                    is_error: *is_error,
                    paths,
                })
            }
            _ => None,
        })
        .collect()
}

/// How many user turns the session has had, this one included.
fn user_turns(transcript: &[TranscriptMessage]) -> u32 {
    let turns = transcript
        .iter()
        .filter(|message| crate::session::rewind::is_user_turn(message))
        .count();
    u32::try_from(turns).unwrap_or(u32::MAX)
}

/// Everything one delivery needs besides the session.
pub(super) struct DeliveryPoint<'a> {
    pub setup: &'a TurnSetup,
    pub options: &'a RunTurnOptions,
    pub store: &'a dyn SessionLog,
    pub sink: &'a EventSink,
    pub spill_dir: &'a Path,
    /// The local date, read once per turn.
    pub date: &'a str,
}

impl DeliveryPoint<'_> {
    /// Store the messages the user sent to join this turn, as the user's own
    /// words right after the pending tail, and announce each. The notes of
    /// the same request come after them (`deliver`), as they do after the
    /// first message of a turn. Returns whether a message was added.
    ///
    /// The queue forgets a message only once the saved transcript holds it,
    /// so a failed save loses nothing, and a message already in the
    /// transcript (a daemon restarted between the save and the forgetting)
    /// is not stored twice.
    pub(super) async fn deliver_steers(&self, session: &mut SessionRecord) -> Result<bool> {
        let Some(queue) = &self.options.inject.steer else {
            return Ok(false);
        };
        if let Some(added) = queue.commit_context(session, self.store).await? {
            for message in &added {
                self.sink.send(TurnEvent::MessageAdded {
                    message: message.clone(),
                });
                notify_added(self.setup.hooks.as_ref(), session, message).await;
            }
            return Ok(!added.is_empty());
        }
        let pending = queue.pending();
        if pending.is_empty() {
            return Ok(false);
        }
        let mut ids = Vec::with_capacity(pending.len());
        let mut added = Vec::new();
        for steer in pending {
            ids.push(steer.message_id.clone());
            if session.messages.iter().any(|m| m.id == steer.message_id) {
                continue;
            }
            if let Some(text) = &steer.owner_text {
                session.owner_inputs.push(rb_schema::session::OwnerInput {
                    message_id: steer.message_id.clone(),
                    text: text.clone(),
                });
            }
            let message = steer.into_transcript();
            session.messages.push(message.clone());
            added.push(message);
        }
        if !added.is_empty() {
            session.touch();
            self.store.save(session).await?;
        }
        let hooks = self.setup.hooks.as_ref();
        for message in &added {
            self.sink.send(TurnEvent::MessageAdded {
                message: message.clone(),
            });
            notify_added(hooks, session, message).await;
        }
        queue.delivered(&ids);
        if let Some(authority) = self.setup.state.get::<crate::auto::AutoAuthority>() {
            authority.publish(session);
        }
        Ok(!added.is_empty())
    }

    /// Collect the notes for the request about to go out, store them as one
    /// note message after the transcript's tail and announce it. `opening`
    /// holds notes the turn itself brings (a wake, a continuation). Returns
    /// whether a note message was added.
    pub(super) async fn deliver(
        &self,
        session: &mut SessionRecord,
        reason: InjectReason,
        opening: Vec<Note>,
        steering_context: Option<Note>,
    ) -> Result<bool> {
        let setup = self.setup;
        let inject = &self.options.inject;
        let model = setup.model.model.as_str();
        let compacting = inject::compaction_pass_due(&session.messages);
        let reason = if compacting {
            InjectReason::Compact
        } else {
            reason
        };
        let turn_id = self.options.turn.turn_id.as_str();
        let last_batch = last_batch(setup, &session.id, turn_id, &session.messages);

        let hooks = setup.hooks.as_ref();
        let from_hooks = if hooks.wants(HookEvent::ContextInject) {
            let ctx = InjectCtx {
                session_id: session.id.clone(),
                turn_id: turn_id.to_string(),
                step: super::answers_this_turn(&session.messages),
                reason,
                agent: setup.active_agent.as_ref().map(|agent| agent.name.clone()),
                mode: setup.current_mode(),
                provider: inject.provider.clone(),
                model: model.to_string(),
                cwd: setup.cwd.to_string_lossy().into_owned(),
                date: self.date.to_string(),
                usage: session.usage_total.clone(),
                context_tokens: u64::from(session.last_context_tokens),
                context_window: setup.context.context_window().map(u64::from),
                last_batch: last_batch.clone(),
                turns_since_start: user_turns(&session.messages),
                roots: session.workspace_roots.clone(),
            };
            hooks.inject_notes(&ctx).await
        } else {
            Vec::new()
        };
        let mut queued = opening;
        if let Some(queue) = &inject.queue {
            queued.extend(queue.take());
        }
        let kept = if compacting {
            inject::kept_notes(&session.messages, inject.settings.max_call_chars)
        } else {
            Vec::new()
        };
        if from_hooks.is_empty()
            && queued.is_empty()
            && kept.is_empty()
            && steering_context.is_none()
        {
            return Ok(false);
        }

        let render = note_render(session, model, inject.caps);
        let after_user = session
            .messages
            .iter()
            .rev()
            .find(|message| message.role != Role::System)
            .is_some_and(|message| matches!(message.role, Role::User | Role::Tool));
        let clear_allowed = render == NoteRender::System
            && inject.caps.is_some_and(|caps| caps.system_clear_at)
            && after_user;
        let batch: Vec<String> = last_batch
            .into_iter()
            .map(|call| call.tool_use_id)
            .collect();
        let delivery = inject::build(DeliveryInput {
            from_hooks,
            queued,
            kept,
            transcript: &session.messages,
            batch: &batch,
            settings: inject.settings,
            max_tool_result_chars: self.options.max_tool_result_chars,
            spill_dir: Some(self.spill_dir),
            clear_allowed,
        });
        for reason in &delivery.dropped {
            tracing::warn!(session_id = %session.id, "{reason}");
        }
        // A steer is a one-turn hint, not part of the other notes' lifetime.
        // Build it separately so a kept hook note cannot promote it to Kept.
        let steering = steering_context.and_then(|note| {
            inject::build(DeliveryInput {
                from_hooks: Vec::new(),
                queued: vec![note],
                kept: Vec::new(),
                transcript: &session.messages,
                batch: &batch,
                settings: inject.settings,
                max_tool_result_chars: self.options.max_tool_result_chars,
                spill_dir: Some(self.spill_dir),
                // This standalone context expires even when the model has no
                // system clear_at support; text renderers omit spent notes.
                clear_allowed: true,
            })
            .message
        });
        let messages: Vec<_> = delivery.message.into_iter().chain(steering).collect();
        if messages.is_empty() {
            return Ok(false);
        }
        // The first note for a model settles how its notes render, for the
        // rest of the session.
        session
            .note_render
            .entry(model.to_string())
            .or_insert(render);
        for message in messages {
            session.messages.push(message.clone());
            session.touch();
            if let Err(error) = self.store.save_durable(session).await {
                // Live state is not evidence of storage after a failed save.
                session.messages.pop();
                return Err(error);
            }
            let message_index = session.messages.len() - 1;
            self.sink.send(TurnEvent::MessageAdded {
                message: message.clone(),
            });
            for block in &message.content {
                if let ContentBlock::Reminder {
                    source,
                    kind,
                    key,
                    text,
                    attach,
                    lifetime,
                    ..
                } = block
                {
                    if let Some(queue) = &inject.queue {
                        queue.message_delivered(key);
                    }
                    self.sink.send(TurnEvent::MessageInjected {
                        message_index,
                        key: key.clone(),
                        source: source.clone(),
                        note_kind: kind.clone(),
                        attach: attach.clone(),
                        lifetime: *lifetime,
                        bytes: text.len(),
                    });
                }
            }
            notify_added(hooks, session, &message).await;
        }
        Ok(true)
    }
}
