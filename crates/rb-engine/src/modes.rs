//! Permission modes, reasoning effort, and reloading a session's policy.

use crate::{Engine, ModeListing, SessionPlugins, SessionRuntime};
use anyhow::{Result, anyhow};
use rb_agent::session::SessionRecord;
use rb_ipc::{PermissionModeInfo, ServerEvent};
use rb_providers::ReasoningEffort;
use rb_schema::hook::{
    ModeChangeBy, ModeChangedCtx, ModelChangedCtx, ModelRef, SessionSource, SessionStartCtx,
};
use rb_schema::transcript::TranscriptMessage;
use rb_tools::permissions::AllowSource;
use std::sync::Arc;

pub(crate) mod exit_plan;

impl Engine {
    /// Snapshot the live runtime, not the status cache, with its publication order.
    pub async fn permission_mode_snapshot(
        &self,
        session_id: &str,
    ) -> Option<(String, rb_ipc::ModeStamp)> {
        let lifecycle = self.sessions.mode_lock(session_id);
        let _guard = lifecycle.lock().await;
        let runtime = self.get_runtime(session_id).await?;
        Some((
            runtime.current_mode().await,
            self.sessions.mode_stamp(session_id),
        ))
    }

    /// Only daemon-created, currently registered child runtimes confer authority.
    /// Persisted parent ids are deliberately not consulted.
    pub async fn live_mode_ancestors(&self, session_id: &str) -> Vec<String> {
        let runtimes = self.sessions.runtimes().await;
        let Some(child) = runtimes.get(session_id) else {
            return Vec::new();
        };
        if child
            .ancestor_ids
            .iter()
            .any(|id| !runtimes.contains_key(id))
        {
            return Vec::new();
        }
        child.ancestor_ids.clone()
    }

    pub async fn list_permission_modes(&self, session_id: &str) -> Result<ModeListing> {
        let runtime = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        let modes = runtime
            .engine
            .list_modes()?
            .into_iter()
            .map(|m| PermissionModeInfo {
                name: m.name,
                label: m.label,
                description: m.description,
            })
            .collect();
        let current = runtime.current_mode().await;
        Ok(ModeListing { modes, current })
    }

    pub(crate) async fn apply_startup_mode(
        &self,
        session_id: &str,
        mode: String,
    ) -> Result<rb_ipc::ModeStamp> {
        self.set_mode_inner(session_id, mode, Saved::Nothing).await
    }

    pub async fn set_permission_mode(
        &self,
        session_id: &str,
        mode: String,
    ) -> Result<Vec<ServerEvent>> {
        // A mode whose reviewer the user has not named does not run. The
        // answer says so, and the session's mode stays.
        if let Some(runtime) = self.get_runtime(session_id).await
            && runtime.engine.has_mode(&mode)
        {
            let missing = runtime.engine.reviewer_missing(&mode);
            if !missing.is_empty() {
                return Ok(vec![ServerEvent::ModeUnavailable {
                    session_id: session_id.to_string(),
                    label: runtime.engine.mode_label(&mode),
                    mode,
                    fallback: None,
                    missing: missing.into_iter().map(str::to_string).collect(),
                }]);
            }
        }
        let mode_stamp = self
            .set_mode_inner(session_id, mode.clone(), Saved::Mode)
            .await?;
        Ok(vec![ServerEvent::PermissionModeChanged {
            mode,
            session_id: Some(session_id.to_string()),
            mode_stamp: Some(mode_stamp),
        }])
    }

    /// Run `session_id` in `fallback` because the mode the user chose,
    /// `wanted`, lacks its reviewer. The choice of `wanted` is what the
    /// session saves and keeps wanting (`lost_mode`), so a reload or a resume
    /// that finds the reviewer named runs it. The events end with the
    /// notice, after the mode change that would clear it.
    pub(crate) async fn fall_back_for_reviewer(
        &self,
        session_id: &str,
        wanted: &str,
        fallback: &str,
    ) -> Result<Vec<ServerEvent>> {
        // One step under the mode lock: a switch the user makes meanwhile
        // comes before or after it, never between its parts.
        let mode_stamp = self
            .set_mode_inner(
                session_id,
                fallback.to_string(),
                Saved::Wanted(wanted.to_string()),
            )
            .await?;
        let runtime = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        let mut events = vec![ServerEvent::PermissionModeChanged {
            mode: fallback.to_string(),
            session_id: Some(session_id.to_string()),
            mode_stamp: Some(mode_stamp),
        }];
        events.extend(runtime.unavailable_notice(session_id).await);
        Ok(events)
    }

