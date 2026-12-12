//! Opening a session: a new one, a resumed one, or a reopen of a live one.

use crate::bus::SessionBus;
use crate::providers::ProviderSlot;
use crate::session_ops::transcript::TranscriptTail;
use crate::workspace::add_startup_roots;
use crate::{Engine, Refusal, SessionRuntime};
use anyhow::{Result, anyhow};
use rb_agent::session::SessionRecord;
use rb_agent::session::transcript::{INTERRUPTED_TOOL_RESULT, answer_open_tool_calls};
use rb_ipc::ServerEvent;
use rb_schema::hook::{SessionSource, SessionStartCtx};
use rb_schema::session::SessionOrigin;
use rb_schema::status::{ContextStatus, StatusSnapshot};
use rb_schema::transcript::{ContentBlock, TranscriptMessage};
use rb_tools::permissions::registry::DANGEROUS_MODE;
use std::sync::Arc;
use tokio::sync::Mutex;

/// What a client's flags add to opening a session.
#[derive(Clone, Debug, Default)]
pub struct OpenOptions {
    /// Extra workspace directories, from `--add-dir`.
    pub add_dirs: Vec<String>,
    /// Plugin directories for this session alone, from `--plugin-dir`: each
    /// is one plugin of the session origin.
    pub plugin_dirs: Vec<String>,
    /// Trust the workspace's project code for this session without a record:
    /// a headless run's `--trust`.
    pub trust_workspace: bool,
    /// Grants for this session without a record: a headless run's
    /// `--grant`, each `<plugin>:<grant>[:<id>]`.
    pub grants: Vec<String>,
    /// The id a new session takes, when the client chose it.
    pub session_id: Option<String>,
    /// Explicit CLI selection components on a resumed session.
    pub override_provider: Option<String>,
    pub override_model: Option<String>,
    /// What kind of client opens the session: `session.opened` tells it to
    /// the daemon's plugins, and the session's turns carry it as their
    /// origin.
    pub origin: SessionOrigin,
    /// Give the session self-dev rights (`rustbucket --self-dev`). The host
    /// checked that the owner asked, from outside the daemon.
    pub self_dev: bool,
    /// Start the session in `dangerous` and unlock the launch-only modes for
    /// its life (`rustbucket --dangerous`).
    pub dangerous: bool,
    /// Unlock the launch-only modes without starting in one: for a host that
    /// sets the mode itself, such as the plugin test harness.
    pub unlocked: bool,
    /// A process the daemon started (its tool marker) opens the session:
    /// it gets no self-dev rights, not even a grant its record holds.
    pub from_daemon_process: bool,
}

impl Engine {
    pub async fn open_session(
        self: &Arc<Self>,
        resume: Option<String>,
        provider: String,
        model: String,
        cwd: String,
    ) -> Result<Vec<ServerEvent>> {
        self.open_session_with(resume, provider, model, cwd, OpenOptions::default())
            .await
    }

