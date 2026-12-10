//! Held tool calls: the pending approvals, the answer to a batch, and the
//! standing allow rules.

pub(crate) mod standalone;

use crate::*;

/// Result body for a call in a batch the user did not approve in full: the
/// call itself was approved or auto-allowed, but batches run all or nothing.
const BATCH_NOT_APPROVED_TOOL_RESULT: &str =
    "Tool call cancelled: another tool call in the same batch was not approved. It did not run.";

/// Result body for a call that needed approval when the approval response
/// carried no decision for it.
const UNDECIDED_TOOL_RESULT: &str =
    "Tool call not approved: the approval response carried no decision for it. It did not run.";

/// Result body for a call the user denied, with their reason when they gave
/// one. The reason is the user's own words, so the model can adapt to it.
pub(crate) fn denied_tool_result(reason: Option<&str>) -> String {
    match reason.map(str::trim).filter(|reason| !reason.is_empty()) {
        // A client with no one to ask answers in the daemon's own words, so
        // the model reads one message however the denial came about.
        Some(reason) if reason.starts_with(rb_schema::approval::NO_APPROVER_PREFIX) => {
            reason.to_string()
        }
        Some(reason) => format!("Tool call denied by the user. It did not run. Reason: {reason}"),
        None => "Tool call denied by the user. It did not run.".to_string(),
    }
}

impl Engine {
    /// Remove and return every approval `session_id` is waiting on, as
    /// `(approval_id, entry)` pairs.
    pub(crate) async fn take_pending_approvals(
        &self,
        session_id: &str,
    ) -> Vec<(String, PendingApproval)> {
        self.pending_approvals
            .lock()
            .await
            .extract_if(|_, pending| pending.session_id == session_id)
            .collect()
    }

    /// Drop the approval batch `session_id` is waiting on, if any: its
    /// pending approvals and the auto-allowed calls held with them. For a
    /// batch that can no longer be answered, because the session closed or
    /// the user sent a new message instead. Returns how many approvals
    /// were dropped.
    pub(crate) async fn void_pending_approvals(&self, session_id: &str) -> usize {
        let voided = self.take_pending_approvals(session_id).await.len();
        self.team_runtime.held_tools.lock().await.remove(session_id);
        voided
    }

    /// Answer the batch `session_id` is waiting on and, when every call in
    /// it was approved, run them and the rest of the turn. A batch that is
    /// not approved in full runs nothing. It ends the turn, unless a denial
    /// carries the user's reason and asks the turn to go on: the model then
    /// reads the results and answers. Returns the
    /// approval request the turn paused on again, if it did, for the caller
    /// to announce once the turn slot is free.
    pub async fn handle_batch_approval(
        self: Arc<Self>,
        session_id: &str,
        decisions: std::collections::HashMap<String, ApprovalDecision>,
        held_allow: Vec<HeldCall>,
        sink: UnboundedSender<ServerEvent>,
        cancel_token: CancellationToken,
    ) -> Result<Option<ServerEvent>> {
        self.handle_batch_approval_in(
            session_id,
            decisions,
            held_allow,
            sink,
            cancel_token,
            TurnMeta::default(),
        )
        .await
    }