    async fn set_mode_inner(
        &self,
        session_id: &str,
        mode: String,
        saved: Saved,
    ) -> Result<rb_ipc::ModeStamp> {
        let operation = self.admit_operation()?;
        let lifecycle = self.sessions.mode_lock(session_id);
        let guard = lifecycle.lock().await;
        let runtime = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        if !runtime.engine.has_mode(&mode) {
            return Err(crate::Refusal::new(
                rb_ipc::ErrorCode::UnknownPermissionMode,
                format!("unknown permission mode: {mode}"),
            )
            .into());
        }
        reviewer_named(&runtime, &mode)?;
        match &saved {
            Saved::Nothing => {}
            Saved::Mode => self.store.set_permission_mode(session_id, &mode).await?,
            Saved::Wanted(wanted) => self.store.set_permission_mode(session_id, wanted).await?,
        }
        let from = runtime.current_mode().await;
        runtime.set_mode(mode.clone()).await;
        *runtime.lost_mode.lock().unwrap_or_else(|e| e.into_inner()) = match saved {
            Saved::Wanted(wanted) => Some(wanted),
            Saved::Nothing | Saved::Mode => None,
        };
        let stamp = self.sessions.next_mode_stamp(session_id);
        self.update_status(session_id, |status| status.set_mode(&mode))
            .await;
        drop(guard);
        let hook_waits_for_turn = self
            .get_session(session_id)
            .await
            .is_some_and(|session| session.try_lock().is_err());
        if hook_waits_for_turn && from != mode {
            let hooks = runtime.hooks.clone();
            let ctx = ModeChangedCtx {
                session_id: session_id.to_string(),
                from,
                to: mode.clone(),
                by: ModeChangeBy::User,
            };
            tokio::spawn(async move {
                let _operation = operation;
                hooks.mode_changed(&ctx).await;
            });
        } else {
            self.announce_mode_change(&runtime, session_id, from, mode.clone())
                .await;
        }
        Ok(stamp)
    }

    pub(crate) async fn announce_mode_change(
        &self,
        runtime: &SessionRuntime,
        session_id: &str,
        from: String,
        mode: String,
    ) {
        if from != mode {
            runtime
                .hooks
                .mode_changed(&ModeChangedCtx {
                    session_id: session_id.to_string(),
                    from,
                    to: mode,
                    by: ModeChangeBy::User,
                })
                .await;
        }
    }

