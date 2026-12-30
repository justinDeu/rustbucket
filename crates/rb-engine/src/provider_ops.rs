//! Provider and model operations that need more of the engine than the
//! provider subsystem: a session's runtime, record or bus, the engine's
//! settings, or the hand-off gate. The provider state itself is
//! [`crate::providers::Providers`].

use crate::config::providers::ProviderConfig;
use crate::handoff::AdmissionError;
use crate::providers::{ProviderSlot, check_switchable};
use crate::{Engine, ModelListing, ProviderListing};
use anyhow::{Result, anyhow};
use rb_agent::host::ProviderHandle;
use rb_agent::session::SessionRecord;
use rb_ipc::ServerEvent;
use std::collections::HashMap;
use std::sync::Arc;

/// The provider the `/providers` sign-in and the first-launch check are for.
const CHATGPT_PROVIDER: &str = "openai-chatgpt";

impl Engine {
    /// Resolve the user-owned tier from the same aliases as child routing.
    /// An explicit effort alone selects the session model. No alias means
    /// the caller can use its own fallback without initiating a model call.
    pub(crate) async fn small_tier(
        &self,
        session_id: &str,
        parent: &ProviderSlot,
    ) -> Option<(String, String, Option<rb_providers::ReasoningEffort>)> {
        let options = match self.get_runtime(session_id).await {
            Some(runtime) => runtime.host.model_options(),
            None => self.daemon_vm().host().model_options(),
        };
        let route = options.aliases.get("small")?;
        let (name, model) = match route.model.as_deref() {
            None if route.effort.is_none() => return None,
            None | Some("inherit") => (parent.name.as_str(), parent.model.as_str()),
            Some(named) => named.split_once('/')?,
        };
        Some((name.into(), model.into(), route.effort))
    }

    /// Build every provider a session or the daemon talks to again, so a
    /// driver whose key function ran in a VM that is gone asks the VM that
    /// replaced it. The default slot builds from the daemon's list, and a
    /// session's slot from the list that session sees, so a provider its own
    /// project `init.lua` re-declared keeps that declaration. A turn already
    /// running keeps the provider it started with.
    pub(crate) async fn rebuild_provider_slots(&self) {
        let mut per_session = HashMap::new();
        for id in self.providers.selected_sessions().await {
            if let Ok(list) = self.providers_for_session(&id).await {
                per_session.insert(id, list);
            }
        }
        let settings = self.settings.get().await;
        self.providers.rebuild_slots(&per_session, &settings).await;
    }

    /// Resolve the implicit slot again after the daemon configuration changes.
    /// Explicit session slots are rebuilt separately and retain their choices.
    pub(crate) async fn reload_default_provider(&self) {
        let settings = self.settings.get().await;
        self.providers.reload_default(&settings).await;
    }

    /// The provider and model a new session gets when its client names
    /// none: what a daemon booted now would resolve. That is the selection a
    /// later explicit switch recorded, while its provider is registered, and
    /// otherwise what this daemon resolved at boot. The active slot is not
    /// it: opening a session moves the slot to that session's choice.
    pub async fn default_selection(&self) -> (String, String) {
        self.providers.default_selection().await
    }

    /// The provider and model `session_id` talks to. A session that never
    /// chose its own talks to the daemon's default.
    pub async fn session_selection(&self, session_id: &str) -> (String, String) {
        let slot = self.providers.selection(session_id).await;
        (slot.name, slot.model)
    }

