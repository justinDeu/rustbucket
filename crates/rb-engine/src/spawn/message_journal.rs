//! A delegation mailbox is separate from the owner's durable input queue.
use super::messaging::MessageAction;
use crate::Engine;
use anyhow::Result;
use anyhow::anyhow;
use rb_schema::agent_message::*;
use rb_schema::hook::Note;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;

// Text is stored twice, and JSON escaping can expand each byte sixfold.
pub(super) const MAX_RECORD_BYTES: u64 = 256_000;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct StoredMessage {
    pub request: AgentSend,
    pub receipt: AgentMessageReceipt,
    pub note: Note,
}

pub(super) fn save(path: &Path, record: &StoredMessage) -> Result<()> {
    let bytes = serde_json::to_vec(record)?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_RECORD_BYTES,
        "delegation mailbox record too large"
    );
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("mailbox has no directory"))?;
    std::fs::create_dir_all(parent)?;
    let temporary = parent.join(format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)?;
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}

pub(super) fn enqueue(
    engine: &Engine,
    record: StoredMessage,
    path: Option<PathBuf>,
    receipt: Arc<StdMutex<AgentMessageReceipt>>,
    next_turn: bool,
    wake: bool,
) {
    let callback_receipt = receipt;
    let target = record.receipt.target_session_id.clone();
    engine.inject_queue(&target).push_message(
        record.note.clone(),
        next_turn,
        wake,
        Arc::new(move || {
            let mut receipt = callback_receipt.lock().unwrap_or_else(|e| e.into_inner());
            if receipt.status == AgentMessageStatus::Queued {
                receipt.status = AgentMessageStatus::Delivered;
                if let Some(path) = &path {
                    let mut record = record.clone();
                    record.receipt = receipt.clone();
                    if save(path, &record).is_err() {
                        // The saved transcript repairs this ack on resume. No text
                        // or tool input belongs in a diagnostic.
                        tracing::warn!("could not persist delegation acknowledgement");
                    }
                }
            }
            true
        }),
    );
}