    /// [`Engine::handle_batch_approval`] as the turn `turn`, whose id the
    /// hooks are told. The turn's `max_continuations` comes from the config.
    pub async fn handle_batch_approval_in(
        self: Arc<Self>,
        session_id: &str,
        decisions: std::collections::HashMap<String, ApprovalDecision>,
        held_allow: Vec<HeldCall>,
        sink: UnboundedSender<ServerEvent>,
        cancel_token: CancellationToken,
        mut turn: TurnMeta,
    ) -> Result<Option<ServerEvent>> {
        // The answer finishes work a swap's drain waits for, so it is
        // admitted while the drain runs.
        let _operation = self.admit_operation()?;
        let context = self.resolve_turn_context(session_id).await?;
        let mut setup = self.lead_turn_setup(&context, session_id, cancel_token);
        turn.max_continuations = context.max_continuations;

        // An edit the user made is checked before anything is taken: a bad
        // one leaves the batch waiting, so the client can answer again.
        let edits = self.checked_edits(session_id, &decisions).await?;

        // The response settles the session's whole pending batch. Batches
        // are atomic, so take every approval the session is waiting on, not
        // only the ids the client named: one left behind could never be
        // answered.
        let batch = self.take_pending_approvals(session_id).await;
        if batch.is_empty() {
            return Err(anyhow!(
                "no tool approval is pending for this session: it was already answered, \
                 or the session moved on"
            ));
        }
        // The continuation is the same user turn to the hooks: the id and
        // origin of the turn that paused. The session bus keeps its own id
        // for this run's events.
        if let Some(paused) = batch.iter().find_map(|(_, pending)| pending.turn.as_ref()) {
            turn.turn_id = paused.turn_id.clone();
            turn.origin = paused.origin;
        }
        let options = self.lead_turn_options(session_id, &context, turn.clone());
        let TurnContext {
            session,
            backend,
            permission_engine,
            hooks,
            log,
            cwd,
            ..
        } = context;

        hooks
            .approval_resolved(&ApprovalResolvedCtx {
                session_id: session_id.to_string(),
                items: batch
                    .iter()
                    .map(|(approval_id, pending)| {
                        let decision = decisions.get(approval_id);
                        ApprovalResolvedItem {
                            tool_use_id: pending.tool_use_id.clone(),
                            decision: if decision.is_some_and(|dec| dec.approved) {
                                "approved"
                            } else {
                                "denied"
                            }
                            .to_string(),
                            scope: match decision.map(|dec| dec.scope) {
                                Some(ApprovalScope::Session) => "session",
                                Some(ApprovalScope::Project) => "project",
                                _ => "once",
                            }
                            .to_string(),
                        }
                    })
                    .collect(),
            })
            .await;

        let all_approved = batch
            .iter()
            .all(|(approval_id, _)| decisions.get(approval_id).is_some_and(|dec| dec.approved));

        if !all_approved {
            // The turn's hooks run in its scope while the batch is settled.
            let scope = rb_agent::hooks::TurnScope::open(hooks.clone(), session_id, &setup.cancel);
            // Nothing in the batch runs. Every call the turn paused on gets
            // a result saying why, so the transcript stays valid and the
            // model can adapt.
            let mut sess = session.lock().await;
            for call in open_tool_calls(&sess.messages) {
                let entry = batch
                    .iter()
                    .find(|(_, pending)| pending.tool_use_id == call.id);
                let decision = entry.map(|(approval_id, _)| decisions.get(approval_id));
                let output = match decision {
                    // A call refused over a directory outside the workspace
                    // tells the model that, and how the user can open it.
                    Some(Some(dec)) if !dec.approved => match entry {
                        Some((_, pending)) if !pending.scope.is_empty() => {
                            rb_agent::path_scope::declined(&pending.scope, dec.reason.as_deref())
                        }
                        _ => denied_tool_result(dec.reason.as_deref()),
                    },
                    Some(None) => UNDECIDED_TOOL_RESULT.to_string(),
                    // Approved, or auto-allowed and held with the batch.
                    _ => BATCH_NOT_APPROVED_TOOL_RESULT.to_string(),
                };
                record_tool_outcome(
                    &mut sess,
                    log.as_ref(),
                    &EventSink::from(sink.clone()).with_hooks(hooks.clone()),
                    &call.id,
                    &call.name,
                    &call.input,
                    output,
                    true,
                )
                .await?;
            }
            drop(sess);

            // A denial the user wrote words for, and asked the turn to go on
            // with, hands the model those results: its next request reads
            // them. The loop ends the turn through its own scope and hooks.
            let continues = batch.iter().any(|(approval_id, _)| {
                decisions
                    .get(approval_id)
                    .is_some_and(ApprovalDecision::continues_turn)
            });
            if continues {
                drop(scope);
                let outcome = backend
                    .run(
                        &setup,
                        &mut *session.lock().await,
                        log.as_ref(),
                        sink.into(),
                        TurnInput::Continue,
                        options,
                    )
                    .await?;
                return Ok(self.record_turn_outcome(session_id, outcome).await);
            }

            // The turn ends here, so its hooks hear of it. What they return
            // is no use: nothing is left to continue.
            hooks
                .turn_complete(&TurnEndCtx {
                    session_id: session_id.to_string(),
                    turn_id: turn.turn_id.clone(),
                    stop_reason: "denied".to_string(),
                    origin: turn.origin,
                    continuations: 0,
                    error: None,
                    cwd: cwd.to_string_lossy().into_owned(),
                })
                .await;
            // Signal turn-end so the client resets its streaming state
            // (waiting / tools_executing); otherwise is_agent_running()
            // stays true and Esc keeps cancelling instead of entering
            // transcript navigation mode.
            let _ = sink.send(ServerEvent::TurnCancelled {
                session_id: session_id.to_string(),
            });
            drop(scope);
            return Ok(None);
        }

        // A comment on an approval is the user's words about a call they let
        // run. It joins the turn as a steer, so the model reads it right
        // after the results of the batch.
        for (approval_id, _) in &batch {
            // A plan answered with a choice carries its feedback as the
            // call's own result.
            let comment = decisions
                .get(approval_id)
                .filter(|decision| decision.choice.is_none())
                .and_then(|decision| decision.reason.as_deref())
                .map(str::trim)
                .filter(|comment| !comment.is_empty());
            let Some(comment) = comment else { continue };
            let submission = crate::turns::Submission {
                content: comment.to_string(),
                mentions: Vec::new(),
                images: Vec::new(),
                delivery: rb_ipc::Delivery::Steer,
                client_msg_id: format!("approval:{approval_id}"),
            };
            if let Err(e) = self.submit_input(session_id, "approval", submission).await {
                tracing::warn!(session_id, error = %e, "an approval's comment was not delivered");
            }
        }

        // The inputs the user edited, by call. The calls run with them.
        let edited: HashMap<String, EditedInput> = batch
            .iter()
            .filter_map(|(approval_id, pending)| {
                let edit = edits.get(approval_id)?;
                Some((pending.tool_use_id.clone(), edit.clone()))
            })
            .collect();

        // A plan the user approved changes the mode or starts a fresh
        // session before the call that carries the answer runs. The rest of
        // the turn is judged in the mode it ends up in.
        let settlement = self
            .settle_plan_answers(session_id, &session, &batch, &decisions, &edited, &sink)
            .await?;
        if let Some(mode) = settlement.mode {
            setup.mode = mode;
        }

        // Approved items that carry a session/persist scope become standing
        // allow rules, and open the directories they reached into. A rule
        // made from an edited call covers what the user saw and approved.
        // An answer that names no breadth takes the pattern the card offered.
        let answers: Vec<(PendingApproval, ApprovalScope, GrantBreadth)> = batch
            .iter()
            .filter_map(|(approval_id, pending)| {
                let decision = decisions.get(approval_id)?;
                let scope = decision.scope;
                let grant = decision.grant.unwrap_or(GrantBreadth::Prefix);
                let mut pending = pending.clone();
                if let Some(edit) = edited.get(&pending.tool_use_id) {
                    pending.args = edit.input.clone();
                }
                (scope != ApprovalScope::Once).then_some((pending, scope, grant))
            })
            .collect();

        // The calls the loop may now run: the approved ones plus the
        // auto-allowed calls held with them. It runs them through the same
        // path as any other tool call, before its first provider request.
        let approved_tool_use_ids: Vec<String> = batch
            .iter()
            .map(|(_, pending)| pending.tool_use_id.clone())
            .chain(held_allow.iter().map(|held| held.info.tool_use_id.clone()))
            .collect();
        // What the permission layer settled for each of them outside the
        // workspace. The run opens those directories and no others.
        let approved_scope: HashMap<String, Vec<ScopeNeed>> = batch
            .iter()
            .map(|(_, pending)| (pending.tool_use_id.clone(), pending.settled.clone()))
            .chain(
                held_allow
                    .iter()
                    .map(|held| (held.info.tool_use_id.clone(), held.settled.clone())),
            )
            .filter(|(_, settled)| !settled.is_empty())
            .collect();

        // Rules go in before the loop resumes, so each is in place for the
        // next call the model makes.
        self.apply_answers(
            session_id,
            &session,
            &permission_engine,
            &answers,
            &cwd,
            &sink,
        )
        .await;

        let outcome = backend
            .run(
                &setup,
                &mut *session.lock().await,
                log.as_ref(),
                sink.into(),
                TurnInput::Approved {
                    tool_use_ids: approved_tool_use_ids,
                    held: held_allow.clone(),
                    held_policy_key: held_allow.first().map(|call| call.policy_key.clone()),
                    settled: approved_scope,
                    edited,
                    end_turn: settlement.end_turn,
                },
                options,
            )
            .await?;
        Ok(self.record_turn_outcome(session_id, outcome).await)
    }

