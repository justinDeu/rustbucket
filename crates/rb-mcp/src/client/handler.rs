//! What rustbucket answers when a server asks or tells it something:
//! roots, elicitation, progress, list changes, log messages.

// Roots and logging are deprecated in 2026-07-28 and still used by servers
// of the older revision, which is most of them.
#![allow(deprecated)]

use super::server::Server;
use rb_tools::live_output::{DeltaSink, LiveDelta};
use rmcp::ClientHandler;
use rmcp::model::{
    ClientConfig, ElicitRequestParams, ElicitResult, ElicitationAction, ErrorData, ListRootsResult,
    LoggingMessageNotificationParam, ProgressNotificationParam, ProgressToken, Root,
};
use rmcp::service::{NotificationContext, RequestContext, RoleClient};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::Notify;

/// Where a call's progress goes: its live output, and the timer it resets.
pub(crate) struct ProgressSlot {
    pub sink: Option<DeltaSink>,
    pub reset: Arc<Notify>,
}

/// The state a handler shares with its server. One per server, kept across
/// reconnects.
pub(crate) struct HandlerState {
    pub server: Weak<Server>,
    /// The session's directories, answered to `roots/list` (deprecated in
    /// the spec, but the reference filesystem server refuses to start
    /// without roots or arguments).
    pub roots: Vec<PathBuf>,
    progress: Mutex<HashMap<String, ProgressSlot>>,
}

impl HandlerState {
    pub fn new(server: Weak<Server>, roots: Vec<PathBuf>) -> Self {
        Self {
            server,
            roots,
            progress: Mutex::new(HashMap::new()),
        }
    }

    /// Route progress for `token` to `slot` until the guard drops.
    pub fn register(self: &Arc<Self>, token: &ProgressToken, slot: ProgressSlot) -> ProgressGuard {
        let key = token_key(token);
        self.progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone(), slot);
        ProgressGuard {
            state: self.clone(),
            key,
        }
    }

    fn progress(&self, params: &ProgressNotificationParam) {
        let progress = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = progress.get(&token_key(&params.progress_token)) else {
            return;
        };
        slot.reset.notify_one();
        if let Some(sink) = &slot.sink {
            let mut line = match params.total {
                Some(total) => format!("progress {}/{}", trim(params.progress), trim(total)),
                None => format!("progress {}", trim(params.progress)),
            };
            if let Some(message) = params.message.as_deref().filter(|m| !m.is_empty())
                && let Some(server) = self.server.upgrade()
            {
                // Progress text is a peer diagnostic too: credentials may be
                // echoed in encodings that literal secret replacement misses.
                line.push_str(": ");
                line.push_str(&server.diagnostic(message));
            }
            line.push('\n');
            sink(LiveDelta {
                text: line,
                skipped_bytes: 0,
            });
        }
    }

    /// The roots as `file://` URIs.
    pub fn root_list(&self) -> ListRootsResult {
        ListRootsResult::new(
            self.roots
                .iter()
                .map(|dir| {
                    let mut root = Root::new(format!("file://{}", dir.display()));
                    root.name = dir
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned());
                    root
                })
                .collect(),
        )
    }
}

/// Unregisters a call's progress slot.
pub(crate) struct ProgressGuard {
    state: Arc<HandlerState>,
    key: String,
}

impl Drop for ProgressGuard {
    fn drop(&mut self) {
        self.state
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

fn token_key(token: &ProgressToken) -> String {
    serde_json::to_string(&token.0).unwrap_or_default()
}

/// `3` for 3.0, `2.5` for 2.5.
fn trim(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// The client half rmcp drives.
#[derive(Clone)]
pub(crate) struct Handler {
    pub state: Arc<HandlerState>,
}

/// What rustbucket tells a server about itself: it answers roots, and it takes
/// elicitation requests in form and URL mode so a server reports them to it
/// rather than failing on its own. It declares no sampling: that would spend
/// the user's model budget on a server's behalf.
pub(crate) fn client_config() -> ClientConfig {
    serde_json::from_value(serde_json::json!({
        "protocolVersion": "2025-11-25",
        "capabilities": {
            "roots": {},
            "elicitation": {"form": {}, "url": {}},
        },
        "clientInfo": {"name": "rustbucket", "version": env!("CARGO_PKG_VERSION")},
    }))
    .expect("the client config is valid")
}

impl Handler {
    /// Put what a server asked to the user, through the host's elicitor.
    pub async fn elicit(&self, request: &ElicitRequestParams) -> ElicitResult {
        let Some(server) = self.state.server.upgrade() else {
            return ElicitResult::new(ElicitationAction::Decline);
        };
        let params = serde_json::to_value(request).unwrap_or_default();
        server.elicit(&params).await
    }
}

impl ClientHandler for Handler {
    fn get_info(&self) -> ClientConfig {
        client_config()
    }

    async fn list_roots(
        &self,
        _context: RequestContext<RoleClient>,
    ) -> Result<ListRootsResult, ErrorData> {
        Ok(self.state.root_list())
    }

    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, ErrorData> {
        Ok(self.elicit(&request).await)
    }

    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        self.state.progress(&params);
    }

    async fn on_logging_message(
        &self,
        params: LoggingMessageNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        if let Some(server) = self.state.server.upgrade() {
            let message = server.diagnostic_json(params.data).to_string();
            tracing::info!(target: "rustbucket::mcp", server = %server.spec.name, "log: {message}");
        }
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        if let Some(server) = self.state.server.upgrade() {
            server.list_changed();
        }
    }

    async fn on_prompt_list_changed(&self, _context: NotificationContext<RoleClient>) {
        if let Some(server) = self.state.server.upgrade() {
            server.list_changed();
        }
    }

    async fn on_resource_list_changed(&self, _context: NotificationContext<RoleClient>) {
        if let Some(server) = self.state.server.upgrade() {
            server.list_changed();
        }
    }
}