    /// Give `session_id` its own provider and model, and record them on the
    /// session. A running turn holds the session, so the record changes once
    /// that turn ends, as `set_reasoning_effort` does. The turn itself keeps
    /// the provider it started with.
    pub(crate) async fn select_for_session(&self, session_id: &str, slot: ProviderSlot) {
        let (name, model) = (slot.name.clone(), slot.model.clone());
        let (from_provider, from_model) = self.session_selection(session_id).await;
        self.providers.select(session_id, slot).await;
        let window = self.model_catalog().context_window(&name, &model);
        // Another model may have other rules for reasoning, so the status
        // shows what its requests will carry.
        let effort = match self.session_choice_now(session_id) {
            Some(chosen) => Some(self.effective_effort(&name, &model, chosen).await),
            // A turn holds the record; the status keeps its effort.
            None => None,
        };
        self.update_status(session_id, |status| {
            status.set_selection(&name, &model, window);
            if effort.is_some() {
                status.set_effort(effort);
            }
        })
        .await;
        if (from_provider.as_str(), from_model.as_str()) != (name.as_str(), model.as_str()) {
            self.announce_model_changed(
                session_id,
                Some((
                    crate::modes::ProviderSlotRef {
                        provider: from_provider,
                        model: from_model,
                    },
                    crate::modes::ProviderSlotRef {
                        provider: name.clone(),
                        model: model.clone(),
                    },
                )),
                None,
            )
            .await;
        }
        let Some(session) = self.get_session(session_id).await else {
            return;
        };
        let log = self.session_log();
        let apply = move |sess: &mut SessionRecord| {
            sess.provider_name = name;
            sess.model_name = model;
        };
        if let Ok(mut sess) = session.try_lock() {
            apply(&mut sess);
            if let Err(err) = log.save(&sess).await {
                tracing::warn!(error = %err, "failed to save the session's provider");
            }
        } else {
            tokio::spawn(async move {
                let mut sess = session.lock().await;
                apply(&mut sess);
                if let Err(err) = log.save(&sess).await {
                    tracing::warn!(error = %err, "failed to save the session's provider");
                }
            });
        }
    }

    /// The merged provider/model catalogue (Lua providers enriched with
    /// models.dev registry metadata + the resolved model selection).
    ///
    /// A reload of the daemon scripts swaps in a catalog built from the
    /// providers it declared, so hold the result only as long as one piece of
    /// work needs it.
    pub fn model_catalog(&self) -> Arc<rb_providers::models::merge::ModelCatalog> {
        self.providers.catalog()
    }

    /// Metadata (context window, pricing, capabilities) for a provider+model,
    /// when known: the registry's with what the user's Lua states over it.
    /// `None` for models neither knows.
    pub fn model_metadata(
        &self,
        provider: &str,
        model: &str,
    ) -> Option<rb_providers::models::types::ModelInfo> {
        self.model_catalog().effective_info(provider, model)
    }

    /// Resolve a Provider for a given (provider_name, model) pair,
    /// reusing the parent's provider when it matches and caching new
    /// constructions so a 4-member team doesn't rebuild the same
    /// Provider 4 times.
    pub(crate) async fn resolve_provider(
        &self,
        parent: &ProviderSlot,
        provider_name: &str,
        model: &str,
    ) -> Result<ProviderHandle> {
        // Checked before the settings lock, so a spawn on the parent's own
        // provider never waits behind a settings writer.
        if parent.name == provider_name && parent.model == model {
            return Ok(parent.provider.clone());
        }
        let settings = self.settings.get().await;
        self.providers
            .resolve(parent, provider_name, model, &settings)
            .await
    }

    /// Asks a registered provider which models it serves and caches the
    /// answer. For a kind whose model list doubles as a key check, the
    /// outcome is recorded for the picker as well.
    pub(crate) async fn refresh_models(&self, provider: &str) {
        let driver = {
            let settings = self.settings.get().await;
            self.providers.model_list_driver(provider, &settings).await
        };
        let Some((driver, probes_key)) = driver else {
            return;
        };
        let listing = driver.list_models().await;
        self.providers
            .record_model_listing(provider, probes_key, listing)
            .await;
    }

    /// What [`Self::refresh_models`] for the provider a session opened on
    /// means for the session, while it runs. A context window the list brings
    /// that the session did not open with reaches its status, with the notice
    /// when the served window is not the registry's. With no served windows
    /// kept from an earlier daemon, the session opened on the registry's.
    pub(crate) async fn apply_refreshed_models(&self, session_id: &str) {
        let Some(bus) = self.get_bus(session_id).await else {
            return;
        };
        let (provider, model) = self.session_selection(session_id).await;
        let window = self.model_catalog().context_window(&provider, &model);
        bus.update_status(|status| status.set_window_of(&provider, &model, window));
        if let Some(notice) = self
            .providers
            .context_window_notice(session_id, &provider, &model)
            .await
        {
            bus.send(notice);
        }
    }

