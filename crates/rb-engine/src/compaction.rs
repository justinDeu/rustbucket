//! `/compact`: summarize a session's older messages on request.

use crate::{Engine, TurnContext};
use anyhow::Result;
use rb_agent::context::compact::{self, CompactionContext, CompactionOutcome, CompactionSettings};
use rb_agent::context::{CompactingPolicy, ContextPolicy};
use rb_agent::session::SessionRecord;
use rb_agent::turn::EventSink;
use rb_ipc::{CompactionTrigger, ServerEvent};
use rb_providers::ProviderMessage;
use rb_providers::models::merge::ModelCatalog;
use rb_schema::transcript::TranscriptMessage;
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

impl Engine {
    /// Compact `session_id` now, steered by the user's `instructions`. The
    /// caller holds the session's turn slot, so no turn runs meanwhile, and
    /// `cancel` stops the summary request.
    ///
    /// The outcome reaches the client as events: `CompactionStarted` and
    /// `CompactionFinished` or `CompactionFailed`, or a note when there is
    /// nothing to compact. Errors only when the session cannot be resolved
    /// or saved.
    pub async fn compact_session(
        self: Arc<Self>,
        session_id: &str,
        instructions: Option<String>,
        sink: UnboundedSender<ServerEvent>,
        cancel: CancellationToken,
    ) -> Result<()> {
        let TurnContext {
            session,
            backend,
            provider,
            log,
            model,
            provider_name,
            cwd,
            system_prompt,
            output_limit,
            compaction,
            pricing,
            hooks,
            ..
        } = self.resolve_turn_context(session_id).await?;
        // A backend that owns its context compacts it itself. The summarizer
        // below calls the provider on its own, around the backend.
        if !backend.caps().compaction {
            let _ = sink.send(ServerEvent::MessageAdded {
                message: TranscriptMessage::system_text(
                    "This session's backend manages its own context, so there is nothing for \
                     /compact to do.",
                ),
            });
            return Ok(());
        }
        let mut session = session.lock().await;
        let event_sink = EventSink::from(sink.clone()).with_hooks(hooks);
        let ctx = CompactionContext {
            provider: provider.as_ref(),
            store: log.as_ref(),
            sink: &event_sink,
            cancel: Some(&cancel),
            session_provider: &provider_name,
            session_model: &model,
            config_dir: system_prompt.config_dir(),
            project_files: system_prompt.reads_project_files(),
            cwd: &cwd,
            reserve: output_limit.resolve(None),
            prompt: Some(&system_prompt),
            pricing: &pricing,
        };
        let outcome = compact::compact(
            &ctx,
            &compaction,
            &mut session,
            CompactionTrigger::Manual,
            instructions.as_deref(),
        )
        .await?;
        // A note for the attached clients, not part of the session.
        let note = match outcome {
            CompactionOutcome::NothingToCompact => Some(
                "Nothing to compact yet: the conversation is short enough to keep as it is."
                    .to_string(),
            ),
            CompactionOutcome::Skipped(reason) => {
                Some(format!("Compaction skipped by a hook: {reason}"))
            }
            _ => None,
        };
        if let Some(text) = note {
            let _ = sink.send(ServerEvent::MessageAdded {
                message: TranscriptMessage::system_text(text),
            });
        }
        Ok(())
    }
}

impl Engine {
    /// Compaction settings for sessions on `provider`/`model`: the config's
    /// `compaction` object plus the model facts the threshold and the summary
    /// request need.
    pub(crate) async fn compaction_settings(
        &self,
        session_id: &str,
        provider: &str,
        model: &str,
    ) -> CompactionSettings {
        let mut config = self.settings.read(|s| s.compaction.clone()).await;
        if let Some(runtime) = self.get_runtime(session_id).await {
            config = runtime.host.configured_compaction(config);
        }
        let mut settings = config.settings();
        let summary_model = settings
            .summary_model
            .as_deref()
            .unwrap_or(model)
            .to_string();
        set_windows(&self.model_catalog(), provider, model, &mut settings);
        settings.summary_output_limit = self.output_limit(provider, &summary_model).await;
        settings
    }
}

/// Give `settings` the context windows the catalog has now for `model` and
/// its summary model.
fn set_windows(
    catalog: &ModelCatalog,
    provider: &str,
    model: &str,
    settings: &mut CompactionSettings,
) {
    let summary_model = settings.summary_model.as_deref().unwrap_or(model);
    settings.summary_context_window = catalog.context_window(provider, summary_model);
    settings.context_window = catalog.context_window(provider, model);
}