    /// What answers of "for the session" and "for the project" change: a
    /// standing allow for the tool, and the directories the call reached into
    /// become roots of the session. Each answer names how broad its allow is;
    /// a client that predates pattern grants is narrowed to the pattern the
    /// card offered.
    pub(crate) async fn apply_answers(
        &self,
        session_id: &str,
        session: &SessionHandle,
        permission_engine: &PermissionEngine,
        answers: &[(PendingApproval, ApprovalScope, GrantBreadth)],
        cwd: &std::path::Path,
        sink: &UnboundedSender<ServerEvent>,
    ) {
        // An answer for the project needs a project: that of the directory
        // the call ran in. A session with no working directory has none: its
        // answer holds for the session.
        let project = Self::key_of_dir(cwd);
        let mut directory_grants: Vec<(ScopeNeed, ApprovalScope)> = Vec::new();
        for (pending, scope, grant) in answers {
            // A rule of the config or a checkpoint asked: the answer approves
            // this call alone.
            if !pending.standing {
                continue;
            }
            let scope = match scope {
                ApprovalScope::Project if project.is_none() => &ApprovalScope::Session,
                scope => scope,
            };
            directory_grants.extend(pending.scope.iter().map(|need| (need.clone(), *scope)));
            // An approval that only settled a directory says nothing about
            // the tool, so it adds no rule for it. A plan is answered anew
            // each time: no answer to one approves the next.
            if (!pending.tool_asked && !pending.scope.is_empty())
                || pending.tool_name == crate::modes::exit_plan::EXIT_PLAN_TOOL
            {
                continue;
            }
            let source = match scope {
                ApprovalScope::Session => AllowSource::Session,
                ApprovalScope::Project => AllowSource::Project,
                ApprovalScope::Once => unreachable!(),
            };
            let rule = PermissionEngine::synthesize_allow_rule(
                &ToolName::from_str(&pending.tool_name),
                &pending.args,
                cwd,
                source,
                *grant,
            );
            permission_engine.add_standing(source, rule.clone());

            if *scope == ApprovalScope::Project
                && let Some(key) = &project
                && let Err(e) = self.persist_allow_rule_in(key, &rule).await
            {
                tracing::warn!(error = %e, "failed to persist allow rule");
            }
        }
        self.grant_directories(
            session_id,
            session,
            permission_engine,
            &directory_grants,
            sink,
        )
        .await;
    }