    /// Provider names that should be endpoint-probed: *registered* providers
    /// of a kind whose model list checks the key, with a base URL and a
    /// credential that are not already verified. Catalog entries are never
    /// probed (issue #82). Used by the picker's `VerifyProviders` pass.
    pub async fn providers_to_verify(&self) -> Vec<String> {
        let settings = self.settings.get().await;
        self.providers.to_verify(&settings).await
    }

    /// Probe endpoint verification for one provider (public entry for the
    /// `VerifyProviders` handler). Records the outcome for the picker.
    pub async fn verify_provider(&self, provider: &str) {
        let Ok(_operation) = self.admit_operation() else {
            return;
        };
        self.refresh_models(provider).await;
    }

    /// Provider registry to *build* a provider from for a session-scoped
    /// operation. Prefers the session's own Lua VM (which already evaluated the
    /// global + project `init.lua` exactly once) so no throwaway re-eval is
    /// needed; falls back to the process-level Lua base when the session has no
    /// runtime yet. In-app registrations + stored keys are overlaid on top of
    /// whichever base, so a provider the user registered through `/providers`
    /// is switchable from any session (Lua-declared registrations win).
    pub(crate) async fn providers_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<ProviderConfig>> {
        let base = match self.get_runtime(session_id).await {
            Some(rt) => rt.providers()?,
            None => (*self.providers.base()).clone(),
        };
        Ok(self.providers.overlay(base).await)
    }

    /// Refresh the models.dev registry cache. Program-managed state belongs
    /// in the data dir, never the user's config dir. Best-effort: this process
    /// already built its catalogue from the cached-or-bundled snapshot, so the
    /// refresh only benefits the next start, and a failure is only logged.
    pub async fn warm_model_registry(&self) {
        let Ok(_operation) = self.admit_operation() else {
            return;
        };
        let models = self.settings.read(|s| s.models_source(&self.paths)).await;
        match rb_providers::models::refresh_cache(&models).await {
            Ok(refreshed) => {
                tracing::info!(?refreshed, "models.dev registry cache warmed");
                if matches!(refreshed, rb_providers::models::Refreshed::Fetched { .. }) {
                    // The fetched body and the parse that checked it are gone.
                    // The trim walks the heap: not on a runtime worker.
                    let _ = tokio::task::spawn_blocking(crate::providers::release_freed_heap).await;
                }
            }
            Err(e) => tracing::warn!(error = %e, "registry cache warm failed"),
        }
    }

    /// The provider list, with `current` the provider `session_id` talks
    /// to. With no session it is the provider a new session gets.
    pub async fn list_providers(&self, session_id: Option<&str>) -> ProviderListing {
        let oauth_status =
            rb_providers::auth::openai_login_status(&self.paths.auth_paths(), CHATGPT_PROVIDER)
                .await;
        let providers = {
            let settings = self.settings.get().await;
            self.providers.infos(&settings, oauth_status).await
        };
        let current = self.providers.listing_selection(session_id).await.0;
        ProviderListing { providers, current }
    }

    pub fn provider_usage_epoch(&self) -> u64 {
        self.providers.usage_epoch()
    }

    /// Account and registration revisions are daemon-wide. Notify every
    /// attached session without sending any account report to other clients.
    pub async fn broadcast_provider_usage_invalidation(&self) {
        let epoch = self.provider_usage_epoch();
        let buses: Vec<_> = self.sessions.buses().await.values().cloned().collect();
        for bus in buses {
            bus.send(ServerEvent::ProviderUsageInvalidated { epoch });
        }
    }

    /// Fetch account-wide subscription usage without changing the active
    /// provider. Only registered providers are considered; unsupported kinds
    /// are not built (and thus never trigger credential reads or login).
    pub async fn provider_usage(
        &self,
        session_id: &str,
    ) -> Result<(
        u64,
        std::collections::BTreeMap<String, rb_schema::usage::ProviderUsage>,
    )> {
        // This revision covers mutations observed by this daemon, not arbitrary
        // external edits to auth/config files or silent OAuth token refreshes.
        let epoch = self.providers.usage_epoch();
        let registry = self.providers_for_session(session_id).await?;
        let settings = self.settings.get().await;
        let result = self.providers.usage(session_id, &registry, &settings).await;
        if self.providers.usage_epoch() != epoch {
            anyhow::bail!("provider registration or account changed during usage query");
        }
        Ok((epoch, result))
    }