/// A turn's compaction, on the context windows the catalog has at each
/// check rather than those it had when the turn started. A served window can
/// land while a turn runs: a session opens before its provider's model list
/// comes back, and on a first start no served windows are kept on disk.
pub(crate) struct TurnCompaction {
    pub settings: CompactionSettings,
    pub catalog: Arc<ModelCatalog>,
    pub provider: String,
    pub model: String,
}

impl TurnCompaction {
    fn now(&self) -> CompactingPolicy {
        let mut settings = self.settings.clone();
        set_windows(&self.catalog, &self.provider, &self.model, &mut settings);
        CompactingPolicy { settings }
    }
}

#[async_trait::async_trait]
impl ContextPolicy for TurnCompaction {
    fn request_messages(&self, transcript: &[TranscriptMessage]) -> Vec<ProviderMessage> {
        compact::provider_messages(transcript)
    }

    fn should_compact(&self, session: &SessionRecord, reserve: Option<u32>) -> bool {
        self.now().should_compact(session, reserve)
    }

    fn compacts_on_overflow(&self) -> bool {
        self.settings.auto
    }

    fn context_window(&self) -> Option<u32> {
        self.catalog.context_window(&self.provider, &self.model)
    }

    async fn compact(
        &self,
        ctx: &CompactionContext<'_>,
        session: &mut SessionRecord,
        trigger: CompactionTrigger,
        focus: Option<&str>,
    ) -> Result<CompactionOutcome> {
        self.now().compact(ctx, session, trigger, focus).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{build_engine, fake_config};
    use crate::tests::install_test_runtime;
    use rb_agent::session::SessionRecord;
    use rb_providers::testing::{ScriptedProvider, stop, text};
    use rb_schema::transcript::{ContentBlock, Role};
    use tokio::sync::Mutex;

    async fn app_with_session(messages: Vec<TranscriptMessage>) -> (Arc<Engine>, String) {
        let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
        let mut session = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
        session.messages = messages;
        let session_id = session.id.clone();
        app.sessions
            .insert_record(session_id.clone(), Arc::new(Mutex::new(session)))
            .await;
        install_test_runtime(&app, &session_id).await;
        (app, session_id)
    }

    async fn run(
        app: &Arc<Engine>,
        session_id: &str,
        instructions: Option<&str>,
    ) -> Vec<ServerEvent> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.clone()
            .compact_session(
                session_id,
                instructions.map(str::to_string),
                tx,
                CancellationToken::new(),
            )
            .await
            .expect("compact_session");
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    /// A served window that lands while a turn runs applies to the turn's
    /// next compaction check. The setup here is made before the window is
    /// known, the way a turn sent right after a first start's open is.
    ///
    /// Regression: the turn kept the window it started with, so with no
    /// served windows kept on disk the first turn compacted by the registry's
    /// window to its end, however long it ran.
    #[tokio::test]
    async fn a_served_window_that_lands_mid_turn_applies_to_its_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let app = Arc::new(
            build_engine(crate::testing::fake_config_in(dir.path(), &["anthropic"]))
                .expect("build_engine"),
        );
        let session = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
        let session_id = session.id.clone();
        app.sessions
            .insert_record(session_id.clone(), Arc::new(Mutex::new(session)))
            .await;
        install_test_runtime(&app, &session_id).await;
        let context = app.resolve_turn_context(&session_id).await.unwrap();
        let setup = app.lead_turn_setup(&context, &session_id, CancellationToken::new());
        let registry = setup.context.context_window().expect("a registry window");
        // Half the registry's window: short of its threshold, past that of a
        // window a quarter its size.
        let mut half_full = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
        half_full.last_context_tokens = registry / 2;
        assert!(!setup.context.should_compact(&half_full, None));

        let served = registry / 4;
        app.model_catalog().set_served_windows(
            &context.provider_name,
            [(context.model.clone(), served)].into(),
        );

        assert_eq!(setup.context.context_window(), Some(served));
        assert!(setup.context.should_compact(&half_full, None));
    }