    /// [`Engine::open_session`] with what the client's flags add: workspace
    /// directories from `--add-dir`, which join the `add_dirs` config key's
    /// directories in the session's roots (a resumed session's included), and
    /// plugin directories from `--plugin-dir`. `session_id` is the id a new
    /// session takes, when the client chose one: a UUID no saved or open
    /// session has. It cannot come with `resume`.
    pub async fn open_session_with(
        self: &Arc<Self>,
        resume: Option<String>,
        provider: String,
        model: String,
        cwd: String,
        options: OpenOptions,
    ) -> Result<Vec<ServerEvent>> {
        // A session that is closing opens again from disk once it closed.
        if let Some(id) = &resume {
            self.wait_closed(id).await;
        }
        let _operation = self.admit_operation()?;
        let OpenOptions {
            add_dirs,
            plugin_dirs,
            trust_workspace,
            grants,
            session_id: new_id,
            override_provider,
            override_model,
            origin,
            self_dev,
            dangerous,
            unlocked,
            from_daemon_process,
        } = options;
        // The bindings of the session's Lua reach this engine through the
        // handle the watchdog keeps.
        self.adopt_vm_watch();
        let grants = grants
            .iter()
            .map(|spec| crate::plugins::GrantApproval::for_run(spec))
            .collect::<std::result::Result<Vec<_>, String>>()
            .map_err(|e| anyhow!(e))?;
        // The dangerous mode is the owner's to start and to unlock: a tool, a
        // hook or a job of the daemon never opens a session in it, and nothing has changed
        // yet when it is told so.
        if (dangerous || unlocked) && from_daemon_process {
            return Err(anyhow!(
                "the dangerous mode is the owner's to start, from a terminal or the TUI: this \
                 request comes from a process the daemon started"
            ));
        }
        let new_id = self.checked_new_id(resume.as_deref(), new_id).await?;
        self.store.ensure_dirs().await?;
        tokio::fs::create_dir_all(&self.paths.data_dir).await?;
        // The session's directory is named by its working directory, so the
        // name must be one path has: the canonical one. A directory that is
        // gone stays as given.
        let cwd = rb_agent::session::layout::canonical_dir(&cwd);

        let resuming = resume.is_some();
        let mut session = match resume {
            Some(id) if !id.is_empty() => self.store.load(&id).await?,
            Some(_) => self
                .store
                .find_most_recent(&cwd)
                .await?
                .ok_or_else(|| anyhow!("no sessions found for {}", cwd))?,
            None => {
                let mut record = SessionRecord::new(&provider, &model, &cwd);
                if let Some(id) = new_id {
                    record.id = id;
                }
                record
            }
        };
        // A tool, a hook or a job never resumes a session that holds self-dev
        // rights: it would act with them, and stripping them would take them
        // from the owner's session. Refused before anything changes. A grant
        // an old build gave a trusted checkout is dropped at any open.
        if from_daemon_process
            && session.selfdev.as_ref().is_some_and(|grant| {
                grant.granted_by != rb_schema::session::SelfDevSource::TrustedCheckout
            })
        {
            return Err(anyhow!(
                "session {} has self-dev rights, and a process the daemon started cannot resume \
                 a self-dev session. Resume it from a terminal or the TUI",
                session.id
            ));
        }
        // Incoming names are defaults for a fresh session, not an implicit
        // override of a saved selection (the picker may name another session).
        let (provider, model) = if resuming {
            let provider_explicit = override_provider.is_some();
            let provider = override_provider.unwrap_or_else(|| session.provider_name.clone());
            let model = if let Some(model) = override_model {
                model
            } else if provider_explicit {
                let listing = self.list_models(Some(&provider), None).await?;
                if listing.models.contains(&listing.current) {
                    listing.current
                } else {
                    listing
                        .models
                        .into_iter()
                        .next()
                        .ok_or_else(|| anyhow!("provider {provider} lists no model"))?
                }
            } else {
                session.model_name.clone()
            };
            session.provider_name = provider.clone();
            session.model_name = model.clone();
            (provider, model)
        } else {
            (provider, model)
        };

        if resuming && !provider.is_empty() {
            crate::providers::check_switchable(&self.providers.registry().await, &provider)
                .map_err(|e| {
                    anyhow!("cannot resume saved provider '{provider}' (model '{model}'): {e}")
                })?;
        }
        // A non-default selection gets its own provider slot.
        let selection = {
            let default = self.providers.default_slot().await;
            (provider != default.name || model != default.model)
                .then(|| (default.name.clone(), default.model.clone()))
        };
        let selection = if let Some((default_provider, default_model)) = selection {
            tracing::info!(
                from_provider = %default_provider, from_model = %default_model,
                to_provider = %provider, to_model = %model,
                "session selects its own provider/model"
            );
            // This session's runtime does not exist yet (it is built below),
            // so resolve from the startup registry rather than a throwaway
            // re-eval of init.lua.
            let new_provider = {
                let settings = self.settings.get().await;
                let providers = self.providers.registry().await;
                self.providers
                    .build(&providers, &provider, &model, &settings)?
            };
            Some(ProviderSlot {
                provider: new_provider,
                name: provider.clone(),
                model: model.clone(),
            })
        } else {
            None
        };

        // A resumed session continues where it ran, so its project's config
        // and permission rules apply and not those of wherever the client
        // started. The picker lists every project's sessions. When that
        // directory is gone, the client's stands in.
        let cwd = match session.working_dir.as_deref() {
            Some(dir) if resuming && std::path::Path::new(dir).is_dir() => dir.to_string(),
            _ => cwd,
        };

        // Monitors do not survive a daemon restart: any record still `armed`
        // on a resumed session had its in-memory timer die with the previous
        // daemon. Retire those records and append a display-only notice so the
        // transcript shows what lapsed (issue #94). The notice is persisted by
        // the save below and rides at the end of the SessionOpened transcript.
        let retired_monitors = Self::retire_stale_monitor_records(&mut session);
        if !retired_monitors.is_empty() {
            session
                .messages
                .push(TranscriptMessage::system_text(format_retired_monitors(
                    &retired_monitors,
                )));
        }

        // Pending approvals and running tools do not survive a daemon
        // restart either: a session saved mid-approval or mid-tool holds
        // tool calls with no result, and the next provider request would be
        // rejected. Answer them as interrupted. The save below persists the
        // results and they ride in the SessionOpened transcript.
        let interrupted = answer_open_tool_calls(&mut session.messages, INTERRUPTED_TOOL_RESULT);
        if !interrupted.is_empty() {
            tracing::info!(
                session_id = %session.id,
                count = interrupted.len(),
                "answered tool calls left without a result by an earlier run"
            );
            session.touch();
        }
        // Every call is answered now. An approval this daemon still holds
        // for the session (its client went away mid-approval and is
        // resuming) can no longer be granted.
        self.void_pending_approvals(&session.id).await;

        // The session's event stream starts again unless a live bus still
        // carries it. Counting the starts in the record keeps every `seq`
        // above those an earlier daemon sent.
        let live_bus = self.sessions.buses().await.contains_key(&session.id);
        if !live_bus {
            session.event_epoch = session.event_epoch.saturating_add(1);
        }
        let event_epoch = session.event_epoch;
        let root_session = session.parent_id.is_none();

        let session_id = session.id.clone();
        // Validate the saved selection against this session's Lua registry
        // before replacing an already-loaded runtime or publishing an open.
        let global_init = self.paths.init_lua_path();
        let mut resolved = self.resolve_session_plugins(
            std::path::Path::new(&cwd),
            plugin_dirs
                .into_iter()
                .map(std::path::PathBuf::from)
                .collect(),
            crate::plugin_set::RunAuthority {
                trust: trust_workspace,
                grants,
                // A swap carries the unlock of a session the launch covered.
                // A tool's open neither uses nor consumes the entry: the unlock
                // is the owner's.
                dangerous: dangerous
                    || unlocked
                    || (!from_daemon_process && self.sessions.take_handoff_unlock(&session_id)),
            },
        );
        resolved.context.session_id = Some(session_id.clone());
        let files_hash = self.files_hash(std::path::Path::new(&cwd), &resolved).await;
        let candidates = resolved.set.infos();
        let plugins = Arc::new(resolved);
        let mut runtime = SessionRuntime::with_hooks(
            &global_init,
            None,
            |plugins, exec| self.session_hooks_for(plugins, exec),
            self.exec.clone(),
            plugins,
        )
        .map_err(|e| anyhow!("failed to build permission runtime: {e}"))?;
        runtime.config_hash =
            Self::config_hash_of(files_hash, candidates, runtime.plugins.set.infos()).await;
        // Defaults add grants; neither an empty list nor reload revokes saved roots.
        let mut dirs = runtime.host.configured_dirs(self.startup_dirs(&[]).await);
        dirs.extend(add_dirs);
        let dir_problems = add_startup_roots(&mut session, &dirs);
        // `--dangerous` starts the session in the mode and replaces a saved
        // one: the record keeps it, so the daemon's own resume path restores
        // it the same way a mode the user chose.
        if dangerous {
            if !runtime.engine.has_mode(DANGEROUS_MODE) {
                return Err(Refusal::new(
                    rb_ipc::ErrorCode::UnknownPermissionMode,
                    format!(
                        "--dangerous needs the {DANGEROUS_MODE} permission mode, which no \
                         config or plugin of this session registers"
                    ),
                )
                .into());
            }
            session.permission_mode = Some(DANGEROUS_MODE.to_string());
        }
        // The loaded record may already be stale if a live session changed
        // mode. Use it only as a provisional value for session.start; the
        // store is validated under the lifecycle lock before publication.
        if let Some(mode) = session.permission_mode.as_ref()
            && runtime.engine.has_mode(mode)
        {
            runtime.take_mode_if_reviewed(mode.clone()).await;
        }
        session.selfdev = if root_session {
            crate::selfdev::grant_at_open(
                &cwd,
                self_dev,
                session.selfdev.take(),
                from_daemon_process,
            )
        } else {
            None
        };
        let selfdev = session.selfdev.clone();
        self.log.save(&session).await?;
        // A save keeps the mode the log already holds, so a resume says it.
        if dangerous && resuming {
            self.store
                .set_permission_mode(&session_id, DANGEROUS_MODE)
                .await?;
        }
        // The input a client queued before this daemon (or this session's
        // last run) stopped waits in the session's directory.
        self.load_queue(&session, live_bus);
        self.inject_queue(&session_id)
            .open_journal(self.store.place(&session).join("notes.json"))?;
        match selection {
            Some(slot) => self.providers.select(&session_id, slot).await,
            // A resume may reuse the id of a session that had its own.
            None => self.providers.forget(&session_id).await,
        }
        // What the client sees at once: the newest messages. It asks for the
        // rest if it wants them.
        let tail = TranscriptTail::of(&session.messages);
        // The reminders the transcript holds, which restoring the mailbox
        // leaves alone.
        let saved_reminders: std::collections::HashSet<_> = session
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                ContentBlock::Reminder { key, .. } => Some(key.clone()),
                _ => None,
            })
            .collect();
        // The prompt the session kept, which a resume replays.
        let kept_prompt = session.prompt.clone();
        let usage_total = session.usage_total.clone();
        let last_context_tokens = session.last_context_tokens;
        let context_breakdown = session.context_breakdown.clone();
        let session_cost = session.cost_usd;
        let working_dir = session.working_dir.clone();
        // What the workspace-roots event reports; the record itself moves
        // into the registry below.
        let workspace_roots = session.workspace_roots.clone();
        let reasoning_effort = self
            .effective_effort(&provider, &model, session.reasoning_effort)
            .await;
        self.sessions
            .insert_record(session_id.clone(), Arc::new(Mutex::new(session)))
            .await;
        self.sessions.set_selfdev(&session_id, selfdev.clone());
        // A resume reuses the id of a session that may have closed.
        self.reopen_session_jobs(&session_id);
        let mut made = false;
        let bus = self
            .sessions
            .bus_or_insert_with(&session_id, || {
                made = true;
                let bus = SessionBus::with_epoch(&session_id, event_epoch);
                bus.set_listener(self.roster_listener());
                Arc::new(bus)
            })
            .await;
        self.questions.route(&session_id, bus);

        // The runtime was built and its saved mode validated before publishing.
        // The plugins the session ended up with: fewer when its `init.lua`
        // turned one off, and carrying what loading found.
        let plugins = runtime.plugins.clone();
        runtime.host.set_questions(self.questions.clone());
        runtime.working_dir = working_dir.clone();
        self.install_plan_file(&mut runtime, &session_id);
        self.bind_session_api(&runtime.host, &session_id);
        runtime.host.set_session_dirs(
            &session_id,
            crate::workspace::session_dirs(Some(cwd.as_str()), &workspace_roots),
        );
        self.watch_vm(&session_id, &runtime);
        self.watch_prompt(&session_id, &runtime.system_prompt, &cwd)
            .await;
        // A resumed session sends the prompt it started with, whatever the
        // plugins say now, until `/reload` or a compaction.
        let prompt_notice = kept_prompt.and_then(|snapshot| {
            let notice =
                crate::prompt::resume_notice(&snapshot, &runtime.system_prompt.get_plan().plugins);
            runtime.system_prompt.resume(snapshot);
            notice
        });

        // Load persisted allow rules for this project.
        let cwd_for_rules = working_dir.as_deref().unwrap_or(".");
        self.load_persisted_rules(&runtime.engine, cwd_for_rules)
            .await;

        let roots_event = Self::workspace_roots_event(
            &session_id,
            working_dir.as_deref(),
            &workspace_roots,
            &runtime.engine,
        );
        let mode_for_event = runtime.current_mode().await;
        let config_paths = runtime.loaded_config_paths.clone();
        let mut config_errors = runtime.config_errors.clone();
        let plugin_errors = runtime.plugin_errors.clone();

        // `session.start` fires before the runtime is stored, so the
        // handlers run against the freshly built engine.
        runtime
            .hooks
            .session_start(&SessionStartCtx {
                session_id: session_id.clone(),
                cwd: cwd.clone(),
                project_root: crate::hooks::project_root(std::path::Path::new(&cwd)),
                provider: provider.clone(),
                model: model.clone(),
                mode: mode_for_event.clone(),
                agent: None,
                parent_session_id: None,
                source: if resuming {
                    SessionSource::Resume
                } else {
                    SessionSource::Open
                },
            })
            .await;
        if resuming {
            self.injects.mark_resumed(&session_id);
        }

        // A mode may have changed while session.start ran. Publish the
        // runtime and status using the store's authoritative latest choice.
        let lifecycle = self.sessions.mode_lock(&session_id);
        let mode_guard = lifecycle.lock().await;
        let mut fell_back = None;
        if resuming && let Some(mode) = self.store.saved_mode(&session_id).await? {
            if runtime.engine.has_mode(&mode) {
                runtime.take_mode_if_reviewed(mode).await;
            } else {
                let fallback = runtime.current_mode().await;
                let error =
                    crate::modes::lost_mode_error(&config_errors, &mode, &fallback, "resumes");
                config_errors.push(error.clone());
                runtime.config_errors.push(error);
                *runtime.lost_mode.lock().unwrap_or_else(|e| e.into_inner()) = Some(mode.clone());
                fell_back = Some((mode, fallback));
            }
        }
        let mode_for_event = runtime.current_mode().await;
        // The mode the session wants but cannot run for lack of a reviewer.
        let unavailable = runtime.unavailable_notice(&session_id).await;
        // Saved settings that hide what the user's init.lua set, told once.
        let hidden = runtime.settings_hidden.clone();
        let mode_stamp = self.sessions.next_mode_stamp(&session_id);
        self.sessions
            .insert_runtime(session_id.clone(), Arc::new(runtime))
            .await;
        // A root mailbox is actionable only after its runtime and bus exist.
        // Restoring it never recreates the child run that originally sent
        // the durable message: the session's schedule below wakes it.
        self.spawns.restore_messages(
            self,
            &session_id,
            resuming && root_session,
            Some(&saved_reminders),
        );
        // Seed and update status while this mode is still authoritative.
        // A concurrent selection must not be reset by the open's snapshot.
        let context_window = self.model_catalog().context_window(&provider, &model);
        if let Some(bus) = self.get_bus(&session_id).await {
            bus.seed_status(StatusSnapshot {
                provider: provider.clone(),
                model: model.clone(),
                effort: Some(reasoning_effort),
                mode: mode_for_event.clone(),
                cwd: working_dir.clone(),
                context: ContextStatus::of(u64::from(last_context_tokens), context_window),
                breakdown: context_breakdown,
                session_cost,
                self_dev: selfdev.is_some(),
                ..StatusSnapshot::default()
            });
            let waiting = u32::try_from(self.queued_inputs(&session_id).len()).unwrap_or(u32::MAX);
            bus.update_status(|status| {
                status.set_selection(&provider, &model, context_window);
                status.set_effort(Some(reasoning_effort));
                status.set_mode(&mode_for_event);
                status.set_queued_inputs(waiting);
            });
            // The repository's state follows from here, in a task of its
            // own: the open waits for no git.
            self.git_watches
                .track(&session_id, std::path::PathBuf::from(&cwd), bus);
        }
        let status = self.status_snapshot(&session_id).await;
        drop(mode_guard);
        if let Some((from, to)) = fell_back
            && let Some(runtime) = self.get_runtime(&session_id).await
        {
            self.announce_mode_change(&runtime, &session_id, from, to)
                .await;
        }
        // Live once it can be listed: the runtime is in. A client that lists
        // the sessions on this event finds it, and a failed open earlier
        // announced nothing.
        if made {
            self.announce_session_live(&session_id).await;
        }
        self.announce_session_opened(&session_id, &cwd, origin);

        // The session's MCP servers start in the background. They answer
        // roots with the working directory and the workspace roots.
        let mut mcp_roots = vec![std::path::PathBuf::from(&cwd)];
        mcp_roots.extend(
            workspace_roots
                .iter()
                .map(|root| std::path::PathBuf::from(&root.path)),
        );
        let mcp_events = self
            .open_mcp(&session_id, std::path::Path::new(&cwd), mcp_roots)
            .await;
        // What the MCP files and `rb.opt.mcp` got wrong is a config error,
        // as on a reload.
        if let Some(runtime) = self.get_runtime(&session_id).await {
            for event in &mcp_events {
                if let ServerEvent::McpServers { problems, .. } = event {
                    config_errors.extend(
                        problems
                            .iter()
                            .map(|p| crate::mcp::mcp_config_error(&runtime.host, p)),
                    );
                }
            }
        }

        // Push the command roster so the client can offer every command at
        // session open, without asking. MCP prompts join when their servers
        // connect, and the client asks again then.
        let commands =
            self.list_commands(&session_id)
                .await
                .unwrap_or_else(|_| ServerEvent::CommandList {
                    session_id: session_id.clone(),
                    commands: Vec::new(),
                });

        let mut events = vec![
            ServerEvent::SessionOpened {
                session_id: session_id.clone(),
                messages: tail.messages,
                earlier: tail.earlier,
                permission_mode: mode_for_event,
                mode_stamp: Some(mode_stamp),
                usage_total,
                last_context_tokens,
                session_cost,
                working_dir,
                provider: Some(provider.clone()),
                model: Some(model.clone()),
                reasoning_effort: Some(reasoning_effort),
                context_window,
                config_paths,
                plugins: Some(plugins.set.infos()),
                project: plugins.trust.ui_config(),
            },
            roots_event,
            commands,
            ServerEvent::Info {
                message: format!("provider: {} | model: {}", provider, model),
            },
        ];
        if let Some(status) = status {
            events.insert(1, ServerEvent::StatusChanged { status });
        }
        // Messages a client queued before the session was closed or the
        // daemon stopped still wait, and the client that resumes shows them.
        let waiting = self.queued_inputs(&session_id);
        if !waiting.is_empty() {
            events.push(ServerEvent::InputQueue {
                session_id: session_id.clone(),
                items: waiting,
            });
        }
        events.extend(mcp_events);
        for problem in dir_problems {
            events.push(ServerEvent::MessageAdded {
                message: TranscriptMessage::system_text(problem),
            });
        }

        if let Some(notice) = crate::plugin_set::error_notice(&plugins.set) {
            events.push(ServerEvent::MessageAdded {
                message: TranscriptMessage::system_text(notice),
            });
        }
        if let Some(notice) = prompt_notice {
            events.push(ServerEvent::MessageAdded {
                message: TranscriptMessage::system_text(notice),
            });
        }

        // Project code that waits for the user's trust, and grants nobody
        // decided, are questions the client shows. The opening client is not
        // attached yet, so they come with the reply. Project code that cannot
        // be trusted is a notice.
        let questions = self.raise_plugin_questions(&session_id, &plugins);
        let trust_asked = questions
            .iter()
            .any(|q| q.kind == rb_schema::question::QuestionKind::Trust);
        if !trust_asked && let Some(notice) = plugins.trust.notice(&plugins.dirs) {
            events.push(ServerEvent::MessageAdded {
                message: TranscriptMessage::system_text(notice),
            });
        }
        events.extend(
            questions
                .into_iter()
                .map(|question| ServerEvent::Question { question }),
        );

        if let Some(notice) = format_plugin_errors(&plugin_errors) {
            events.push(ServerEvent::MessageAdded {
                message: TranscriptMessage::system_text(notice),
            });
        }

        // A broken init.lua does not abort the session (the file stops where
        // it failed and the rest loads), but the failure must stay loudly
        // visible.
        // Push it into the transcript as a system message right after the
        // SessionOpened event, which resets the transcript to the persisted
        // history; this appends after that reset so it is always shown.
        if !config_errors.is_empty() {
            events.push(ServerEvent::MessageAdded {
                message: TranscriptMessage::system_text(format_config_errors(&config_errors)),
            });
        }
        events.extend(self.settings_hidden_notice(&hidden));
        events.extend(unavailable);

        // Warn when the backend serves this model with a smaller context window
        // than the registry advertises, so the meter reflects the real ceiling
        // (issue #96). The served windows a daemon kept from earlier runs are
        // known here.
        if let Some(notice) = self
            .providers
            .context_window_notice(&session_id, &provider, &model)
            .await
        {
            events.push(notice);
        }

        // A wake the session kept runs now: a restored wake note, a restored
        // message to the root. Messages left in its queue wait for a client
        // to start them (`RunQueue`), as they did before the session
        // stopped, and so does a wake behind them: its turn would start them
        // when it ends.
        let queued = self
            .inputs
            .get(&session_id)
            .is_some_and(|queue| queue.has_startable(false));
        if !queued {
            self.schedule(&session_id);
        }

        // The provider's model list is a network round trip that held the
        // session for most of a second. The session opens without it, and a
        // window the list changes reaches the session's status when it lands.
        // The task must not keep the engine alive: it would hold the
        // session's lock after its owner dropped the engine. It holds the
        // engine only while it works, and ends when the engine is gone.
        let engine = crate::engine_ref::WeakEngine::new(self);
        tokio::spawn(async move {
            let Some(strong) = engine.upgrade() else {
                return;
            };
            strong.refresh_models(&provider).await;
            drop(strong);
            let Some(strong) = engine.upgrade() else {
                return;
            };
            strong.apply_refreshed_models(&session_id).await;
        });

        Ok(events)
    }

    /// The id a client chose for a new session, in the form the store keeps
    /// it, or why it cannot have it.
    async fn checked_new_id(
        &self,
        resume: Option<&str>,
        new_id: Option<String>,
    ) -> Result<Option<String>> {
        let Some(id) = new_id else {
            return Ok(None);
        };
        if resume.is_some() {
            return Err(anyhow!(
                "a session id names a new session: it cannot come with a session to resume"
            ));
        }
        // Ids go into file names, so only the canonical form of a UUID is
        // taken.
        let parsed =
            uuid::Uuid::parse_str(&id).map_err(|_| anyhow!("session id {id:?} is not a UUID"))?;
        let id = parsed.hyphenated().to_string();
        let live = self.sessions.records().await.contains_key(&id);
        if live || self.store.exists(&id).await {
            return Err(Refusal::new(
                rb_ipc::ErrorCode::SessionExists,
                format!("session {id} already exists. Pass it to --resume to continue it"),
            )
            .into());
        }
        Ok(Some(id))
    }

    /// Tell the clients attached to `session_id` what it runs on: the
    /// stream's first event for a client that just opened it. Sent after the
    /// opening client is attached, so it sees it. `version` is the daemon's
    /// build.
    pub async fn announce_init(self: &Arc<Self>, session_id: &str, version: &str) {
        let (Some(bus), Some(runtime), Some(session)) = (
            self.get_bus(session_id).await,
            self.get_runtime(session_id).await,
            self.get_session(session_id).await,
        ) else {
            return;
        };
        let slot = self.providers.selection(session_id).await;
        let mode = runtime.current_mode().await;
        let (cwd, resumed) = {
            let record = session.lock().await;
            (
                record.working_dir.clone().unwrap_or_default(),
                !record.messages.is_empty(),
            )
        };
        // The tools the model gets on its first request, as a turn builds
        // them, plus the MCP tools connected so far: the init does not wait
        // for a server that is still starting.
        let spawn = rb_agent::agents::SpawnContext::top_level(
            session_id,
            (&slot.name, &slot.model),
            &mode,
            crate::spawn::mode_leniencies(&runtime.engine),
            self.spawns.options(&runtime.host).max_depth as u8,
        );
        let mut tools: Vec<String> = self
            .session_tools(&spawn, &runtime.host, true, &self.tools())
            .iter()
            .map(|(name, _)| name.to_string())
            .collect();
        tools.extend(self.mcp.connected_tool_names(session_id));
        tools.sort();
        tools.dedup();
        bus.send_event(
            rb_ipc::stream::Event::Init(rb_ipc::stream::SessionInit {
                cwd,
                provider: slot.name,
                model: slot.model,
                version: version.to_string(),
                permission_mode: mode,
                tools,
                plugins: runtime
                    .plugins
                    .set
                    .loaded()
                    .filter(|plugin| !plugin.info.origin.is_runtime())
                    .map(|plugin| plugin.name().to_string())
                    .collect(),
                config_layers: runtime.loaded_config_paths.clone(),
                resumed,
                skipped_project_code: runtime.plugins.trust.skipped().to_vec(),
                prompt: Self::prompt_init(&runtime.system_prompt),
            }),
            None,
        );
    }
}