    /// Whether `openai-chatgpt` has no stored sign-in, so a client must ask
    /// for [`Engine::provider_login`] before it opens a session on it. A
    /// stored token counts even when stale: it is refreshed on use.
    pub async fn login_required(&self) -> bool {
        !rb_providers::auth::openai_logged_in(&self.paths.auth_paths(), CHATGPT_PROVIDER).await
    }

    /// Sign in to `openai-chatgpt`, reporting the authorization URL through
    /// `on_url` while the flow waits for the browser. With `Some(session_id)`
    /// a successful login switches that session to the provider. With `None`
    /// no session is touched. The result is always a `ProviderLoginResult`,
    /// after the switch's own events.
    pub async fn provider_login(
        &self,
        session_id: Option<&str>,
        on_url: impl Fn(&str) + Send,
    ) -> Vec<ServerEvent> {
        let Ok(_operation) = self.admit_operation() else {
            return vec![ServerEvent::Error {
                message: AdmissionError::HandoffInProgress.to_string(),
                code: None,
            }];
        };
        let provider = CHATGPT_PROVIDER.to_string();
        // The entry's own auth endpoints, so a sign-in goes where the
        // refresh of its token will.
        let endpoints = rb_providers::auth::OAuthEndpoints::openai(
            self.providers
                .registry()
                .await
                .iter()
                .find(|p| p.name == provider)
                .and_then(|p| p.auth_base_url.clone())
                .as_deref(),
        );
        match rb_providers::auth::relogin_openai_reporting(
            &self.paths.auth_paths(),
            &provider,
            &endpoints,
            on_url,
        )
        .await
        {
            Ok(_record) => {
                self.providers.bump_usage_epoch();
                self.providers.invalidate_chatgpt_models().await;
                let Some(session_id) = session_id else {
                    return vec![ServerEvent::ProviderLoginResult {
                        provider,
                        ok: true,
                        message: None,
                    }];
                };
                match self.set_provider(session_id, provider.clone()).await {
                    Ok(mut events) => {
                        events.push(ServerEvent::ProviderLoginResult {
                            provider,
                            ok: true,
                            message: None,
                        });
                        events
                    }
                    Err(e) => vec![ServerEvent::ProviderLoginResult {
                        provider,
                        ok: false,
                        message: Some(format!("signed in, but switching failed: {e}")),
                    }],
                }
            }
            Err(e) => vec![ServerEvent::ProviderLoginResult {
                provider,
                ok: false,
                message: Some(e.to_string()),
            }],
        }
    }

    pub async fn set_provider(
        &self,
        session_id: &str,
        provider: String,
    ) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        let providers = self.providers_for_session(session_id).await?;
        let default_model = check_switchable(&providers, &provider)?
            .default_model
            .clone();
        let (from_provider, _) = self.session_selection(session_id).await;
        tracing::info!(
            session_id,
            from_provider = %from_provider,
            to_provider = %provider,
            model = %default_model,
            "switching provider"
        );
        let new_provider = {
            let settings = self.settings.get().await;
            self.providers
                .build(&providers, &provider, &default_model, &settings)?
        };
        self.select_for_session(
            session_id,
            ProviderSlot {
                provider: new_provider,
                name: provider.clone(),
                model: default_model.clone(),
            },
        )
        .await;
        let unsaved = self
            .providers
            .record_selection(&provider, &default_model)
            .await;

        self.refresh_models(&provider).await;