    /// The edits among `decisions` for the approvals `session_id` waits on,
    /// by approval id. An edit that is not allowed fails the whole answer,
    /// and the batch stays pending.
    async fn checked_edits(
        &self,
        session_id: &str,
        decisions: &HashMap<String, ApprovalDecision>,
    ) -> Result<HashMap<String, EditedInput>> {
        let pending = self.pending_approvals.lock().await;
        let mut edits = HashMap::new();
        for (approval_id, entry) in pending.iter().filter(|(_, p)| p.session_id == session_id) {
            let Some(decision) = decisions.get(approval_id).filter(|d| d.approved) else {
                continue;
            };
            let Some(input) = &decision.input else {
                continue;
            };
            let edit = check_edit(&entry.tool_name, &entry.args, input)
                .map_err(|why| anyhow!("the edited {} call was refused: {why}", entry.tool_name))?;
            edits.insert(approval_id.clone(), edit);
        }
        Ok(edits)
    }

    /// Record what a top-level turn of `session_id` left waiting: its asks as
    /// pending approvals and its held calls for the continuation. Returns the
    /// `BatchApprovalRequested` event to announce, or `None` when the turn
    /// did not pause.
    pub(crate) async fn record_turn_outcome(
        &self,
        session_id: &str,
        outcome: TurnOutcome,
    ) -> Option<ServerEvent> {
        let TurnOutcome::AwaitingApproval { asks, held } = outcome else {
            return None;
        };
        let event = self.register_asks(session_id, asks, &held).await;
        // Replace whatever an earlier batch left behind, even with nothing:
        // held tools from a batch that was never answered must not run when
        // a later one is approved.
        let mut held_tools = self.team_runtime.held_tools.lock().await;
        if held.is_empty() {
            held_tools.remove(session_id);
        } else {
            held_tools.insert(session_id.to_string(), held);
        }
        Some(event)
    }