    /// Set how hard the model reasons in this session.
    ///
    /// A running turn holds the session for its whole length, so the change
    /// is applied once that turn ends and takes effect from the next turn.
    /// Anthropic requires one thinking configuration for a whole turn,
    /// tool loop included, so switching halfway would be wrong anyway.
    pub async fn set_reasoning_effort(
        &self,
        session_id: &str,
        effort: ReasoningEffort,
    ) -> Result<Vec<ServerEvent>> {
        let operation = self.admit_operation()?;
        let session = self
            .get_session(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        let log = self.session_log();
        // The effort a session runs with when it has chosen none.
        let default = self.settings.read(|s| s.reasoning_effort).await;
        let hooks = self
            .get_runtime(session_id)
            .await
            .map(|runtime| runtime.hooks.clone());
        let (provider, model) = self.session_selection(session_id).await;
        let slot = ProviderSlotRef { provider, model };
        let id = session_id.to_string();
        // The old effort is read where the new one is stored, under the
        // session's lock, so a change made while a turn runs reports what the
        // session really had. The hook fires only when the effort differs.
        let apply = move |sess: &mut SessionRecord| {
            let before = sess.reasoning_effort.unwrap_or(default);
            sess.reasoning_effort = Some(effort);
            sess.touch();
            (before != effort).then(|| {
                model_changed_ctx(
                    &id,
                    (slot.clone(), Some(before)),
                    (slot.clone(), Some(effort)),
                )
            })
        };
        let announce = move |changed: Option<ModelChangedCtx>| async move {
            if let (Some(ctx), Some(hooks)) = (changed, hooks) {
                hooks.model_changed(&ctx).await;
            }
        };
        let immediate = match session.try_lock() {
            Ok(mut sess) => {
                let changed = apply(&mut sess);
                log.save(&sess).await?;
                Some(changed)
            }
            Err(_) => None,
        };
        match immediate {
            Some(changed) => announce(changed).await,
            None => {
                tokio::spawn(async move {
                    let _operation = operation;
                    let changed = {
                        let mut sess = session.lock().await;
                        let changed = apply(&mut sess);
                        if let Err(err) = log.save(&sess).await {
                            tracing::warn!(error = %err, "failed to save reasoning effort");
                        }
                        changed
                    };
                    announce(changed).await;
                });
            }
        }
        // What the status and the client show is what requests carry, which
        // the model's rules may have moved from the level asked for.
        let (provider, model) = self.session_selection(session_id).await;
        let shown = self.effective_effort(&provider, &model, Some(effort)).await;
        self.update_status(session_id, |status| status.set_effort(Some(shown)))
            .await;
        tracing::info!(session_id, effort = %effort, shown = %shown, "reasoning effort set");
        Ok(vec![ServerEvent::ReasoningEffortChanged { effort: shown }])
    }

    /// The reasoning effort a session runs with: its own choice, or the
    /// config default.
    pub async fn session_reasoning_effort(&self, session_id: &str) -> Option<ReasoningEffort> {
        let session = self.get_session(session_id).await?;
        let chosen = session.lock().await.reasoning_effort;
        let (provider, model) = self.session_selection(session_id).await;
        Some(self.effective_effort(&provider, &model, chosen).await)
    }

    /// The effort requests to `provider`/`model` carry for a session that
    /// chose `chosen`: the model's rules over the config default.
    pub(crate) async fn effective_effort(
        &self,
        provider: &str,
        model: &str,
        chosen: Option<ReasoningEffort>,
    ) -> ReasoningEffort {
        let default = self.settings.read(|s| s.reasoning_effort).await;
        self.model_catalog()
            .effective_effort(provider, model, chosen, default)
    }

    /// Rebuild this session's permission runtime from
    /// `~/.config/rustbucket/init.lua` (and the project `.rustbucket/init.lua`).
    /// Builds the new runtime first; only swaps it into place on success.
    /// A failed reload (broken init.lua) leaves the old engine intact and
    /// surfaces the error.
    ///
    /// The active mode is preserved across reload. If the new registry
    /// removes it, reload fails rather than silently changing permissions.
    pub async fn reload_permissions(&self, session_id: &str) -> Result<Vec<ServerEvent>> {
        self.reload_session(session_id, false).await
    }

    /// Rebuild the session's runtime. `announce` adds the "config reloaded"
    /// notice ahead of the diagnostics.
    pub(crate) async fn reload_session(
        &self,
        session_id: &str,
        announce: bool,
    ) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        if !self.sessions.runtimes().await.contains_key(session_id) {
            return Err(anyhow!("unknown session"));
        }
        // Resolve the session's working directory so we can discover the
        // project init.lua for reload. Acquire the session lock with a
        // short-lived `.lock().await` (not `try_lock`): a momentary
        // contention — e.g. a concurrent transcript append — must not cause
        // us to silently fall back to `None` and drop the project-level
        // `.rustbucket/init.lua`. The Arc handle is cloned out of the registry so the
        // sessions read lock is released before we await the session lock,
        // and the session guard is dropped before building the new runtime.
        let handle = self.sessions.record(session_id).await;
        let (cwd, workspace_roots) = match &handle {
            Some(handle) => {
                let session = handle.lock().await;
                (session.working_dir.clone(), session.workspace_roots.clone())
            }
            None => (None, Vec::new()),
        };
        let rebuilt = self
            .rebuild_runtime(session_id, cwd.as_deref(), true)
            .await?;
        // What the plugins bring is read again with the rest: their MCP
        // servers restart, and the client takes the new skill roster and the
        // new set.
        let cwd_dir = cwd.as_deref().unwrap_or(".");
        let mut mcp_roots = vec![std::path::PathBuf::from(cwd_dir)];
        mcp_roots.extend(
            workspace_roots
                .iter()
                .map(|root| std::path::PathBuf::from(&root.path)),
        );
        let mcp_events = self
            .open_mcp(session_id, std::path::Path::new(cwd_dir), mcp_roots)
            .await;
        let mut events = rebuilt.events(session_id, self.list_commands(session_id).await?);
        events.extend(mcp_events);
        if announce {
            events.push(ServerEvent::MessageAdded {
                message: TranscriptMessage::system_text(crate::config_reload::RELOADED_NOTICE),
            });
        }
        events.extend(rebuilt.notices());
        Ok(events)
    }