        let mut events = vec![ServerEvent::ProviderChanged {
            provider: provider.clone(),
            model: default_model.clone(),
            context_window: self
                .model_catalog()
                .context_window(&provider, &default_model),
        }];
        events.extend(unsaved);
        if let Some(notice) = self
            .providers
            .context_window_notice(session_id, &provider, &default_model)
            .await
        {
            events.push(notice);
        }
        Ok(events)
    }

    /// Register a catalog provider in-app (issue #82/#83) — the primary,
    /// no-Lua-required path. Persists the registration record (and any pasted
    /// key) under the data dir, re-resolves the effective provider list, then
    /// activates the newly registered provider so it is immediately usable.
    /// Returns `ProviderChanged` (active switch) followed by a fresh
    /// `ProviderList` so the picker re-renders with the new status/source.
    ///
    /// A Lua-declared registration for the same provider is authoritative and
    /// cannot be overridden in-app.
    pub async fn register_provider(
        &self,
        session_id: &str,
        provider: String,
        auth: rb_ipc::RegisterAuthChoice,
    ) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        self.providers.register(&provider, auth).await?;

        // Activation is best-effort: registering with an env var that is not
        // yet set (or an OAuth provider not yet logged in) still persists the
        // registration — the picker then shows the missing-credential status
        // — rather than failing the whole registration.
        let mut events = match self.set_provider(session_id, provider.clone()).await {
            Ok(evs) => evs,
            Err(e) => {
                tracing::info!(
                    provider = %provider,
                    error = %e,
                    "registered but not activated (credentials incomplete)"
                );
                Vec::new()
            }
        };
        let ProviderListing { providers, current } = self.list_providers(Some(session_id)).await;
        events.push(ServerEvent::ProviderList { providers, current });
        Ok(events)
    }

    /// The models of `provider`, or of the provider `session_id` talks to.
    /// `current` is the session's model when the list is for its provider.
    /// With no session the selection is the one a new session gets.
    pub async fn list_models(
        &self,
        provider: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<ModelListing> {
        if let (Some(_), Some(id)) = (provider, session_id) {
            let registry = self.providers_for_session(id).await?;
            return self
                .providers
                .list_models_in(provider, session_id, &registry)
                .await;
        }
        self.providers.list_models(provider, session_id).await
    }

    /// The models of every registered provider as one flat list, each
    /// qualified by its provider (`zai/glm-5`). `current` is the bare model
    /// `session_id` talks to, or with no session the one a new session gets.
    pub async fn list_models_all_providers(&self, session_id: Option<&str>) -> ModelListing {
        self.providers.list_models_all_providers(session_id).await
    }

    /// A provider built for `provider` and `model` in `session_id`'s
    /// registry, to select for the session. Checks that the provider is
    /// registered, as a switch does, and does not check the model against
    /// the provider's list: a rewind goes back to a model the session
    /// already ran.
    pub(crate) async fn provider_slot(
        &self,
        session_id: &str,
        provider: &str,
        model: &str,
    ) -> Result<ProviderSlot> {
        let providers = self.providers_for_session(session_id).await?;
        check_switchable(&providers, provider)?;
        let built = {
            let settings = self.settings.get().await;
            self.providers
                .build(&providers, provider, model, &settings)?
        };
        Ok(ProviderSlot {
            provider: built,
            name: provider.to_string(),
            model: model.to_string(),
        })
    }

    pub async fn set_model(&self, session_id: &str, model: String) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        // Provider-qualified form `provider/model` (e.g. `zai/glm-5`) switches
        // provider and model together. We only treat the prefix as a provider
        // when it names a *known* provider — this keeps bare model ids that
        // themselves contain slashes (e.g. `meta-llama/Llama-3`) working as
        // active-provider model names, since their first segment is not a
        // registered provider.
        if let Some((maybe_provider, rest)) = model.split_once('/') {
            let providers = self.providers.registry().await;
            let known = rb_providers::available_providers(&providers)
                .iter()
                .any(|(name, _)| name == maybe_provider);
            if known {
                return self
                    .set_provider_and_model(session_id, maybe_provider, rest)
                    .await;
            }
        }

        let (provider_name, from_model) = self.session_selection(session_id).await;
        let valid = self
            .providers
            .models_for_provider(&provider_name)
            .await
            .iter()
            .any(|m| m == &model);

        if !valid {
            return Err(anyhow!(
                "unknown model: {} for provider {}",
                model,
                provider_name
            ));
        }
        tracing::info!(
            session_id,
            provider = %provider_name,
            from_model = %from_model,
            to_model = %model,
            "switching model"
        );
        let providers = self.providers_for_session(session_id).await?;
        let new_provider = {
            let settings = self.settings.get().await;
            self.providers
                .build(&providers, &provider_name, &model, &settings)?
        };
        self.select_for_session(
            session_id,
            ProviderSlot {
                provider: new_provider,
                name: provider_name.clone(),
                model: model.clone(),
            },
        )
        .await;
        let unsaved = self
            .providers
            .record_selection(&provider_name, &model)
            .await;
        let mut events = vec![ServerEvent::ModelChanged {
            model: model.clone(),
            context_window: self.model_catalog().context_window(&provider_name, &model),
        }];
        events.extend(unsaved);
        if let Some(notice) = self
            .providers
            .context_window_notice(session_id, &provider_name, &model)
            .await
        {
            events.push(notice);
        }
        Ok(events)
    }

    /// Switch provider and model together, validating `model` against the
    /// *target* provider (not the currently active one). Backs the
    /// provider-qualified `/model <provider>/<model>` form. Emits a single
    /// `ProviderChanged` event, which the TUI applies to both the provider and
    /// model snapshot fields.
    async fn set_provider_and_model(
        &self,
        session_id: &str,
        provider: &str,
        model: &str,
    ) -> Result<Vec<ServerEvent>> {
        let providers = self.providers_for_session(session_id).await?;
        check_switchable(&providers, provider)?;

        let valid = self
            .providers
            .models_for_provider(provider)
            .await
            .iter()
            .any(|m| m == model);
        if !valid {
            return Err(anyhow!(
                "unknown model: {} for provider {}",
                model,
                provider
            ));
        }

        let (from_provider, from_model) = self.session_selection(session_id).await;
        tracing::info!(
            session_id,
            from_provider = %from_provider,
            to_provider = %provider,
            from_model = %from_model,
            to_model = %model,
            "switching provider + model"
        );
        let new_provider = {
            let settings = self.settings.get().await;
            self.providers
                .build(&providers, provider, model, &settings)?
        };
        self.select_for_session(
            session_id,
            ProviderSlot {
                provider: new_provider,
                name: provider.to_string(),
                model: model.to_string(),
            },
        )
        .await;
        let unsaved = self.providers.record_selection(provider, model).await;

        self.refresh_models(provider).await;

        let mut events = vec![ServerEvent::ProviderChanged {
            provider: provider.to_string(),
            model: model.to_string(),
            context_window: self.model_catalog().context_window(provider, model),
        }];
        events.extend(unsaved);
        if let Some(notice) = self
            .providers
            .context_window_notice(session_id, provider, model)
            .await
        {
            events.push(notice);
        }
        Ok(events)
    }
}