    /// Register a paused turn's asks as pending approvals of `session_id` and
    /// build the event that puts them, and the calls held with them, in
    /// front of the user.
    pub(crate) async fn register_asks(
        &self,
        session_id: &str,
        asks: Vec<AskCall>,
        held: &[HeldCall],
    ) -> ServerEvent {
        self.save_asked_plans(session_id, &asks).await;
        let announced: Vec<(String, rb_ipc::BatchApprovalItem)> = asks
            .iter()
            .map(|ask| (ask.pending.tool_use_id.clone(), ask.item.clone()))
            .collect();
        let mut items = Vec::with_capacity(asks.len());
        let mut pending_approvals = self.pending_approvals.lock().await;
        for AskCall { item, pending } in asks {
            pending_approvals.insert(item.approval_id.clone(), pending);
            items.push(item);
        }
        self.announce_approval_pending(session_id, &announced).await;
        ServerEvent::BatchApprovalRequested {
            session_id: session_id.to_string(),
            items,
            held_allow: held.iter().map(|call| call.info.clone()).collect(),
        }
    }

    /// The `projects` key for a session working directory: its project root,
    /// or the directory itself under a `.rustbucket` in the home directory.
    /// A relative or placeholder directory (`default`, `.`) is its own key,
    /// because there is no tree to look in.
    fn project_key(cwd: &str) -> String {
        let path = std::path::Path::new(cwd);
        if path.is_absolute() {
            crate::config::project_state_key(path)
                .to_string_lossy()
                .into_owned()
        } else {
            cwd.to_string()
        }
    }

    /// The `projects` key of the project of `dir`: `None` for a directory
    /// that is not absolute, which is no project.
    pub(crate) fn key_of_dir(dir: &std::path::Path) -> Option<String> {
        dir.is_absolute()
            .then(|| Self::project_key(&dir.to_string_lossy()))
    }

    /// The `projects` key of the session's project, from the working
    /// directory its runtime opened in, else its record (waiting for it).
    /// `None` for a session with no absolute working directory.
    pub(crate) async fn session_project_key(&self, session_id: &str) -> Option<String> {
        let from_runtime = self
            .get_runtime(session_id)
            .await
            .and_then(|runtime| runtime.working_dir.clone());
        let cwd = match from_runtime {
            Some(cwd) => cwd,
            None => {
                let record = self.get_session(session_id).await?;
                record.lock().await.working_dir.clone()?
            }
        };
        Self::key_of_dir(std::path::Path::new(&cwd))
    }