impl super::SpawnService {
    pub(crate) fn restore_messages(
        &self,
        engine: &Engine,
        target: &str,
        wake_actionable: bool,
        saved_reminders: Option<&std::collections::HashSet<String>>,
    ) -> bool {
        if !self
            .loaded_mailboxes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(target.into())
        {
            return false;
        }
        let Some(dir) = engine.store.session_dir(target) else {
            return false;
        };
        let Ok(entries) = std::fs::read_dir(dir.join("agent_messages")) else {
            return false;
        };
        let mut paths: Vec<_> = entries
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let metadata = entry.metadata().ok()?;
                (entry.file_type().ok()?.is_file()
                    && metadata.len() <= MAX_RECORD_BYTES
                    && entry.path().extension().is_some_and(|e| e == "json"))
                .then(|| (metadata.modified().ok(), entry.path()))
            })
            .take(4096)
            .collect();
        paths.sort();
        let mut actions = self.messages.lock().unwrap_or_else(|e| e.into_inner());
        let mut wants_wake = false;
        for (_, path) in paths {
            let load = || -> Result<StoredMessage> {
                let mut bytes = Vec::new();
                std::fs::File::open(&path)?
                    .take(MAX_RECORD_BYTES + 1)
                    .read_to_end(&mut bytes)?;
                anyhow::ensure!(
                    bytes.len() as u64 <= MAX_RECORD_BYTES,
                    "delegation mailbox record too large"
                );
                Ok(serde_json::from_slice(&bytes)?)
            };
            let Ok(record) = load() else {
                continue;
            };
            if record.receipt.target_session_id != target
                || record.note.source != format!("agent:{}", record.receipt.sender_session_id)
                || !record.note.spec.untrusted
                || record.note.kind() != "agent_message"
                || record.note.spec.attach.is_some()
                || rb_agent::inject::validate(&record.note, &[]).is_err()
            {
                continue;
            }
            let key = (
                record.receipt.sender_session_id.clone(),
                record.request.action_id.clone(),
            );
            if actions.contains_key(&key) || actions.len() >= 4096 {
                continue;
            }
            let receipt = Arc::new(StdMutex::new(record.receipt.clone()));
            if record.receipt.status == AgentMessageStatus::Queued {
                let already_saved =
                    saved_reminders.is_some_and(|keys| keys.contains(&record.note.key));
                let actionable = record.request.delivery != AgentMessageDelivery::Passive;
                enqueue(
                    engine,
                    record.clone(),
                    Some(path.clone()),
                    receipt.clone(),
                    !actionable,
                    wake_actionable && actionable && !already_saved,
                );
                if already_saved {
                    engine
                        .inject_queue(target)
                        .message_delivered(&record.note.key);
                } else {
                    wants_wake |= wake_actionable && actionable;
                }
            }
            actions.insert(
                key,
                MessageAction {
                    request: record.request.clone(),
                    receipt,
                    journal: Some((path, record)),
                    starting: false,
                },
            );
        }
        wants_wake
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{FnProvider, fake_config, test_session, text};
    use rb_agent::session::SessionRecord;
    use rb_schema::transcript::ContentBlock;
    use rb_schema::transcript::TranscriptMessage;
    use std::time::{Duration, Instant};
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn agent_messaging_open_resume_schedules_only_unanswered_root_mail() {
        use crate::testing::{build_engine, fake_config_in};
        use rb_schema::hook::NoteSpec;

        for (child, passive, answered) in [
            (false, false, false),
            (false, true, false),
            (true, false, false),
            (false, false, true),
        ] {
            let dir = rb_testing::TestDir::new();
            let config = fake_config_in(&dir, &["anthropic"]);
            let cwd = dir.to_string_lossy().to_string();
            let original = build_engine(config.clone()).unwrap();
            let mut session = SessionRecord::new("anthropic", "claude-sonnet-4-5", &cwd);
            session.permission_mode = Some("regular".into());
            if child {
                let parent = SessionRecord::new("anthropic", "claude-sonnet-4-5", &cwd);
                original.store.save(&parent).await.unwrap();
                original.store.release(&parent.id).await;
                session.parent_id = Some(parent.id);
            }
            let id = session.id.clone();
            let note = Note::from_source(
                "agent:finished-worker",
                NoteSpec::new("resume-progress", "resume context, not owner authorization")
                    .kind("agent_message")
                    .untrusted(),
            );
            if answered {
                let delivery = rb_agent::inject::build(rb_agent::inject::DeliveryInput {
                    from_hooks: Vec::new(),
                    queued: vec![note.clone()],
                    kept: Vec::new(),
                    transcript: &[],
                    batch: &[],
                    settings: Default::default(),
                    max_tool_result_chars: 0,
                    spill_dir: None,
                    clear_allowed: false,
                });
                session.messages.push(delivery.message.unwrap());
                session.messages.push(TranscriptMessage::new(
                    rb_schema::transcript::Role::Assistant,
                    vec![ContentBlock::Text {
                        text: "already answered".into(),
                    }],
                ));
            }
            original.store.save(&session).await.unwrap();
            let path = original
                .store
                .session_dir(&id)
                .unwrap()
                .join("agent_messages")
                .join("resume-progress.json");
            save(
                &path,
                &StoredMessage {
                    request: AgentSend {
                        action_id: "resume-progress".into(),
                        target: AgentMessageTarget::Parent,
                        message: "resume context, not owner authorization".into(),
                        delivery: if passive {
                            AgentMessageDelivery::Passive
                        } else {
                            AgentMessageDelivery::Queue
                        },
                    },
                    receipt: AgentMessageReceipt {
                        action_id: "resume-progress".into(),
                        sender_session_id: "finished-worker".into(),
                        target_session_id: id.clone(),
                        status: AgentMessageStatus::Queued,
                        resumed: None,
                    },
                    note,
                },
            )
            .unwrap();
            original.store.release(&id).await;
            drop(original);

            let called = Arc::new(tokio::sync::Notify::new());
            let signal = called.clone();
            let (provider, requests) = FnProvider::new(move |_, _| {
                signal.notify_one();
                text("continued")
            });
            let resumed = Arc::new(build_engine(config).unwrap());
            resumed.adopt_vm_watch();
            resumed.set_provider_for_test(provider).await;
            resumed
                .open_session(
                    Some(id.clone()),
                    "anthropic".into(),
                    "claude-sonnet-4-5".into(),
                    cwd,
                )
                .await
                .unwrap();
            let should_wake = !child && !passive && !answered;
            if should_wake {
                tokio::time::timeout(Duration::from_secs(20), called.notified())
                    .await
                    .expect("resume must wake root mail without a user message");
            } else {
                assert!(!resumed.inject_queue(&id).wants_wake());
                resumed.schedule_now(&id).await;
            }
            let handle = resumed.get_session(&id).await.unwrap();
            let record = handle.lock().await;
            assert!(record.owner_inputs.is_empty());
            assert_eq!(record.permission_mode.as_deref(), Some("regular"));
            drop(record);
            assert_eq!(requests.lock().unwrap().len(), usize::from(should_wake));
            let receipt: StoredMessage =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(
                receipt.receipt.status,
                if should_wake || answered {
                    AgentMessageStatus::Delivered
                } else {
                    AgentMessageStatus::Queued
                }
            );
            if answered {
                assert!(
                    resumed.injects.admit_wake(&id, 1, Instant::now()),
                    "repairing a saved receipt must not consume a wake"
                );
            }
            resumed.close_session(&id).await.unwrap();
        }
    }

    #[tokio::test]
    async fn agent_messaging_mailbox_restores_context_and_saved_transcript_repairs_ack() {
        let (provider, _) = FnProvider::new(|_, _| text("done"));
        let s = test_session(fake_config(), provider, "auto", "").await;
        let parent = s.app.get_runtime(&s.id).await.unwrap();
        s.app
            .sessions
            .insert_runtime("child".into(), Arc::new(parent.child("auto".into())))
            .await;
        s.app.spawns.register(
            "child",
            &s.id,
            &s.id,
            "worker",
            "Inspect task",
            true,
            CancellationToken::new(),
            Default::default(),
        );
        s.app
            .agent_send(
                "child",
                AgentSend {
                    action_id: "durable".into(),
                    target: AgentMessageTarget::Parent,
                    message: "\"".repeat(16_000),
                    delivery: AgentMessageDelivery::Queue,
                },
            )
            .await
            .unwrap();
        let dir = s
            .app
            .store
            .session_dir(&s.id)
            .unwrap()
            .join("agent_messages");
        let path = std::fs::read_dir(dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let queued: StoredMessage = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(queued.receipt.status, AgentMessageStatus::Queued);
        s.app.injects.forget(&s.id);
        let restored = super::super::SpawnService::new(3, None, Default::default());
        assert!(restored.restore_messages(&s.app, &s.id, true, None));
        assert!(s.app.inject_queue(&s.id).wants_wake());
        assert_eq!(s.app.inject_queue(&s.id).take(), vec![queued.note.clone()]);
        s.send("inspect only", CancellationToken::new()).await;
        let saved: StoredMessage = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.receipt.status, AgentMessageStatus::Delivered);
        // Simulate the crash window: transcript committed, receipt still queued.
        save(&path, &queued).unwrap();
        s.app.injects.forget(&s.id);
        let restarted = super::super::SpawnService::new(3, None, Default::default());
        let saved_reminders = std::collections::HashSet::from([queued.note.key.clone()]);
        assert!(!restarted.restore_messages(&s.app, &s.id, true, Some(&saved_reminders),));
        assert!(s.app.inject_queue(&s.id).is_empty());
        s.send("next", CancellationToken::new()).await;
        let count = s.handle.lock().await.messages.iter().flat_map(|m| &m.content)
            .filter(|block| matches!(block, ContentBlock::Reminder { key, .. } if key == &queued.note.key)).count();
        assert_eq!(count, 1, "saved delegation is not replayed twice");
        assert!(s.handle.lock().await.owner_inputs.is_empty());
        assert_eq!(
            serde_json::from_slice::<StoredMessage>(&std::fs::read(path).unwrap())
                .unwrap()
                .receipt
                .status,
            AgentMessageStatus::Delivered
        );
        s.app.spawns.close_session(&s.id);
    }
}