    /// Build `session_id`, whose working directory is `cwd`, a fresh runtime
    /// from its config and put it in place of the one it has: the reload
    /// without the session's MCP servers. It takes no lock on the session, so
    /// a session whose VM died while a turn holds it gets its fresh one at
    /// once. The session's tool state, its session answers and its mode carry
    /// over, a dead VM's host hands over to the fresh one, and the fresh
    /// handlers hear of the session.
    ///
    /// A `reload` assembles the system prompt again before the next request,
    /// from what the fresh runtime registered. A dead VM's replacement keeps
    /// the prompt the session sends.
    pub(crate) async fn rebuild_runtime(
        &self,
        session_id: &str,
        cwd: Option<&str>,
        reload: bool,
    ) -> Result<Rebuilt> {
        let lifecycle = self.sessions.mode_lock(session_id);
        let guard = lifecycle.lock().await;
        let cwd_path = cwd.map(std::path::Path::new);
        let global_init = self.paths.init_lua_path();
        // The runtime this rebuild replaces. The fresh one is published only
        // if the session still holds it, so a session that closed meanwhile
        // does not come back.
        let before = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        // The plugin set is resolved again: a plugin added or switched off
        // in the spec takes effect on a reload. The session keeps the
        // plugin directories it was opened with.
        let (session_dirs, run) = (before.plugins.dirs.clone(), before.plugins.run.clone());
        let mut resolved = self.resolve_session_plugins(
            cwd_path.unwrap_or_else(|| std::path::Path::new(".")),
            session_dirs,
            run,
        );
        resolved.context.session_id = Some(session_id.to_string());
        let files_hash = self
            .files_hash(
                cwd_path.unwrap_or_else(|| std::path::Path::new(".")),
                &resolved,
            )
            .await;
        let candidates = resolved.set.infos();
        let plugins = Arc::new(resolved);
        let mut fresh = SessionRuntime::with_hooks_held(
            &global_init,
            None,
            |plugins, exec| self.session_hooks_for(plugins, exec),
            self.exec.clone(),
            plugins,
        )?;
        fresh.config_hash =
            Self::config_hash_of(files_hash, candidates, fresh.plugins.set.infos()).await;
        let plugins = fresh.plugins.clone();
        fresh.host.set_questions(self.questions.clone());
        fresh.working_dir = cwd.map(str::to_string);
        self.bind_session_api(&fresh.host, session_id);
        self.watch_vm(session_id, &fresh);
        self.watch_prompt(session_id, &fresh.system_prompt, cwd.unwrap_or("."))
            .await;
        // Likewise read the active mode with an awaited lock so a contended
        // mode mutex does not silently discard the user's current mode and
        // reset it to the default ("regular"). The session's tool state
        // carries over: the session goes on, with what it read and loaded.
        let mut lost = None;
        let preserved = match Some(before.clone()) {
            Some(r) => {
                // A rebuilt child keeps its lineage: its existing descendants
                // look it up by id, and new descendants inherit these ids.
                fresh.depth = r.depth;
                fresh.ancestors = r.ancestors.clone();
                fresh.ancestor_ids = r.ancestor_ids.clone();
                fresh.adopt_tool_state(r.tool_state.clone());
                // Where the session's workspace is, `/add-dir` included.
                fresh.host.adopt_session_dirs(&r.host);
                // The session's own options go on: the agent it runs as and
                // the client's addition to its prompt.
                fresh.system_prompt.adopt(
                    &r.system_prompt,
                    !reload,
                    rb_schema::prompt::EpochReason::Reload,
                );
                if let Some(agent) = r.lead_agent() {
                    fresh.set_lead_agent(agent);
                }
                // Answers the user gave this session ("allow for the
                // session") live only in the old engine, so they move over.
                // Persisted ones come back from disk, as at open.
                for (source, rule) in r.engine.list_standing_allows() {
                    if source == AllowSource::Session {
                        fresh.engine.add_session_rule(rule);
                    }
                }
                // A mode the last load could not find comes back when it
                // is registered again.
                lost = r
                    .lost_mode
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                Some(r.current_mode().await)
            }
            None => None,
        };
        let mut fell_back = None;
        self.load_persisted_rules(&fresh.engine, cwd.unwrap_or("."))
            .await;
        // Whether the session already waited for a reviewer, so a reload that
        // finds it still missing does not say so again.
        let was_unreviewed = lost
            .as_ref()
            .is_some_and(|mode| !before.engine.reviewer_missing(mode).is_empty());
        if let Some(mode) = lost.or(preserved.clone()) {
            if fresh.engine.has_mode(&mode) {
                // A mode whose reviewer is still unnamed stays wanted, and the
                // session keeps the mode it ran in meanwhile.
                if !fresh.take_mode_if_reviewed(mode).await
                    && let Some(meanwhile) = preserved.filter(|meanwhile| {
                        fresh.engine.has_mode(meanwhile)
                            && fresh.engine.reviewer_missing(meanwhile).is_empty()
                    })
                {
                    fresh.set_mode(meanwhile).await;
                }
            } else {
                // The mode was registered by a file that no longer loads:
                // the session goes on in the default mode and the error
                // says which mode is gone.
                let fallback = fresh.current_mode().await;
                let from = before.current_mode().await;
                let error = lost_mode_error(&fresh.config_errors, &mode, &fallback, "continues");
                fresh.config_errors.push(error);
                *fresh.lost_mode.lock().unwrap_or_else(|e| e.into_inner()) = Some(mode);
                fell_back = Some((from, fallback));
            }
        }
        // Resolve guarded references against the candidate host, not the live
        // runtime. Keep these exact specs so opening cannot re-expand them.
        let mut expander = rb_mcp::config::expand::Expander::new(crate::config::process_env());
        let directory = cwd_path.unwrap_or_else(|| std::path::Path::new("."));
        expander.project_dir = Some(
            crate::hooks::project_root(directory)
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| directory.to_path_buf()),
        );
        let mut providers = self.providers.registry().await.as_ref().clone();
        providers.extend(fresh.providers().unwrap_or_default());
        expander.denied.extend(
            providers
                .iter()
                .filter_map(|p| p.api_key_env().map(str::to_string)),
        );
        let (mcp_specs, mcp_problems) = self.resolve_mcp_specs(
            directory,
            expander
                .project_dir
                .as_deref()
                .expect("project directory set above"),
            &expander,
            Some(&fresh),
        );
        // A malformed declaration is an error in the file that set it. The
        // rest of the servers load.
        fresh.config_errors.extend(
            mcp_problems
                .iter()
                .map(|problem| crate::mcp::mcp_config_error(&fresh.host, problem)),
        );
        fresh.mcp_snapshot = Some((mcp_specs, mcp_problems));
        let mode_for_event = fresh.current_mode().await;
        let unavailable = match fresh.unavailable_notice(session_id).await {
            Some(notice) if !was_unreviewed => Some(notice),
            _ => None,
        };
        let config_paths = fresh.loaded_config_paths.clone();
        let plugin_errors = fresh.plugin_errors.clone();
        let config_errors = fresh.config_errors.clone();
        let fresh = Arc::new(fresh);
        let limit = self.spawns.options(&fresh.host).max_concurrent;
        #[cfg(test)]
        {
            let gate = self
                .rebuild_gate
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some((reached, resume)) = gate {
                reached.notify_one();
                resume.notified().await;
            }
        }
        let replaced = {
            self.sessions
                .publish_runtime_if(session_id, &before, fresh.clone(), || {
                    self.spawns.permits(session_id, limit);
                })
                .await
        };
        if replaced.is_none() {
            return Err(anyhow!(
                "the session closed or changed while its config reloaded"
            ));
        }
        // A turn that started on a VM that died, and the session's child
        // agents, still hold the old runtime: what reaches its dead VM goes
        // to the fresh one. The old runtime drops here, with the registry
        // unlocked: freeing a VM may wait.
        if let Some(replaced) = replaced
            && replaced.host.is_dead()
        {
            replaced.host.hand_over(fresh.host.clone());
        }
        // The session took the runtime: its timers start.
        fresh.host.start_timers();
        self.sessions.next_mode_stamp(session_id);
        // No arbitrary plugin hook runs while the mode lifecycle is locked.
        drop(guard);
        // The agents the session's tools name come from the runtime, and the
        // config it read may narrow what MCP clients are served.
        self.served_changes.changed(session_id);
        // The reloaded handlers hear of the session they now serve.
        let (provider, model) = self.session_selection(session_id).await;
        // A saved default can change effort without a /effort command.
        // A VM may also rebuild mid-turn, when its record is already locked.
        if let Some(choice) = self.session_choice_now(session_id) {
            let choice =
                choice.or_else(|| fresh.lead_agent().and_then(|a| a.model.reasoning_effort));
            let effort = self.effective_effort(&provider, &model, choice).await;
            if let Some(bus) = self.get_bus(session_id).await
                && bus.status().is_some_and(|s| s.effort != Some(effort))
            {
                bus.update_status(|s| s.set_effort(Some(effort)));
                bus.send(ServerEvent::ReasoningEffortChanged { effort });
            }
        }
        fresh
            .hooks
            .session_start(&SessionStartCtx {
                session_id: session_id.to_string(),
                cwd: cwd.unwrap_or(".").to_string(),
                project_root: cwd_path.and_then(crate::hooks::project_root),
                provider,
                model,
                mode: mode_for_event.clone(),
                agent: None,
                parent_session_id: None,
                source: SessionSource::Reload,
            })
            .await;
        if let Some((from, to)) = fell_back
            && from != to
        {
            fresh
                .hooks
                .mode_changed(&ModeChangedCtx {
                    session_id: session_id.to_string(),
                    from,
                    to,
                    by: ModeChangeBy::User,
                })
                .await;
        }
        // The questions the fresh set calls for. The session's clients are
        // attached: they are shown them on the bus.
        let trust_asked = self
            .raise_plugin_questions(session_id, &plugins)
            .iter()
            .any(|q| q.kind == rb_schema::question::QuestionKind::Trust);
        // Hooks may select a different mode. Report what the installed
        // runtime actually uses, not the pre-hook selection.
        let lifecycle = self.sessions.mode_lock(session_id);
        let guard = lifecycle.lock().await;
        // A hook may have changed the selection after the replacement stamp.
        // Read both under the same lock, rather than publishing an old mode
        // with a newer revision.
        let mode = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?
            .current_mode()
            .await;
        let mode_stamp = self.sessions.next_mode_stamp(session_id);
        drop(guard);
        Ok(Rebuilt {
            mode,
            mode_stamp,
            config_paths,
            trust_asked,
            plugins,
            plugin_errors,
            config_errors,
            unavailable,
        })
    }

    /// Trust the workspace of the session's working directory as it is now,
    /// then reload the session so its project code loads. The record covers
    /// every file `rustbucket trust` shows (see `WorkspaceTrust`). A session opened
    /// with the headless trust flag has no use for this.
    pub async fn trust_project(&self, session_id: &str) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        let handle = self
            .sessions
            .record(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        let cwd = handle
            .lock()
            .await
            .working_dir
            .clone()
            .ok_or_else(|| anyhow!("the session has no working directory"))?;
        // The globs the session's load found the user's plugins to treat as
        // project code. The files are looked at again now, so the record
        // names them as they are and not as they were when the session
        // opened.
        let project_code = match self.get_runtime(session_id).await {
            Some(runtime) => runtime.plugins.project_code.clone(),
            None => Vec::new(),
        };
        let store = crate::config::trust::TrustStore::at(&self.paths.state_path);
        let trust = &crate::plugins::WorkspaceTrust::assess(
            std::path::Path::new(&cwd),
            &store,
            false,
            &project_code,
            &[],
        );
        if trust.state() == crate::plugins::TrustState::NoProjectCode {
            return Err(anyhow!(
                "{} holds no project code to trust",
                trust.root().display()
            ));
        }
        let now = rb_ipc::stream::rfc3339_now();
        // A project the user's `rb.trust` line trusts needs no record: `/trust`
        // acknowledges the files the session loaded, which ends the warning.
        // Files that changed on disk since are not what the user read.
        let loaded = self
            .get_runtime(session_id)
            .await
            .filter(|runtime| runtime.plugins.trust.trusted_by_config())
            .map(|runtime| runtime.plugins.trust.loaded_hash().map(str::to_string));
        match loaded {
            Some(loaded) => {
                if loaded.is_none() || loaded.as_deref() != trust.loaded_hash() {
                    return Err(anyhow!(
                        "the files changed again: review and run /trust again"
                    ));
                }
                trust.acknowledge(&store, &now).map_err(|e| anyhow!(e))?;
            }
            None => {
                trust.record(&store, &now).map_err(|e| anyhow!(e))?;
                trust.acknowledge(&store, &now).map_err(|e| anyhow!(e))?;
            }
        }
        tracing::info!(session_id, root = %trust.root().display(), "trusted the workspace");
        // A session in a turn is marked and reloads when the turn ends.
        let Some(engine) = self.vm_watch.engine() else {
            return self.reload_session(session_id, false).await;
        };
        // The workspace's other sessions load the project's code now too.
        engine.spawn_follow(Some(session_id.to_string()));
        Ok(engine
            .reload_session_serialized(session_id, false)
            .await?
            .unwrap_or_else(|| {
                vec![ServerEvent::MessageAdded {
                    message: TranscriptMessage::system_text(
                        "trusted: a turn is running, so the project code loads when the turn ends",
                    ),
                }]
            }))
    }
}

