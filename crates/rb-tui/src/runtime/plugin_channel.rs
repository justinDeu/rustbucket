//! The UI's half of the plugin channel (plugins 7.4): what `rb.emit` sent is
//! kept for `rb.ui.plugin_state`, and what `rb.ui.request` asked is sent
//! and answered.

use super::*;
use crate::lua::Answer;

/// How a server event changes the payloads the view holds.
pub(super) enum PayloadChange {
    None,
    /// One payload came, or was cleared.
    One(String, String),
    /// The set was replaced.
    All,
}

impl TuiRuntime {
    /// Hand the UI's Lua the payloads the view holds. Called when a session
    /// opens or is attached, which is when the view's set is replaced (and
    /// when the UI's VM may be a new one).
    pub(crate) fn sync_plugin_state(&mut self) {
        let payloads = self.snapshot.plugins.clone();
        self.lua
            .registries
            .plugin_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(payloads);
    }

    /// Hand the UI's Lua what the view holds under (`plugin`, `name`), after
    /// one payload arrived. The rest of the set is untouched, so a large
    /// payload that did not change is not copied again.
    pub(crate) fn sync_plugin_entry(&mut self, plugin: &str, name: &str) {
        let payload = self
            .snapshot
            .plugins
            .get(plugin)
            .and_then(|names| names.get(name))
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        self.lua
            .registries
            .plugin_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set(plugin, name, payload);
    }

    /// Send the requests `rb.ui.request` queued, and fail those whose time
    /// ran out. Called before each frame, so a request goes out as soon as
    /// the handler that made it returns.
    pub(crate) async fn pump_plugin_requests(&mut self) {
        let session = self.snapshot.session_id.clone();
        for outgoing in self.lua.take_plugin_requests() {
            let id = outgoing.id;
            if outgoing.session && session.is_none() {
                self.answer_plugin_request(id, Answer::Error("no session is open".to_string()));
                continue;
            }
            let request = outgoing.into_request(session.as_deref());
            if let Err(e) = self.client.send(request).await {
                self.answer_plugin_request(id, Answer::Error(format!("{e:#}")));
            }
        }
        for error in self.lua.expire_plugin_requests(Instant::now()) {
            self.failure(format!("plugin request: {error:#}"));
        }
    }

    /// The daemon answered request `id`.
    pub(crate) fn plugin_reply(
        &mut self,
        id: u64,
        result: serde_json::Value,
        error: Option<String>,
    ) {
        let answer = match error {
            Some(message) => Answer::Error(message),
            None => Answer::Reply(result),
        };
        self.answer_plugin_request(id, answer);
    }

    fn answer_plugin_request(&mut self, id: u64, answer: Answer) {
        if let Err(e) = self.lua.answer_plugin_request(id, answer) {
            self.failure(format!("plugin request: {e:#}"));
        }
    }
}
