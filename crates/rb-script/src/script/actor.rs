//! Engine-owned callback admission. Leases live in actor completion closures,
//! not in callers' futures: timing out a caller cannot certify a busy VM idle.
use mlua::{Function, Lua, MultiValue};
use rb_lua::actor::{CallError, Callback};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct ActorLink {
    raw: rb_lua::actor::ActorLink,
    pub(crate) lifecycle: Arc<crate::admission::Lifecycle>,
    bootstrap_closed: Arc<std::sync::atomic::AtomicBool>,
    /// What a closed bootstrap refused: effects a config ran at load, which
    /// a dormant VM defers instead of applying.
    bootstrap_refusals: Arc<std::sync::atomic::AtomicUsize>,
}
impl ActorLink {
    pub fn install(lua: &Lua, raw: rb_lua::actor::ActorLink) -> Self {
        let link = Self {
            raw,
            lifecycle: Arc::default(),
            bootstrap_closed: Arc::default(),
            bootstrap_refusals: Arc::default(),
        };
        link.lifecycle.watch_actor(link.raw.health());
        lua.set_app_data(link.clone());
        link
    }
    pub fn close_bootstrap(&self) {
        self.bootstrap_closed
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) fn bind_lifecycle(&self, lifecycle: &crate::admission::Lifecycle) {
        lifecycle.register(&self.lifecycle);
        self.bootstrap_closed
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn admit(&self) -> Result<crate::admission::Operation, crate::admission::AdmissionError> {
        if self
            .bootstrap_closed
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.bootstrap_refusals
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::admission::AdmissionError::HandoffInProgress);
        }
        self.lifecycle.admit()
    }

    /// How many effects the closed bootstrap refused.
    pub fn bootstrap_refusals(&self) -> usize {
        self.bootstrap_refusals
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn of(lua: &Lua) -> Option<Self> {
        lua.app_data_ref::<Self>().map(|v| v.clone())
    }
    pub fn raw(&self) -> &rb_lua::actor::ActorLink {
        &self.raw
    }
    pub fn scopes(&self) -> &rb_lua::actor::Scopes {
        self.raw.scopes()
    }
    pub fn is_dead(&self) -> bool {
        self.raw.is_dead()
    }
    pub fn on_actor_thread(&self) -> bool {
        self.raw.on_actor_thread()
    }
    pub fn same(&self, other: &Self) -> bool {
        self.raw.same(&other.raw)
    }
    pub fn start(
        &self,
        spec: Callback,
        token: CancellationToken,
        prepare: impl FnOnce(&Lua) -> mlua::Result<(Function, MultiValue)> + Send + 'static,
        finish: impl FnOnce(&Lua, mlua::Result<MultiValue>) + Send + 'static,
    ) -> Result<(), CallError> {
        let lease = self.admit().map_err(|e| CallError::Failed(e.to_string()))?;
        self.raw.start(spec, token, prepare, move |lua, result| {
            let _lease = lease;
            finish(lua, result);
        })
    }
    pub fn call<T, P, C>(
        &self,
        spec: Callback,
        token: CancellationToken,
        timeout: Duration,
        prepare: P,
        convert: C,
    ) -> impl std::future::Future<Output = Result<T, CallError>> + Send + 'static + use<T, P, C>
    where
        T: Send + 'static,
        P: FnOnce(&Lua) -> mlua::Result<(Function, MultiValue)> + Send + 'static,
        C: FnOnce(&Lua, MultiValue) -> mlua::Result<T> + Send + 'static,
    {
        let call = self.admit().map(|lease| {
            self.raw
                .call(spec, token, timeout, prepare, move |lua, values| {
                    let _lease = lease;
                    convert(lua, values)
                })
        });
        async move { call.map_err(|e| CallError::Failed(e.to_string()))?.await }
    }
}
