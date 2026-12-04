//! Which provider each session talks to, and the drivers built so far.

use anyhow::{Result, anyhow};
use rb_agent::host::ProviderHandle;
use rb_providers::Provider;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// A stand-in [`Provider`] used when the daemon has no active provider — e.g.
/// it booted with zero registrations or with an unregistered default (issue
/// #82/#83). Running a turn against it returns an actionable error pointing at
/// `/providers` rather than panicking, so the daemon degrades gracefully until
/// the user registers or selects a provider.
struct UnregisteredProvider;

#[async_trait::async_trait]
impl Provider for UnregisteredProvider {
    async fn send(
        &self,
        _request: rb_providers::ProviderRequest,
    ) -> Result<rb_providers::ProviderEventStream> {
        Err(anyhow!(
            "No provider is active. Open /providers to register a provider, then try again."
        ))
    }
}

/// Construct the inert no-active-provider sentinel handle.
pub(crate) fn unregistered_provider() -> ProviderHandle {
    Arc::new(UnregisteredProvider)
}

/// A built provider with the provider and model names it was built for.
/// The three change together, so they travel as one value.
#[derive(Clone)]
pub(crate) struct ProviderSlot {
    pub(crate) provider: ProviderHandle,
    pub(crate) name: String,
    pub(crate) model: String,
}

impl ProviderSlot {
    /// The slot of the no-active-provider state.
    pub(super) fn unregistered() -> Self {
        Self {
            provider: unregistered_provider(),
            name: String::new(),
            model: String::new(),
        }
    }
}

/// Which provider each session talks to. The daemon has a default, resolved
/// at boot. A session that opened on another provider or model, or switched
/// with `/model` or `/providers`, has a selection of its own, so a switch in
/// one session leaves every other session as it was. Providers built for a
/// provider and model are cached, so a team on one model builds it once.
pub(super) struct ProviderHub {
    /// What a session without a selection of its own talks to.
    pub(super) default: RwLock<ProviderSlot>,
    selections: RwLock<HashMap<String, ProviderSlot>>,
    cache: RwLock<HashMap<(String, String), ProviderHandle>>,
}

impl ProviderHub {
    pub(super) fn new(default: ProviderSlot) -> Self {
        Self {
            default: RwLock::new(default),
            selections: RwLock::new(HashMap::new()),
            cache: RwLock::new(HashMap::new()),
        }
    }

    /// The provider `session_id` talks to: its own selection, or the
    /// default.
    pub(super) async fn selection(&self, session_id: &str) -> ProviderSlot {
        if let Some(slot) = self.selections.read().await.get(session_id) {
            return slot.clone();
        }
        self.default.read().await.clone()
    }

    /// Give `session_id` a selection of its own.
    pub(super) async fn select(&self, session_id: &str, slot: ProviderSlot) {
        self.selections
            .write()
            .await
            .insert(session_id.to_string(), slot);
    }

    /// Drop the selection of a session that closed.
    pub(super) async fn forget(&self, session_id: &str) {
        self.selections.write().await.remove(session_id);
    }

    /// The provider built for `name` and `model`, from the cache or from
    /// `build`. The cache's write lock is held across the build, so two
    /// spawners that race for one combination build it once.
    pub(super) async fn cached(
        &self,
        name: &str,
        model: &str,
        build: impl FnOnce() -> Result<ProviderHandle>,
    ) -> Result<ProviderHandle> {
        let key = (name.to_string(), model.to_string());
        if let Some(cached) = self.cache.read().await.get(&key).cloned() {
            return Ok(cached);
        }
        let mut cache = self.cache.write().await;
        if let Some(cached) = cache.get(&key).cloned() {
            return Ok(cached);
        }
        let provider = build()?;
        cache.insert(key, provider.clone());
        Ok(provider)
    }

    pub(super) async fn clear_cache(&self) {
        self.cache.write().await.clear();
    }

    /// The sessions that have a selection of their own.
    pub(super) async fn selected_sessions(&self) -> Vec<String> {
        self.selections.read().await.keys().cloned().collect()
    }

    /// Build each slot's provider again with `build`, from the provider and
    /// model it names. `build` gets the session the slot belongs to, `None`
    /// for the default. A slot `build` cannot make keeps the provider it has.
    /// The cache starts empty.
    pub(super) async fn rebuild_with(
        &self,
        build: impl Fn(Option<&str>, &str, &str) -> Result<ProviderHandle>,
    ) {
        {
            let mut default = self.default.write().await;
            if !default.name.is_empty()
                && let Ok(provider) = build(None, &default.name, &default.model)
            {
                default.provider = provider;
            }
        }
        for (id, slot) in self.selections.write().await.iter_mut() {
            if let Ok(provider) = build(Some(id), &slot.name, &slot.model) {
                slot.provider = provider;
            }
        }
        self.cache.write().await.clear();
    }
}
