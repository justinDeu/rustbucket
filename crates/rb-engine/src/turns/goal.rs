//! A successful answer can request one more turn for a live goal. The
//! objective is durable, the request is not. Reopening a conversation,
//! receiving peer mail, or firing a timer cannot start goal work by itself.
//! Always check the objective again when the scheduler takes the request.

use crate::engine_ref::WeakEngine;
use crate::{Engine, SessionBus, SessionRuntime};
use rb_ipc::stream::TurnResult;
use rb_schema::hook::TurnOrigin;
use rb_schema::plugin::PluginOrigin;
use std::sync::{Arc, Mutex};
use tokio::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(crate) struct GoalRun(Mutex<Option<Pending>>);

struct Pending {
    text: String,
    owner: u64,
    cancel: CancellationToken,
    ready_at: Option<Instant>,
}

impl GoalRun {
    pub(super) fn pending(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    pub(crate) fn clear(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .is_some()
    }
}

impl Engine {
    fn active_goal(&self, id: &str, runtime: &SessionRuntime) -> Option<String> {
        let plugin = runtime.plugins.set.get("goal")?;
        if !plugin.info.enabled
            || plugin.info.origin != PluginOrigin::Runtime
            || plugin.options.get("mode")?.as_str()? != "idle"
            || runtime.is_retired()
        {
            return None;
        }
        self.store
            .with_entries(id, |entries| {
                let goal = entries.state("plugin:goal", "goal")?;
                if goal.get("status")?.as_str()? != "active" {
                    return None;
                }
                Some(goal.get("text")?.as_str()?.to_owned())
            })
            .ok()
            .flatten()
    }

    /// Called before releasing the turn slot. An unrelated wake may run
    /// ahead of a pending goal but can never create a new request for it.
    pub(super) async fn finish_goal_turn(
        &self,
        id: &str,
        bus: &SessionBus,
        cancel: &CancellationToken,
        origin: Option<TurnOrigin>,
        result: Option<&TurnResult>,
    ) {
        let Some(runtime) = self.get_runtime(id).await else {
            return;
        };
        let run = &runtime.goal_run;
        if cancel.is_cancelled() || result.is_none_or(|r| r.is_error || r.result.trim().is_empty())
        {
            run.clear();
            return;
        }
        match origin {
            Some(TurnOrigin::Wake) => return,
            Some(TurnOrigin::Client | TurnOrigin::Command | TurnOrigin::Tui | TurnOrigin::Goal) => {
            }
            _ => {
                run.clear();
                return;
            }
        }
        let pending = bus.input_owner().and_then(|owner| {
            let text = self.active_goal(id, &runtime)?;
            // An unattended agent must have a way to end the run. The user
            // can disable tools or restrict them in an agent definition.
            let overlay = runtime.host.tool_overlay();
            let visible = runtime
                .lead_agent()
                .and_then(|agent| rb_agent::agents::spawn::intersect_tool_visibility(None, &agent));
            if ["goal_complete", "goal_block"].iter().any(|name| {
                !overlay.add.iter().any(|(key, _)| key == name)
                    || visible
                        .as_ref()
                        .is_some_and(|tools| !tools.iter().any(|key| key == name))
            }) {
                return None;
            }
            Some(Pending {
                text,
                owner,
                cancel: cancel.clone(),
                ready_at: None,
            })
        });
        *run.0.lock().unwrap_or_else(|e| e.into_inner()) = pending;
    }

    /// Consume once, with the slot map locked. A pause, replacement,
    /// disconnect or late interruption invalidates the request.
    pub(super) fn take_goal_turn(
        self: &Arc<Self>,
        id: &str,
        runtime: &SessionRuntime,
        bus: &SessionBus,
    ) -> bool {
        let mut pending = runtime.goal_run.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(request) = pending.as_mut() else {
            return false;
        };
        // Slash commands queued in the TUI arrive after TurnReady. Leave
        // the slot free for that round trip before starting more work.
        // Only the first decision arms a timer. Input can still run at once.
        let Some(ready_at) = request.ready_at else {
            let ready_at = Instant::now() + Duration::from_millis(500);
            request.ready_at = Some(ready_at);
            let engine = WeakEngine::new(self);
            let id = id.to_owned();
            tokio::spawn(async move {
                tokio::time::sleep_until(ready_at).await;
                if let Some(engine) = engine.upgrade() {
                    engine.schedule(&id);
                }
            });
            return false;
        };
        if Instant::now() < ready_at {
            return false;
        }
        let pending = pending.take();
        pending.is_some_and(|p| {
            !p.cancel.is_cancelled()
                && bus.is_input_owner(p.owner)
                && self.active_goal(id, runtime).as_ref() == Some(&p.text)
        })
    }
}