#[cfg(test)]
mod usage_tests {
    use super::*;
    use rb_providers::Provider;
    use rb_schema::usage::SubscriptionUsage;

    #[tokio::test]
    async fn mutation_during_in_flight_usage_query_rejects_stale_report() {
        use crate::testing::{FnProvider, fake_config, test_session};
        use rb_ipc::RegisterAuthChoice;

        struct Waiting(tokio::sync::Notify, tokio::sync::Notify);
        #[async_trait::async_trait]
        impl Provider for Waiting {
            async fn send(
                &self,
                _: rb_providers::ProviderRequest,
            ) -> Result<rb_providers::ProviderEventStream> {
                unreachable!()
            }
            async fn subscription_usage(&self) -> Result<Option<SubscriptionUsage>> {
                self.0.notify_one();
                self.1.notified().await;
                Ok(None)
            }
        }

        let (stub, _) = FnProvider::new(|_, _| crate::testing::text("unused"));
        let s = test_session(fake_config(), stub, "regular", "").await;
        let waiting = Arc::new(Waiting(
            tokio::sync::Notify::new(),
            tokio::sync::Notify::new(),
        ));
        let id = "usage-query".to_string();
        s.app
            .providers
            .select(
                &id,
                ProviderSlot {
                    provider: waiting.clone(),
                    name: "openai-chatgpt".into(),
                    model: "gpt-5".into(),
                },
            )
            .await;
        let app = s.app.clone();
        let query_id = id.clone();
        let query = tokio::spawn(async move { app.provider_usage(&query_id).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), waiting.0.notified())
            .await
            .expect("usage probe started");
        let before = s.app.provider_usage_epoch();
        s.app
            .register_provider(
                &id,
                "zai-coding".into(),
                RegisterAuthChoice::Stored {
                    key: "test-key".into(),
                },
            )
            .await
            .expect("register");
        assert!(s.app.provider_usage_epoch() > before);
        waiting.1.notify_one();
        assert!(query.await.expect("query task").is_err());
    }
}