impl Engine {
    /// Tell the session's hooks that its provider, model or effort changed.
    /// `slots` is the provider selection before and after, when it changed;
    /// `effort` is the effort before and after, when it changed. What does not
    /// change is read from the session as it is.
    pub(crate) async fn announce_model_changed(
        &self,
        session_id: &str,
        slots: Option<(ProviderSlotRef, ProviderSlotRef)>,
        effort: Option<(Option<ReasoningEffort>, Option<ReasoningEffort>)>,
    ) {
        let Some(runtime) = self.get_runtime(session_id).await else {
            return;
        };
        let (from_slot, to_slot) = match slots {
            Some(pair) => pair,
            None => {
                let (provider, model) = self.session_selection(session_id).await;
                let now = ProviderSlotRef { provider, model };
                (now.clone(), now)
            }
        };
        let (from_effort, to_effort) = effort.unwrap_or_else(|| {
            let current = self.session_effort_now(session_id);
            (current, current)
        });
        runtime
            .hooks
            .model_changed(&model_changed_ctx(
                session_id,
                (from_slot, from_effort),
                (to_slot, to_effort),
            ))
            .await;
    }

    /// The session's own reasoning effort, when it can be read without
    /// waiting for a turn in flight.
    /// [`Self::session_effort_now`] telling "not readable now" (`None`) from
    /// "the session chose none" (`Some(None)`).
    pub(crate) fn session_choice_now(&self, session_id: &str) -> Option<Option<ReasoningEffort>> {
        let registry = self.sessions.try_records()?;
        let handle = registry.get(session_id)?;
        let sess = handle.try_lock().ok()?;
        Some(sess.reasoning_effort)
    }

