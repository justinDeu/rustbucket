//! Ordered lanes: requests that wait on something that outlives a request
//! run off the read loop, one at a time per session or for the teams.

use crate::*;

type LaneJob = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// Runs submitted jobs one at a time, in submission order, on its own task.
/// The worker exits once the lane is dropped and its queue is empty.
pub(crate) struct Lane {
    jobs: mpsc::UnboundedSender<LaneJob>,
}

impl Lane {
    /// A lane for one connection. A job that panics is reported on `conn_tx`
    /// as an `Error`, and its request gets an empty reply.
    pub(crate) fn new(conn_tx: &ConnTx) -> Self {
        let (jobs, mut queue) = mpsc::unbounded_channel::<LaneJob>();
        let conn_tx = conn_tx.clone();
        tokio::spawn(async move {
            while let Some(job) = queue.recv().await {
                // Spawned so a panicking job cannot take the lane down.
                if let Err(e) = tokio::spawn(job).await {
                    tracing::error!(error = %e, "request task failed");
                    push(
                        &conn_tx,
                        ServerEvent::Error {
                            message: format!("request failed: {e}"),
                            code: None,
                        },
                    );
                }
            }
        });
        Self { jobs }
    }

    pub(crate) fn submit(&self, job: impl std::future::Future<Output = ()> + Send + 'static) {
        let _ = self.jobs.send(Box::pin(job));
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum LaneKey {
    Session(String),
    /// What a client types into a session: admitted one at a time in the
    /// order sent, and never behind a request that waits for a turn (an
    /// attach, `/add-dir`), or a steer would wait as long as the turn.
    Input(String),
    Teams,
}

impl Handler {
    pub(crate) async fn attach(
        self,
        reply: ReplyTo,
        session_id: String,
        subscribe: Option<Option<u64>>,
    ) {
        // Snapshotting the transcript waits on the session lock, which the
        // agent loop holds for a whole turn.
        handle_attach(&self.app, reply, &self.attachments, session_id, subscribe).await;
    }

    pub(crate) async fn detach(self, reply: ReplyTo, session_id: String) {
        handle_detach(&self.app, reply, &self.attachments, session_id).await;
    }

    pub(crate) async fn close_session(self, reply: ReplyTo, session_id: String) {
        tracing::info!(session_id, "closing session");
        // The attachment and hold go with the session. A close that was
        // refused (a swap holds admission closed) leaves them: they still
        // hold the session.
        let closed = self.app.close_session(&session_id).await;
        if closed.is_ok() {
            self.forget(&session_id).await;
        }
        reply.result(closed);
    }

    pub(crate) async fn delete_session(self, reply: ReplyTo, session_id: String) {
        tracing::info!(session_id, "deleting session");
        // Delete closes an open session, so it stays behind any attach or
        // close already queued for the same id. A delete that was refused
        // leaves the attachment.
        let deleted = self.app.delete_session(&session_id).await;
        if deleted.is_ok() {
            self.forget(&session_id).await;
        }
        reply.result(deleted);
    }

    /// Forget this connection's attachment and hold of a session it closes
    /// or deletes. The close takes the bus, and both with it.
    async fn forget(&self, session_id: &str) {
        let mut attachments = self.attachments.lock().await;
        attachments.by_session.remove(session_id);
        attachments.owned_sessions.remove(session_id);
    }

    pub(crate) async fn list_commands(self, reply: ReplyTo, session_id: String) {
        tracing::info!(session_id, "listing commands");
        reply.result(
            self.app
                .list_commands(&session_id)
                .await
                .map(|list| vec![list]),
        );
    }

    pub(crate) async fn reload_permissions(self, reply: ReplyTo, session_id: String) {
        tracing::info!(session_id, "reloading config");
        let before = self.app.provider_usage_epoch();
        let result = self.app.reload_config(&session_id).await;
        if self.app.provider_usage_epoch() != before {
            self.app.broadcast_provider_usage_invalidation().await;
        }
        reply.result(result);
    }

    pub(crate) async fn get_settings(self, reply: ReplyTo, session_id: String, paths: Vec<String>) {
        reply.result(self.app.get_settings(&session_id, paths).await);
    }

    pub(crate) async fn set_settings(
        self,
        reply: ReplyTo,
        session_id: String,
        changes: Vec<rb_ipc::SettingChange>,
        paths: Vec<String>,
    ) {
        tracing::info!(session_id, changes = changes.len(), "saving settings");
        reply.result(self.app.set_settings(&session_id, changes, paths).await);
    }

    pub(crate) async fn trust_project(self, reply: ReplyTo, session_id: String) {
        tracing::info!(session_id, "trusting project config");
        reply.result(self.app.trust_project(&session_id).await);
    }

    pub(crate) async fn add_dir(self, reply: ReplyTo, session_id: String, path: String) {
        tracing::info!(session_id, path = %path, "adding workspace directory");
        reply.result(self.app.add_workspace_root(&session_id, &path).await);
    }

    pub(crate) async fn list_dirs(self, reply: ReplyTo, session_id: String) {
        tracing::info!(session_id, "listing workspace directories");
        let result = self
            .app
            .list_workspace_roots(&session_id)
            .await
            .map(|listing| vec![replies::workspace_roots(session_id, listing)]);
        reply.result(result);
    }

    pub(crate) async fn submit_input(
        self,
        reply: ReplyTo,
        diagrams: Option<rb_ipc::Diagrams>,
        session_id: String,
        submission: rb_engine::turns::Submission,
    ) {
        let Handler { app, attachments } = &self;
        let client_msg_id = submission.client_msg_id.clone();
        // The text stays out of the log line: it can be long, and a paste.
        tracing::info!(
            session_id,
            delivery = ?submission.delivery,
            client_msg_id,
            len = submission.content.len(),
            "submitting input"
        );
        let rejected = |message| ServerEvent::InputRejected {
            session_id: session_id.clone(),
            client_msg_id: client_msg_id.clone(),
            message,
        };
        // The engine says when the session is not live; a finished child
        // agent takes the message too, and runs again with it.
        if let Err(refusal) = require_input_authority(app, attachments, &session_id).await {
            return reply.event(rejected(refusal.to_string()));
        }
        let from = attachments.lock().await.client.clone();
        match app
            .submit_input_with_display(&session_id, &from, submission, diagrams)
            .await
        {
            Ok(admitted) => reply.event(admitted),
            Err(e) => reply.event(rejected(format!("{e:#}"))),
        }
    }

    pub(crate) async fn edit_queued(
        self,
        reply: ReplyTo,
        session_id: String,
        client_msg_id: String,
        content: String,
        mentions: Vec<rb_ipc::MentionPayload>,
        images: Vec<rb_ipc::ImageInput>,
    ) {
        tracing::info!(session_id, client_msg_id, "editing a queued message");
        if let Err(e) = require_input_authority(&self.app, &self.attachments, &session_id).await {
            return reply.refused(e);
        }
        match self
            .app
            .edit_queued(&session_id, &client_msg_id, content, mentions, images)
            .await
        {
            Ok(queue) => reply.event(queue),
            Err(e) => reply.refused(e),
        }
    }

    pub(crate) async fn remove_queued(
        self,
        reply: ReplyTo,
        session_id: String,
        client_msg_id: String,
    ) {
        tracing::info!(session_id, client_msg_id, "removing a queued message");
        if let Err(e) = require_input_authority(&self.app, &self.attachments, &session_id).await {
            return reply.refused(e);
        }
        match self.app.remove_queued(&session_id, &client_msg_id).await {
            Ok(removed) => reply.event(removed),
            Err(e) => reply.refused(e),
        }
    }

    pub(crate) async fn interrupt_for_queue(
        self,
        reply: ReplyTo,
        session_id: String,
        transition_id: Option<String>,
    ) {
        if let Err(e) = require_input_authority(&self.app, &self.attachments, &session_id).await {
            return reply.refused(e);
        }
        reply.result(
            self.app
                .interrupt_for_queue(&session_id, transition_id.as_deref())
                .await
                .map(|()| Vec::new()),
        );
    }

    pub(crate) async fn list_teams(self, reply: ReplyTo, session_id: Option<String>) {
        tracing::info!(session_id = ?session_id, "listing teams");
        let teams = self.app.list_teams(session_id.as_deref()).await;
        reply.result(Ok(vec![ServerEvent::TeamList { teams }]));
    }

    pub(crate) async fn create_team_from_template(
        self,
        reply: ReplyTo,
        session_id: String,
        template: String,
        name: Option<String>,
        task: Option<String>,
    ) {
        tracing::info!(
            session_id, template = %template, name = ?name, has_task = task.is_some(),
            "creating team from template"
        );
        let result = self
            .app
            .create_team_from_template(session_id, template, name, task)
            .await;
        reply.result(result);
    }

    pub(crate) async fn add_team_member(
        self,
        reply: ReplyTo,
        team_id: String,
        member: rb_ipc::TeamMemberSpec,
    ) {
        tracing::info!(team_id, agent = %member.agent, "adding team member");
        reply.result(self.app.add_team_member(team_id, member).await);
    }

    pub(crate) async fn drop_team_member(
        self,
        reply: ReplyTo,
        team_id: String,
        member: String,
        preserve_context: bool,
    ) {
        tracing::info!(team_id, member, preserve_context, "dropping team member");
        reply.result(
            self.app
                .drop_team_member(team_id, member, preserve_context)
                .await,
        );
    }

    pub(crate) async fn assign_team_member(
        self,
        reply: ReplyTo,
        team_id: String,
        member: String,
        task: String,
    ) {
        tracing::info!(
            team_id,
            member,
            task_len = task.len(),
            "assigning team member"
        );
        let result = self.app.assign_team_member(team_id, member, task).await;
        reply.result(result);
    }

    pub(crate) async fn send_team_message(
        self,
        reply: ReplyTo,
        team_id: String,
        to: rb_ipc::TeamMessageRecipient,
        kind: rb_ipc::TeamMessageKindSpec,
        body: String,
    ) {
        tracing::info!(team_id, body_len = body.len(), "sending team message");
        reply.result(self.app.send_team_message(team_id, to, kind, body).await);
    }
}