    /// Persist an allow rule to the entry of the session's project in
    /// `state.json` (`projects.<project root>.permission_rules`). A session
    /// with no project keeps nothing: there is no answer for every project.
    #[cfg(test)]
    pub(crate) async fn persist_allow_rule(
        &self,
        session_id: &str,
        rule: &PermissionRule,
    ) -> Result<()> {
        let Some(key) = self.session_project_key(session_id).await else {
            return Err(anyhow!(
                "the session has no project to keep the answer under"
            ));
        };
        self.persist_allow_rule_in(&key, rule).await
    }

    /// Persist an allow rule under the project `key` of `state.json`.
    pub(crate) async fn persist_allow_rule_in(
        &self,
        key: &str,
        rule: &PermissionRule,
    ) -> Result<()> {
        let key = key.to_string();
        let rule_json = serde_json::to_value(rule)?;
        let file = rb_store::JsonFile::at(&self.paths.state_path, rb_store::layout::STATE_FILE);
        let at = key.clone();
        // The file lock can wait on another process: not on a runtime thread.
        tokio::task::spawn_blocking(move || {
            file.change_at(
                &[
                    rb_store::layout::PROJECTS,
                    &at,
                    rb_store::layout::PROJECT_PERMISSION_RULES,
                ],
                |rules: &mut Vec<serde_json::Value>| {
                    // Avoid duplicates: check if an equivalent rule already exists.
                    let is_dup = rules.iter().any(|existing| {
                        existing.get("matcher") == rule_json.get("matcher")
                            && existing.get("effect") == rule_json.get("effect")
                    });
                    if !is_dup {
                        rules.push(rule_json);
                    }
                },
            )
        })
        .await??;
        tracing::info!(project = %key, "persisted allow rule");
        Ok(())
    }

    /// Load persisted allow rules for a project into the engine's session
    /// rules. Called during open_session.
    pub(crate) async fn load_persisted_rules(&self, engine: &PermissionEngine, cwd: &str) {
        let key = Self::project_key(cwd);
        // Rules the one-time move could not place wait under the hash of the
        // directory they were given in. This session knows that directory.
        crate::config::migrate::claim_unknown_rules(&self.paths.state_path, cwd, &key);

        let rules: Vec<serde_json::Value> =
            rb_store::JsonFile::at(&self.paths.state_path, rb_store::layout::STATE_FILE).read_at(
                &[
                    rb_store::layout::PROJECTS,
                    &key,
                    rb_store::layout::PROJECT_PERMISSION_RULES,
                ],
            );
        // A directory that is not absolute is no project: what an earlier
        // build kept under such a key (`default`, `.`) applies nowhere.
        if !std::path::Path::new(cwd).is_absolute() {
            return;
        }
        for rule_val in rules {
            match serde_json::from_value::<PermissionRule>(rule_val) {
                Ok(rule) => engine.add_standing(AllowSource::Project, rule),
                Err(e) => {
                    tracing::debug!(error = %e, "skipping malformed persisted rule");
                }
            }
        }

        tracing::debug!(cwd, project = %key, "loaded persisted allow rules");
    }

    /// Every rule in effect for `session_id`, as `/permissions` lists it:
    /// `{ mode, default, rules }`, the rows of
    /// `rb_tools::permissions::view::rule_rows`.
    pub async fn permission_rules(&self, session_id: &str) -> Result<serde_json::Value> {
        let runtime = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        let mode = runtime.mode_now();
        let legacy: Vec<PermissionRule> = self
            .legacy_answers()
            .into_iter()
            .map(|(_, rule)| rule)
            .collect();
        let standing = runtime.engine.list_standing_allows();
        let registry = runtime
            .engine
            .registry()
            .lock()
            .map_err(|_| anyhow!("permission registry mutex poisoned"))?;
        let default = registry
            .mode(&mode)
            .map(|mode| mode.default_effect)
            .unwrap_or(rb_tools::permissions::PermissionEffect::Ask);
        let rows = rb_tools::permissions::view::rule_rows(&registry, &mode, &standing, &legacy);
        Ok(serde_json::json!({
            "mode": mode,
            "default": default,
            "rules": rows,
        }))
    }