    fn session_effort_now(&self, session_id: &str) -> Option<ReasoningEffort> {
        let registry = self.sessions.try_records()?;
        let handle = registry.get(session_id)?;
        let sess = handle.try_lock().ok()?;
        sess.reasoning_effort
    }
}

/// What the model-changed hook is told: the provider, model and effort
/// before and after.
fn model_changed_ctx(
    session_id: &str,
    from: (ProviderSlotRef, Option<ReasoningEffort>),
    to: (ProviderSlotRef, Option<ReasoningEffort>),
) -> ModelChangedCtx {
    let model_ref = |(slot, effort): (ProviderSlotRef, Option<ReasoningEffort>)| ModelRef {
        provider: slot.provider,
        model: slot.model,
        effort: effort.map(|effort| effort.to_string()),
    };
    ModelChangedCtx {
        session_id: session_id.to_string(),
        from: model_ref(from),
        to: model_ref(to),
        by: ModeChangeBy::User,
    }
}

/// A provider and model, as the model-changed hook is told them.
#[derive(Clone, Debug)]
pub(crate) struct ProviderSlotRef {
    pub(crate) provider: String,
    pub(crate) model: String,
}

/// What [`Engine::rebuild_runtime`] built, for the events a client is sent.
pub(crate) struct Rebuilt {
    mode: String,
    mode_stamp: rb_ipc::ModeStamp,
    config_paths: Vec<String>,
    /// The session's clients were asked to trust the workspace, so the
    /// notice that says so is left out.
    trust_asked: bool,
    plugins: Arc<SessionPlugins>,
    plugin_errors: Vec<crate::script::entries::EntryFailure>,
    config_errors: Vec<crate::ConfigError>,
    /// The mode the session wants lacks its reviewer, newly so.
    unavailable: Option<ServerEvent>,
}