    /// A window the user clamps in `init.lua` is the window of the
    /// compaction threshold: the threshold is a fraction of the window less
    /// the output reserve, so a clamp below what the registry or the provider
    /// serves makes a session compact sooner.
    #[tokio::test]
    async fn a_window_clamped_in_init_lua_sets_the_compaction_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::testing::fake_config_in(dir.path(), &[]);
        std::fs::write(
            config.paths.config_dir.join("init.lua"),
            "rb.providers.register('anthropic', { models = { \
               ['claude-sonnet-4-5'] = { context_window = 100000 } } })",
        )
        .unwrap();
        let app = Arc::new(build_engine(config).expect("build_engine"));
        let session = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
        let session_id = session.id.clone();
        app.sessions
            .insert_record(session_id.clone(), Arc::new(Mutex::new(session)))
            .await;
        install_test_runtime(&app, &session_id).await;
        let catalog = app.model_catalog();
        let registry = catalog
            .registry_context_window("anthropic", "claude-sonnet-4-5")
            .expect("a registry window");
        assert!(
            registry > 100_000,
            "the clamp is below the registry's {registry}"
        );
        // A served window larger than the clamp does not lift it.
        catalog.set_served_windows(
            "anthropic",
            [("claude-sonnet-4-5".to_string(), registry)].into(),
        );

        let context = app.resolve_turn_context(&session_id).await.unwrap();
        let setup = app.lead_turn_setup(&context, &session_id, CancellationToken::new());
        assert_eq!(setup.context.context_window(), Some(100_000));

        let settings = app
            .compaction_settings(&session_id, "anthropic", "claude-sonnet-4-5")
            .await;
        let usable = settings.usable_window(None).expect("a window");
        assert!(usable < 100_000, "the output reserve comes off the window");
        let limit = (f64::from(settings.threshold) * f64::from(usable)) as u32;
        let mut record = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
        record.last_context_tokens = limit - 1_000;
        assert!(!setup.context.should_compact(&record, None));
        record.last_context_tokens = limit + 1_000;
        assert!(setup.context.should_compact(&record, None));
        // The same context is nowhere near the threshold of the registry's
        // window.
        assert!(
            f64::from(record.last_context_tokens)
                < f64::from(settings.threshold) * f64::from(registry) / 2.0
        );
    }

    #[tokio::test]
    async fn compact_session_summarizes_through_the_active_provider() {
        let mut messages = Vec::new();
        for turn in 0..4 {
            messages.push(TranscriptMessage::user_text(format!("question {turn}")));
            messages.push(TranscriptMessage::assistant_text(format!("answer {turn}")));
        }
        let (app, session_id) = app_with_session(messages).await;
        let provider = ScriptedProvider::streams(vec![vec![text("the summary"), stop(None)]]);
        app.providers.set_default_provider(provider.clone()).await;

        let events = run(&app, &session_id, Some("focus on answers")).await;

        assert_eq!(provider.calls(), 1);
        let request = &provider.requests()[0];
        let ContentBlock::Text { text: input } = &request.messages[0].content[0] else {
            panic!("expected text input");
        };
        assert!(input.contains("focus on answers"), "{input}");
        assert!(events.iter().any(|e| matches!(
            e,
            ServerEvent::CompactionFinished {
                trigger: CompactionTrigger::Manual,
                ..
            }
        )));
        let session = app.get_session(&session_id).await.unwrap();
        let session = session.lock().await;
        let last = session.messages.last().unwrap();
        assert!(matches!(last.role, Role::System));
        assert!(
            matches!(&last.content[0], ContentBlock::Compaction { summary, .. } if summary == "the summary")
        );
        // Saved, so a reload sees the boundary.
        let saved = app.store().load(&session_id).await.expect("saved");
        assert_eq!(saved.messages.len(), session.messages.len());
    }

    #[tokio::test]
    async fn compact_session_says_so_when_there_is_nothing_to_compact() {
        let (app, session_id) = app_with_session(vec![TranscriptMessage::user_text("hi")]).await;
        let provider = ScriptedProvider::streams(vec![vec![text("unused"), stop(None)]]);
        app.providers.set_default_provider(provider.clone()).await;

        let events = run(&app, &session_id, None).await;

        assert_eq!(provider.calls(), 0);
        assert!(events.iter().any(|e| matches!(
            e,
            ServerEvent::MessageAdded { message } if matches!(
                &message.content[0],
                ContentBlock::Text { text } if text.starts_with("Nothing to compact yet")
            )
        )));
    }
}