    /// Drop the card answer `id` of `session_id`: from the session, and from
    /// `state.json` when it is kept there (an answer for the project, or one
    /// an earlier build kept under no project). Returns whether there was
    /// one. A rule written in Lua is not dropped here: the user edits the
    /// file.
    pub async fn prune_permission_rule(&self, session_id: &str, id: &str) -> Result<bool> {
        let runtime = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        // The key first: the answer leaves the session only once it is
        // known where its record is.
        let project = self.session_project_key(session_id).await;
        let keys: Vec<String> = match runtime.engine.remove_standing(id) {
            Some((AllowSource::Session, _)) => return Ok(true),
            Some((AllowSource::Project, _)) => project.into_iter().collect(),
            None => self
                .legacy_answers()
                .into_iter()
                .filter(|(_, rule)| rule.id == id)
                .map(|(key, _)| key)
                .collect(),
        };
        if keys.is_empty() {
            return Ok(false);
        }
        let file = rb_store::JsonFile::at(&self.paths.state_path, rb_store::layout::STATE_FILE);
        let id = id.to_string();
        // The file lock can wait on another process: not on a runtime thread.
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            for key in keys {
                file.change_at(
                    &[
                        rb_store::layout::PROJECTS,
                        &key,
                        rb_store::layout::PROJECT_PERMISSION_RULES,
                    ],
                    |rules: &mut Vec<serde_json::Value>| {
                        rules.retain(|rule| rule.get("id").and_then(|v| v.as_str()) != Some(&id));
                    },
                )?;
            }
            Ok(())
        })
        .await??;
        Ok(true)
    }

    /// The answers "for good" an earlier build kept in `state.json` under a
    /// key that is no project (`projects.default`, written by a session
    /// without a working directory), with their key. No session loads them:
    /// `/permissions` lists them to prune or to copy into `init.lua`. A key
    /// waiting for its directory (`unknown:<hash>`) is not one of them: the
    /// first session there claims it.
    fn legacy_answers(&self) -> Vec<(String, PermissionRule)> {
        let projects: std::collections::BTreeMap<String, serde_json::Value> =
            rb_store::JsonFile::at(&self.paths.state_path, rb_store::layout::STATE_FILE)
                .read_at(&[rb_store::layout::PROJECTS]);
        projects
            .into_iter()
            .filter(|(key, _)| {
                !std::path::Path::new(key).is_absolute()
                    && !key.starts_with(rb_store::layout::UNKNOWN_PROJECT_PREFIX)
            })
            .flat_map(|(key, project)| {
                let rules = project
                    .get(rb_store::layout::PROJECT_PERMISSION_RULES)
                    .and_then(|rules| rules.as_array().cloned())
                    .unwrap_or_default();
                rules
                    .into_iter()
                    .filter_map(|rule| serde_json::from_value::<PermissionRule>(rule).ok())
                    .map(move |rule| (key.clone(), rule))
            })
            .collect()
    }
}

#[cfg(test)]
mod denial_wording_tests {
    use super::*;
    use rb_schema::approval::no_approver_message;

    // A headless client that is asked anyway answers with the daemon's own
    // no-approver message. The model must read that and not "denied by the
    // user" wrapped around it.
    #[test]
    fn a_no_approver_denial_is_one_message() {
        let message = no_approver_message(Some("shell command requires approval"));
        assert_eq!(denied_tool_result(Some(&message)), message);
    }

    #[test]
    fn a_users_reason_stays_theirs() {
        assert_eq!(
            denied_tool_result(Some("too risky")),
            "Tool call denied by the user. It did not run. Reason: too risky"
        );
    }
}