impl Rebuilt {
    /// The events that tell a client of the fresh runtime: its mode and
    /// config, its commands (the roster `commands` was listed from the
    /// fresh runtime) and its plugins.
    pub(crate) fn events(&self, session_id: &str, commands: ServerEvent) -> Vec<ServerEvent> {
        vec![
            ServerEvent::PermissionsReloaded {
                session_id: session_id.to_string(),
                mode: self.mode.clone(),
                mode_stamp: Some(self.mode_stamp.clone()),
                config_paths: self.config_paths.clone(),
            },
            commands,
            ServerEvent::PluginList {
                session_id: Some(session_id.to_string()),
                plugins: self.plugins.set.infos(),
            },
        ]
    }

    /// The events of a reload no one asked for, such as one a saved setting
    /// caused when nothing else changed: the mode the session runs in now,
    /// with no "config reloaded" answer.
    pub(crate) fn quiet_events(&self, session_id: &str) -> Vec<ServerEvent> {
        // Only what a saved setting changes: the mode, and the card when the
        // mode the session wants still cannot run. The files' notices were
        // told when they loaded, and the lists did not change.
        let mut events = vec![ServerEvent::PermissionModeChanged {
            mode: self.mode.clone(),
            session_id: Some(session_id.to_string()),
            mode_stamp: Some(self.mode_stamp.clone()),
        }];
        events.extend(self.unavailable.clone());
        events
    }