/// Render the "monitors cancelled on restart" transcript notice. Names each
/// command whose monitor was still armed when the daemon last shut down.
fn format_retired_monitors(commands: &[String]) -> String {
    let noun = if commands.len() == 1 {
        "monitor"
    } else {
        "monitors"
    };
    let mut out = format!(
        "note: {} {} were cancelled because the daemon restarted (background timers do not \
         survive a restart). Re-register any you still need:",
        commands.len(),
        noun
    );
    for command in commands {
        out.push_str(&format!("\n  {command}"));
    }
    out
}

/// The line the transcript shows when plugin entry scripts failed: each
/// plugin, the script and why.
pub(crate) fn format_plugin_errors(
    failures: &[crate::script::entries::EntryFailure],
) -> Option<String> {
    if failures.is_empty() {
        return None;
    }
    let mut out = format!(
        "plugin warning: {} plugin script{} failed, and the rest of {} plugin did not load:",
        failures.len(),
        if failures.len() == 1 { "" } else { "s" },
        if failures.len() == 1 { "its" } else { "each" },
    );
    for failure in failures {
        out.push_str(&format!(
            "\n  {}: {}",
            if failure.file.is_empty() {
                &failure.plugin
            } else {
                &failure.file
            },
            failure.message
        ));
    }
    Some(out)
}

/// The system message for the config files that failed while a session
/// loaded: each file and line, with the traceback. A failed file stopped
/// where it failed and everything else loaded, as in Neovim.
pub(crate) fn format_config_errors(errors: &[crate::ConfigError]) -> String {
    let noun = if errors.len() == 1 { "file" } else { "files" };
    let mut out = format!(
        "config error: {} {} failed; each stopped where it failed and the rest loaded:",
        errors.len(),
        noun
    );
    for err in errors {
        out.push_str(&format!("\n  {}:", err.path));
        for line in err.message.lines() {
            out.push_str(&format!("\n    {line}"));
        }
    }
    out
}