    /// The system messages that follow the events: what the workspace trust
    /// says of the plugin directories and the plugins that failed to load.
    pub(crate) fn notices(&self) -> Vec<ServerEvent> {
        let trust = self
            .plugins
            .trust
            .notice(&self.plugins.dirs)
            .filter(|_| !self.trust_asked);
        let config = (!self.config_errors.is_empty())
            .then(|| crate::session_ops::format_config_errors(&self.config_errors));
        let errors = crate::session_ops::format_plugin_errors(&self.plugin_errors);
        trust
            .into_iter()
            .chain(config)
            .chain(errors)
            .map(|notice| ServerEvent::MessageAdded {
                message: TranscriptMessage::system_text(notice),
            })
            .chain(self.unavailable.clone())
            .collect()
    }
}

/// What a mode switch saves as the session's choice.
enum Saved {
    /// Nothing: a start mode, which the saved choice outranks.
    Nothing,
    /// The mode switched to: the user chose it.
    Mode,
    /// Another mode, which the session keeps wanting (`lost_mode`) while it
    /// runs the one switched to.
    Wanted(String),
}

/// Refuse `mode` when its reviewer names no provider or model: nothing picks
/// one the user did not name, so the mode does not run.
pub(crate) fn reviewer_named(runtime: &SessionRuntime, mode: &str) -> Result<()> {
    let missing = runtime.engine.reviewer_missing(mode);
    if missing.is_empty() {
        return Ok(());
    }
    Err(crate::Refusal::new(
        rb_ipc::ErrorCode::ReviewerNotConfigured,
        format!(
            "permission mode {mode} needs a reviewer: its {} {} not set. Name them in \
             /settings, or in init.lua with rb.opt.permissions = {{ modes = {{ {mode} = {{ \
             reviewer = {{ provider = \"...\", model = \"...\" }} }} }} }}",
            missing.join(" and "),
            if missing.len() == 1 { "is" } else { "are" },
        ),
    )
    .into())
}

/// The error for a mode no registered mode matches. It names the file that
/// stopped the load, when one did: that file most likely held the
/// registration.
pub(crate) fn lost_mode_error(
    errors: &[crate::ConfigError],
    mode: &str,
    fallback: &str,
    verb: &str,
) -> crate::ConfigError {
    let (path, cause) = match errors.first() {
        Some(first) => (
            first.path.clone(),
            format!(
                " The load of {} stopped: {}",
                first.path,
                first.message.lines().next().unwrap_or_default()
            ),
        ),
        None => ("permission mode".to_string(), String::new()),
    };
    crate::ConfigError {
        path,
        message: format!(
            "the session's mode '{mode}' is no longer registered. The session {verb} in \
             '{fallback}'.{cause}"
        ),
    }
}
