//! The provider subsystem: the provider registry, in-app registrations and
//! stored keys, the model catalog, which provider each session talks to, and
//! what the daemon learned from the providers (model lists, key checks).
//!
//! [`Providers`] owns all of it behind private fields. `Engine` holds one and
//! asks it questions. An operation that also needs a session, the engine's
//! settings or a client's bus stays on `Engine` (`provider_ops.rs`) and calls
//! this API. Settings stay with the engine: a method that builds a driver
//! takes them as an argument.

mod catalog;
mod hub;
pub(crate) mod permits;
mod usage;

use catalog::{CatalogCell, CatalogPolicies};
pub(crate) use catalog::{RegistryRead, release_freed_heap};

pub(crate) use hub::{ProviderSlot, unregistered_provider};

use crate::ModelListing;
use crate::config::providers::{ProviderConfig, ProviderSource, apply_registrations};
use crate::config::registration::{CredentialStore, PersistedAuth, RegistrationStore};
use crate::config::{Paths, Settings};
use crate::script::provider_load::ProviderLoad;
use anyhow::{Result, anyhow};
use hub::ProviderHub;
use rb_agent::host::ProviderHandle;
use rb_ipc::{
    KeyCheck, ModelDetail, ModelListSource, ProviderInfo, RegisterAuthChoice, ServerEvent,
};
use rb_providers::ProviderKinds;
use rb_providers::credential::CredentialCache;
use rb_providers::models::merge::{ModelCatalog, ModelSelection};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::RwLock;

/// Build a live provider for `name`/`model` from an already-resolved
/// provider `registry`. The registry is resolved once by the caller — from the
/// session runtime's own VM when a session exists, or from the process-level
/// registry ([`Providers::registry`]) for session-less contexts — so this
/// function never re-evaluates the user's `init.lua`.
///
/// [`build_provider`](rb_providers::build::build_provider) enforces the
/// registration gate. Callers on the switch path additionally pre-check via
/// [`check_switchable`] for a tailored message.
pub(crate) fn create_provider(
    kinds: &ProviderKinds,
    sources: &Arc<CredentialCache>,
    registry: &[ProviderConfig],
    name: &str,
    model: &str,
    paths: &Paths,
    settings: &Settings,
) -> Result<ProviderHandle> {
    rb_providers::build::build_provider(
        kinds,
        registry,
        name,
        model,
        &settings.build_options(paths, sources),
    )
}

/// Validate that `provider` is known *and* registered before switching to it.
/// An unknown name yields "unknown provider"; a known-but-unregistered catalog
/// entry yields an actionable error pointing the user at `/providers` (in-app
/// registration is the primary path, issue #82/#83). Callers pass the registry
/// resolved for the session so a project-level `rb.providers.register` is
/// honored.
pub(crate) fn check_switchable<'a>(
    providers: &'a [ProviderConfig],
    provider: &str,
) -> Result<&'a ProviderConfig> {
    match providers.iter().find(|p| p.name == provider) {
        None => Err(anyhow!("unknown provider: {}", provider)),
        Some(cfg) if !cfg.registered => Err(anyhow!(
            "provider '{provider}' is not registered. Open /providers to register it \
             (or add {} to your init.lua).",
            crate::config::providers::register_hint(provider)
        )),
        Some(cfg) => Ok(cfg),
    }
}

/// Render a token count as a compact limit label: `372000 -> "372k"`,
/// `1050000 -> "1.05M"`. Used in the served-vs-registry context-window notice.
pub(crate) fn fmt_token_limit(tokens: u32) -> String {
    let t = tokens as f64;
    if t >= 1_000_000.0 {
        format!("{:.2}M", t / 1_000_000.0)
    } else if t >= 1_000.0 {
        format!("{}k", (tokens as f64 / 1_000.0).round() as u32)
    } else {
        tokens.to_string()
    }
}

/// What builds a provider's driver: the kinds of entry the engine knows, the
/// credential source of each entry (shared by every driver built for it), and
/// where credentials are read. Cheap to clone, so a holder outside the engine
/// (the auto reviewer) builds drivers the same way the engine does.
#[derive(Clone)]
pub(crate) struct Drivers {
    kinds: Arc<ProviderKinds>,
    sources: Arc<CredentialCache>,
    paths: Paths,
    /// Where the drivers it builds read the user's reasoning rules.
    policies: Arc<CatalogPolicies>,
    limits: Arc<permits::ProviderLimits>,
}

impl Drivers {
    /// A driver for `name` and `model` from `registry`.
    pub(crate) fn build(
        &self,
        registry: &[ProviderConfig],
        name: &str,
        model: &str,
        settings: &Settings,
    ) -> Result<ProviderHandle> {
        let driver = create_provider(
            &self.kinds,
            &self.sources,
            registry,
            name,
            model,
            &self.paths,
            settings,
        )?;
        Ok(rb_providers::models::overrides::PolicyProvider::wrap(
            self.limits.wrap(name, driver),
            name,
            self.policies.clone(),
        ))
    }

    /// Whether `cfg` has a credential to send, without running a helper
    /// command or touching the network.
    fn credential_present(&self, cfg: &ProviderConfig, settings: &Settings) -> bool {
        self.sources
            .source(
                cfg,
                &settings.credential_context(&self.paths),
                &settings.http_options(),
            )
            .availability()
            .is_available()
    }
}

/// The merged provider/model catalogue for what one evaluation of `init.lua`
/// declared: its providers enriched with the models.dev registry from
/// `source` (cached or bundled, network-free), and its `default_model` /
/// `small_model` selection.
pub(crate) fn build_catalog(
    load: &ProviderLoad,
    source: &rb_providers::models::ModelsSource,
) -> ModelCatalog {
    let registry = rb_providers::models::load_cached_or_bundled(source);
    ModelCatalog::build(load.providers.clone(), &registry, selection_of(load))
}

fn selection_of(load: &ProviderLoad) -> ModelSelection {
    ModelSelection::new(load.default_model.clone(), load.small_model.clone())
}

/// The engine's provider state. See the module docs.
pub(crate) struct Providers {
    drivers: Drivers,
    /// Lua-resolved provider base: built-in catalog plus the user's `init.lua`
    /// registrations, as the daemon VM declared them. Replaced only when
    /// `ReloadDaemonScripts` swaps the VM — the overlay of in-app
    /// registrations is applied on top (see `registry`) without evaluating
    /// `init.lua` again.
    base: std::sync::RwLock<Arc<Vec<ProviderConfig>>>,
    /// Effective provider registry: `base` with program-managed (in-app)
    /// registrations + stored keys overlaid. Swapped when the user registers a
    /// provider through `/providers`, so lookups pick up the new registration
    /// without a restart.
    registry: RwLock<Arc<Vec<ProviderConfig>>>,
    /// In-app registration records, persisted in `data_dir/state.json`.
    registrations: RwLock<RegistrationStore>,
    /// Per-provider stored API keys, persisted in `data_dir/secrets.json`
    /// (`0o600`). Secret; never logged.
    credentials: RwLock<CredentialStore>,
    /// Revision of daemon-observed changes to credentials and registrations.
    usage_epoch: AtomicU64,
    /// Merged provider/model catalogue: the Lua provider list enriched with
    /// models.dev registry metadata (context windows, pricing, capabilities)
    /// plus the resolved `default_model` / `small_model` selection. Built once
    /// at startup from the cached-or-bundled registry, on a thread of its own
    /// so the daemon listens first (see [`catalog`]); the daemon refreshes the
    /// on-disk cache in the background, so a restart picks up newer metadata.
    /// Swapped when `ReloadDaemonScripts` declares other providers.
    catalog: std::sync::RwLock<Arc<CatalogCell>>,
    /// The provider each session talks to, and the providers built so far.
    hub: ProviderHub,
    /// The provider boot resolved from the config and `init.lua`, whether or
    /// not it is registered. The hub's default is empty when it is not, and
    /// a client names this one in its error.
    requested: String,
    /// Cached model lists keyed by provider name. Populated lazily on session
    /// open and provider switch — from `/v1/models` for openai-compat providers
    /// and from the ChatGPT/Codex served-model endpoint for openai-codex.
    models_cache: RwLock<HashMap<String, Vec<String>>>,
    /// Endpoint key-verification outcome keyed by provider name, recorded by
    /// the `/v1/models` probe in [`Self::record_model_listing`]. Absent = not
    /// probed yet (treated as `Unverified`). Drives the provider picker's
    /// per-plan auth status (two providers can share one env var but different
    /// plans).
    ///
    /// NOTE: `KeyCheck::Rejected` here means a provider's key is set but its
    /// endpoint refuses it. `/model`'s cross-provider listing
    /// (`list_models_all_providers`, owned by fix-74) currently filters on key
    /// *presence* only; folding this verified/rejected outcome into that filter
    /// so a rejected provider's models are hidden is deferred to the post-merge
    /// unification tracked in #80/#81. Not wired here to avoid overlapping edits.
    key_checks: RwLock<HashMap<String, KeyCheck>>,
    /// Sessions already shown the served-vs-registry context-window notice,
    /// keyed by `(session_id, provider, model)`, so the warning surfaces at
    /// most once per session per active model (issue #96).
    ctx_window_warned: RwLock<HashSet<(String, String, String)>>,
}

impl Providers {
    /// Resolve the provider state at startup from what the daemon VM
    /// declared (`load`) and the settings with its options applied: the
    /// stores on disk, the effective registry, the catalog, the served model
    /// lists a previous daemon saved, and the default provider.
    pub(crate) fn boot(
        paths: &Paths,
        settings: &Settings,
        load: &ProviderLoad,
        kinds: ProviderKinds,
        initially_dormant: bool,
        registry_read: RegistryRead,
    ) -> Self {
        let drivers = Drivers {
            kinds: Arc::new(kinds),
            sources: Arc::new(CredentialCache::new()),
            paths: paths.clone(),
            policies: Arc::default(),
            limits: Arc::default(),
        };
        drivers.limits.configure(&load.providers);
        let base = Arc::new(load.providers.clone());
        // Program-managed registrations + stored keys (in-app registration,
        // issue #82/#83). Load errors are non-fatal — a corrupt store degrades
        // to "nothing app-registered" rather than blocking startup.
        if let Err(error) =
            RegistrationStore::move_selection(&paths.state_path, &paths.settings_path())
        {
            tracing::warn!(%error, "could not move the saved model to settings.json");
        }
        let registrations = RegistrationStore::load(&paths.state_path, &paths.settings_path());
        let credentials = CredentialStore::load(&paths.secrets_path);
        let registry = Arc::new(apply_registrations(
            (*base).clone(),
            &registrations,
            &credentials,
        ));
        // Restore the persisted official served-model response so both model
        // slugs and subscription context windows are available before the
        // first live refresh completes.
        let served_cache = rb_providers::openai_models::load_served_cache(&paths.cache_dir);
        let mut models_cache = HashMap::new();
        let mut served_windows = Vec::new();
        let mut served_slugs = Vec::new();
        for (prov, served) in &served_cache {
            let slugs = rb_providers::openai_models::served_slugs(served);
            if !slugs.is_empty() {
                served_slugs.push((prov.clone(), slugs.clone()));
                models_cache.insert(prov.clone(), slugs);
            }
            let windows = rb_providers::openai_models::served_context_windows(served);
            if !windows.is_empty() {
                served_windows.push((prov.clone(), windows));
            }
        }
        // Merge the Lua provider list with models.dev registry metadata (cached
        // under the data dir, or the bundled snapshot). Network-free. The Lua
        // half is the registry resolved above, with the `default_model` /
        // `small_model` selection from the same `init.lua` evaluation. It is
        // built while boot goes on, and a reader waits for it.
        let selection = selection_of(load);
        let catalog = {
            let providers = load.providers.clone();
            let selection = selection.clone();
            let source = settings.models_source(paths);
            let (provider, model) = (
                settings.provider.as_str().to_string(),
                settings.model.clone(),
            );
            CatalogCell::building(move || {
                let started = std::time::Instant::now();
                let registry = registry_read.take(&source);
                let catalog = ModelCatalog::build(providers.clone(), &registry, selection.clone());
                drop(registry);
                for (prov, windows) in &served_windows {
                    catalog.set_served_windows(prov, windows.clone());
                }
                for (prov, slugs) in &served_slugs {
                    catalog.set_served_slugs(prov, slugs.clone());
                }
                let (small_provider, small_model) = catalog.resolve_small_model(&provider, &model);
                tracing::info!(
                    provider = %small_provider,
                    model = %small_model,
                    "resolved small model for titles/summaries"
                );
                tracing::info!(
                    elapsed = ?started.elapsed(),
                    providers = catalog.providers().len(),
                    "model catalog built"
                );
                catalog
            })
        };

        drivers.policies.set(catalog.clone());
        // The user's model-list functions run in the daemon VM, whose lock a
        // handler can hold while it waits for the catalog. So the catalog is
        // published first, with what the maps state, and the functions run
        // after, on a thread no reader waits for.
        if load
            .providers
            .iter()
            .any(|p| p.model_overrides.function.is_some())
        {
            let cell = catalog.clone();
            let _ = std::thread::Builder::new()
                .name("rb-model-functions".into())
                .spawn(move || cell.get().refresh_lua_layers())
                .inspect_err(
                    |error| tracing::warn!(%error, "could not start the models functions"),
                );
        }

        // Boot resolution order for the active provider/model:
        //   1. the persisted last-active selection (most recent explicit user
        //      intent), when its provider is still registered;
        //   2. Lua `rb.opt.models.default` / provider defaults;
        //   3. the host's settings (`RUSTBUCKET_PROVIDER` / `RUSTBUCKET_MODEL`);
        //   4. none → the graceful no-active-provider state below.
        // An interactive switch is more recent intent than static config, so
        // it wins at boot — but a selection naming a since-unregistered
        // provider is discarded (fall through to the Lua/settings
        // resolution). Steps 2-3 are the catalogue's `resolve_default_model`
        // chain.
        let (provider_name, model_name) = match registrations.selection.as_ref() {
            Some(sel)
                if registry
                    .iter()
                    .any(|p| p.name == sel.provider && p.registered) =>
            {
                tracing::info!(
                    provider = %sel.provider,
                    model = %sel.model,
                    "restoring last-active provider selection"
                );
                (sel.provider.clone(), sel.model.clone())
            }
            // Most configurations name the default without the registry.
            // Only one that the registry's model lists can decide waits for
            // the catalog.
            _ => selection
                .default_without_registry(
                    &load.providers,
                    settings.provider.as_str(),
                    &settings.model,
                )
                .unwrap_or_else(|| {
                    catalog
                        .get()
                        .resolve_default_model(settings.provider.as_str(), &settings.model)
                }),
        };
        tracing::info!(
            provider = %provider_name,
            model = %model_name,
            "resolved default model"
        );
        // Graceful boot (issue #82/#83): the daemon starts even with zero
        // registered providers. If the configured default provider is
        // registered and buildable, it seeds the active slot; otherwise the
        // daemon comes up with NO active provider (an inert sentinel that
        // errors actionably on use) until the user registers/selects one via
        // `/providers`. No fail-fast, no implicit registration.
        let default_registered = registry
            .iter()
            .find(|p| p.name == provider_name)
            .is_some_and(|cfg| cfg.registered);
        let default = if initially_dormant && default_registered {
            ProviderSlot {
                provider: unregistered_provider(),
                name: provider_name.clone(),
                model: model_name.clone(),
            }
        } else if default_registered {
            match drivers.build(&registry, &provider_name, &model_name, settings) {
                Ok(provider) => ProviderSlot {
                    provider,
                    name: provider_name.clone(),
                    model: model_name.clone(),
                },
                Err(e) => {
                    tracing::warn!(
                        provider = %provider_name,
                        error = %e,
                        "default provider registered but not buildable; starting with no active provider"
                    );
                    ProviderSlot::unregistered()
                }
            }
        } else {
            tracing::info!(
                provider = %provider_name,
                "default provider is not registered; starting with no active provider (register via /providers)"
            );
            ProviderSlot::unregistered()
        };
        Self {
            drivers,
            base: std::sync::RwLock::new(base),
            registry: RwLock::new(registry),
            registrations: RwLock::new(registrations),
            credentials: RwLock::new(credentials),
            usage_epoch: AtomicU64::new(0),
            catalog: std::sync::RwLock::new(catalog),
            hub: ProviderHub::new(default),
            requested: provider_name,
            models_cache: RwLock::new(models_cache),
            key_checks: RwLock::new(HashMap::new()),
            ctx_window_warned: RwLock::new(HashSet::new()),
        }
    }

    /// What the user's model-list functions got wrong, one line each. Reads
    /// the catalog only when some provider declares such a function.
    pub(crate) fn model_diagnostics(&self) -> Vec<String> {
        if self
            .base()
            .iter()
            .any(|p| p.model_overrides.function.is_some())
        {
            self.catalog().diagnostics()
        } else {
            Vec::new()
        }
    }

    /// The provider boot asked for, registered or not.
    pub(crate) fn requested(&self) -> &str {
        &self.requested
    }

    /// What builds drivers, for a holder that builds them outside the engine.
    pub(crate) fn drivers(&self) -> Drivers {
        self.drivers.clone()
    }

    /// A driver for `name` and `model` from `registry`.
    pub(crate) fn build(
        &self,
        registry: &[ProviderConfig],
        name: &str,
        model: &str,
        settings: &Settings,
    ) -> Result<ProviderHandle> {
        self.drivers.build(registry, name, model, settings)
    }

    /// The effective provider registry (Lua base + in-app registrations +
    /// hydrated stored keys). Cheap `Arc` clone; swapped atomically when a
    /// provider is registered through `/providers`.
    pub(crate) async fn registry(&self) -> Arc<Vec<ProviderConfig>> {
        self.registry.read().await.clone()
    }

    /// The providers the daemon VM declared: the base the in-app
    /// registrations go on top of.
    pub(crate) fn base(&self) -> Arc<Vec<ProviderConfig>> {
        self.base.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// `base` with the in-app registrations and stored keys on top. Lua
    /// declarations in `base` win.
    pub(crate) async fn overlay(&self, base: Vec<ProviderConfig>) -> Vec<ProviderConfig> {
        let store = self.registrations.read().await.clone();
        let creds = self.credentials.read().await.clone();
        apply_registrations(base, &store, &creds)
    }

    /// Rebuild the effective provider list from the immutable Lua base plus the
    /// current in-app registration + credential stores, and swap it in. Called
    /// after a provider is registered so lookups reflect it without a restart.
    /// Also clears the provider cache since auth may have changed.
    pub(crate) async fn reload_registry(&self) {
        let overlaid = Arc::new(self.overlay((*self.base()).clone()).await);
        *self.registry.write().await = overlaid;
        self.hub.clear_cache().await;
    }

    /// Read the registrations and stored keys from their files again, and
    /// resolve the registry and the default provider from them. A dormant
    /// start does this after the commit, once the files exist.
    pub(crate) async fn reread_stores(&self) {
        let paths = &self.drivers.paths;
        *self.registrations.write().await =
            RegistrationStore::load(&paths.state_path, &paths.settings_path());
        *self.credentials.write().await = CredentialStore::load(&paths.secrets_path);
        self.reload_registry().await;
    }

    /// Take what a new daemon VM declared: its providers as the base and
    /// `catalog` as the catalog. The served context windows learned so far
    /// carry over. The effective registry changes with
    /// [`Self::reload_registry`].
    pub(crate) fn replace_declared(&self, providers: Vec<ProviderConfig>, catalog: ModelCatalog) {
        catalog.adopt_served_windows(&self.catalog());
        let cell = CatalogCell::ready(catalog);
        self.drivers.policies.set(cell.clone());
        self.drivers.limits.configure(&providers);
        *self.base.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(providers);
        *self.catalog.write().unwrap_or_else(|e| e.into_inner()) = cell;
    }

    /// Carry the served lists learned so far over to `catalog`, a catalog
    /// built for a reload, and run the user's model-list functions over it.
    /// The functions call into the new VM and may take up to their budget, so
    /// this runs off the async runtime, before the swap makes the catalog
    /// current.
    pub(crate) async fn prepare_declared(&self, catalog: ModelCatalog) -> ModelCatalog {
        catalog.adopt_served_windows(&self.catalog());
        tokio::task::spawn_blocking(move || {
            // A panic in a function must not take the reload with it.
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                catalog.refresh_lua_layers()
            }));
            if ran.is_err() {
                tracing::error!("a models function panicked; the lists stay as they were");
            }
            catalog
        })
        .await
        .expect("the closure catches panics")
    }

    /// Register catalog entry `provider` in-app with `auth`: persist the
    /// record (and a pasted key) under the data dir and re-resolve the
    /// registry. A Lua-declared registration for the same provider is
    /// authoritative and cannot be overridden in-app.
    pub(crate) async fn register(&self, provider: &str, auth: RegisterAuthChoice) -> Result<()> {
        // The provider must be a known catalog/base entry.
        let base_cfg = self
            .base()
            .iter()
            .find(|p| p.name == provider)
            .cloned()
            .ok_or_else(|| anyhow!("unknown provider: {provider}"))?;

        // A Lua registration wins and is not overridable in-app.
        if base_cfg.registered && base_cfg.source == ProviderSource::Lua {
            return Err(anyhow!(
                "provider '{provider}' is already registered in your init.lua"
            ));
        }

        // Translate the picker's choice into a persisted record, storing any
        // pasted key in the credential store (never logged).
        let persisted = match auth {
            RegisterAuthChoice::Env => {
                let var = base_cfg.api_key_env().map(str::to_string).ok_or_else(|| {
                    anyhow!(
                        "provider '{provider}' has no environment variable to read a key from; \
                         paste a key instead"
                    )
                })?;
                PersistedAuth::Env { var }
            }
            RegisterAuthChoice::Stored { key } => {
                if key.trim().is_empty() {
                    return Err(anyhow!("cannot register '{provider}' with an empty key"));
                }
                let path = &self.drivers.paths.secrets_path;
                {
                    let mut creds = self.credentials.write().await;
                    CredentialStore::store_key(path, provider, key)?;
                    *creds = CredentialStore::load(path);
                }
                PersistedAuth::Stored
            }
            RegisterAuthChoice::OAuth => PersistedAuth::OAuth,
        };

        {
            let path = &self.drivers.paths.state_path;
            let mut reg = self.registrations.write().await;
            RegistrationStore::register(path, provider, persisted)?;
            *reg = RegistrationStore::load(path, &self.drivers.paths.settings_path());
        }

        // Re-resolve the effective provider list so the new registration is
        // visible everywhere.
        self.reload_registry().await;
        self.bump_usage_epoch();
        tracing::info!(provider = %provider, "registered provider in-app");
        Ok(())
    }

    /// The merged provider/model catalogue (Lua providers enriched with
    /// models.dev registry metadata + the resolved model selection).
    ///
    /// A reload of the daemon scripts swaps in a catalog built from the
    /// providers it declared, so hold the result only as long as one piece of
    /// work needs it. Waits while boot is still building the first one.
    pub(crate) fn catalog(&self) -> Arc<ModelCatalog> {
        let cell = self
            .catalog
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        cell.get()
    }

    /// The provider `session_id` talks to: its own selection, or the
    /// default.
    pub(crate) async fn selection(&self, session_id: &str) -> ProviderSlot {
        self.hub.selection(session_id).await
    }

    /// Give `session_id` a selection of its own. Only the hub changes:
    /// `Engine::select_for_session` also tells the session.
    pub(crate) async fn select(&self, session_id: &str, slot: ProviderSlot) {
        self.hub.select(session_id, slot).await;
    }

    /// Drop the selection of `session_id`, which then talks to the default.
    pub(crate) async fn forget(&self, session_id: &str) {
        self.hub.forget(session_id).await;
    }

    /// Drop what is kept for a session that closed: its selection and the
    /// context-window notices it was shown.
    pub(crate) async fn close_session(&self, session_id: &str) {
        self.hub.forget(session_id).await;
        self.ctx_window_warned
            .write()
            .await
            .retain(|(sid, _, _)| sid != session_id);
    }

    /// What a session without a selection of its own talks to.
    pub(crate) async fn default_slot(&self) -> ProviderSlot {
        self.hub.default.read().await.clone()
    }

    /// Make `provider` the default's driver, keeping the names it has. For
    /// tests, which script the default provider.
    pub(crate) async fn set_default_provider(&self, provider: ProviderHandle) {
        self.hub.default.write().await.provider = provider;
    }

    /// The sessions that have a selection of their own.
    pub(crate) async fn selected_sessions(&self) -> Vec<String> {
        self.hub.selected_sessions().await
    }

    /// The provider and model a new session gets when its client names
    /// none: what a daemon booted now would resolve. That is the selection a
    /// later explicit switch recorded, while its provider is registered, and
    /// otherwise what this daemon resolved at boot. The active slot is not
    /// it: opening a session moves the slot to that session's choice.
    pub(crate) async fn default_selection(&self) -> (String, String) {
        let selection = self.registrations.read().await.selection.clone();
        if let Some(selection) = selection {
            let registered = self
                .registry()
                .await
                .iter()
                .any(|p| p.name == selection.provider && p.registered);
            if registered {
                return (selection.provider, selection.model);
            }
        }
        let default = self.hub.default.read().await;
        (default.name.clone(), default.model.clone())
    }

    /// The selection a listing reports as current: the session's, or with
    /// no session the one a new session gets.
    pub(crate) async fn listing_selection(&self, session_id: Option<&str>) -> (String, String) {
        match session_id {
            Some(id) => {
                let slot = self.hub.selection(id).await;
                (slot.name, slot.model)
            }
            None => self.default_selection().await,
        }
    }

    /// Persist the just-activated provider/model as the last-active selection
    /// (program-managed state, restored first at the next boot). Best-effort:
    /// a write failure is logged, not surfaced — the switch itself already
    /// succeeded in memory.
    pub(crate) async fn record_selection(
        &self,
        provider: &str,
        model: &str,
    ) -> Option<ServerEvent> {
        let paths = &self.drivers.paths;
        let settings = paths.settings_path();
        let mut reg = self.registrations.write().await;
        let saved = RegistrationStore::record_selection(&settings, provider, model);
        *reg = RegistrationStore::load(&paths.state_path, &settings);
        let error = saved.err()?;
        tracing::warn!(error = %error, "failed to persist active provider selection");
        Some(crate::user_settings::unsaved_notice(
            &format!("{provider}/{model}"),
            &error.to_string(),
        ))
    }

    /// Resolve the implicit slot again after the daemon configuration changes.
    /// Explicit session slots are rebuilt separately and retain their choices.
    pub(crate) async fn reload_default(&self, settings: &Settings) {
        let providers = self.registry().await;
        let saved = self.registrations.read().await.selection.clone();
        let (name, model) = match saved {
            Some(selection)
                if providers
                    .iter()
                    .any(|p| p.name == selection.provider && p.registered) =>
            {
                (selection.provider, selection.model)
            }
            _ => self
                .catalog()
                .resolve_default_model(settings.provider.as_str(), &settings.model),
        };
        let provider = self.drivers.build(&providers, &name, &model, settings);
        *self.hub.default.write().await = match provider {
            Ok(provider) => ProviderSlot {
                provider,
                name,
                model,
            },
            Err(error) => {
                tracing::warn!(%error, "reloaded default provider unavailable");
                ProviderSlot::unregistered()
            }
        };
    }

    /// Build every slot's driver again: the default's from the registry, a
    /// session's from `per_session`, the list that session sees. A session
    /// missing from `per_session` keeps the driver it has.
    pub(crate) async fn rebuild_slots(
        &self,
        per_session: &HashMap<String, Vec<ProviderConfig>>,
        settings: &Settings,
    ) {
        let providers = self.registry().await;
        self.hub
            .rebuild_with(|session, name, model| {
                let list: &[ProviderConfig] = match session {
                    None => &providers,
                    Some(id) => per_session
                        .get(id)
                        .ok_or_else(|| anyhow!("session {id} has no provider list"))?,
                };
                self.drivers.build(list, name, model, settings)
            })
            .await;
    }

    /// Resolve a driver for a given (provider_name, model) pair, reusing the
    /// parent's when it matches and caching new constructions so a 4-member
    /// team doesn't rebuild the same driver 4 times.
    pub(crate) async fn resolve(
        &self,
        parent: &ProviderSlot,
        provider_name: &str,
        model: &str,
        settings: &Settings,
    ) -> Result<ProviderHandle> {
        // Fast path: the parent's provider already serves this combo.
        if parent.name == provider_name && parent.model == model {
            return Ok(parent.provider.clone());
        }
        let providers = self.registry().await;
        self.hub
            .cached(provider_name, model, || {
                self.drivers
                    .build(&providers, provider_name, model, settings)
            })
            .await
    }

    /// Verify that `model` is a known model for `provider_name`. Checks
    /// the live model cache first (populated by the provider's live model
    /// fetch on session open / provider switch), then falls back to the
    /// statically configured list. Returns Err with the known list in
    /// the message so the lead can self-correct.
    ///
    /// Skipped silently when neither source has any models for the
    /// provider — that means we have no ground truth, and rejecting
    /// would be worse than letting the upstream API return its own
    /// error.
    pub(crate) async fn validate_model(&self, provider_name: &str, model: &str) -> Result<()> {
        let (mut known, _) = self.menu(provider_name).await;
        if known.iter().any(|m| m == model) {
            return Ok(());
        }
        // An empty list is no ground truth, so don't reject.
        if known.is_empty() {
            return Ok(());
        }
        known.sort();
        Err(anyhow!(
            "model '{model}' is not available on provider '{provider_name}'. \
             Known models: {}. Omit the model override to use the agent's default.",
            known.join(", ")
        ))
    }

    /// The model list `provider` served last, when it served one.
    pub(crate) async fn cached_models(&self, provider: &str) -> Option<Vec<String>> {
        self.models_cache.read().await.get(provider).cloned()
    }

    /// A driver that lists the models of `provider`, and whether that list
    /// doubles as a key check. `None`, logged, when the provider is unknown,
    /// not registered (catalog entries are never probed or env-sniffed, issue
    /// #82) or cannot be built.
    pub(crate) async fn model_list_driver(
        &self,
        provider: &str,
        settings: &Settings,
    ) -> Option<(ProviderHandle, bool)> {
        let providers = self.registry().await;
        let Some(cfg) = providers.iter().find(|p| p.name == provider) else {
            tracing::debug!(provider = %provider, "skipping model refresh (unknown provider)");
            return None;
        };
        if !cfg.registered {
            tracing::debug!(provider = %provider, "skipping model refresh (not registered)");
            return None;
        }
        match self.drivers.build(&providers, provider, "", settings) {
            Ok(driver) => Some((driver, self.drivers.kinds.probes_key(&cfg.kind))),
            Err(error) => {
                tracing::warn!(
                    provider = %provider,
                    error = %error,
                    "skipping model refresh (the provider cannot be built)"
                );
                None
            }
        }
    }

    /// Keep what `provider` answered when asked for its models: the list,
    /// the context windows it serves and, when `probes_key`, whether it took
    /// the key.
    pub(crate) async fn record_model_listing(
        &self,
        provider: &str,
        probes_key: bool,
        listing: rb_providers::ModelListing,
    ) {
        use rb_providers::ModelListing;
        match listing {
            ModelListing::Listed(list) => {
                if probes_key {
                    // A 2xx means the endpoint accepted the key for this plan.
                    self.key_checks
                        .write()
                        .await
                        .insert(provider.to_string(), KeyCheck::Verified);
                }
                // Served context windows override the registry limit for this
                // provider (issue #96). They go in before the slug list so a
                // meter reading right after the refresh sees the real limit,
                // and a list whose entries state none must not wipe limits
                // known before.
                let catalog = self.catalog();
                if !list.context_windows.is_empty() {
                    catalog.set_served_windows(provider, list.context_windows);
                }
                if !list.slugs.is_empty() {
                    catalog.set_served_slugs(provider, list.slugs.clone());
                }
                // The user's overrides sit over what was just served, and a
                // model-list function of theirs sees the new list. It may
                // run Lua for up to its budget, so not on a runtime worker.
                {
                    let (catalog, name) = (catalog.clone(), provider.to_string());
                    let _ =
                        tokio::task::spawn_blocking(move || catalog.refresh_lua_layer(&name)).await;
                }
                if list.slugs.is_empty() {
                    tracing::warn!(
                        provider = %provider,
                        "model refresh returned empty list; cache unchanged"
                    );
                } else {
                    tracing::info!(
                        provider = %provider,
                        count = list.slugs.len(),
                        "model cache updated"
                    );
                    self.models_cache
                        .write()
                        .await
                        .insert(provider.to_string(), list.slugs);
                }
            }
            ModelListing::AuthRejected => {
                // The key exists but this endpoint/plan rejects it, which the
                // provider picker shows apart from a missing key.
                tracing::warn!(provider = %provider, "provider rejected the key");
                if probes_key {
                    self.key_checks
                        .write()
                        .await
                        .insert(provider.to_string(), KeyCheck::Rejected);
                }
            }
            ModelListing::Unavailable => {
                // Inconclusive (network, timeout, 5xx, not signed in): leave
                // any prior outcome in place rather than demoting a key that
                // was verified before.
                tracing::warn!(
                    provider = %provider,
                    "model refresh inconclusive; verification unchanged"
                );
            }
            ModelListing::Unsupported => {
                tracing::debug!(
                    provider = %provider,
                    "skipping model refresh (the provider has no model list)"
                );
            }
        }
    }

    /// A fresh sign-in may be a different account. Neither the saved served
    /// list nor its context windows are valid until that account is queried.
    pub(crate) async fn invalidate_chatgpt_models(&self) {
        const PROVIDER: &str = "openai-chatgpt";
        if let Err(error) = rb_providers::openai_models::save_served_cache(
            &self.drivers.paths.cache_dir,
            PROVIDER,
            &[],
        ) {
            tracing::warn!(%error, "could not invalidate saved ChatGPT models");
        }
        self.models_cache.write().await.remove(PROVIDER);
        self.catalog().set_served_windows(PROVIDER, HashMap::new());
    }

    /// A once-per-session notice when the backend serves `model` with a
    /// different context window than the registry/API figure (issue #96). The
    /// dead-session symptom was a `context_length_exceeded` at ~360k while the
    /// meter showed a 1.05M ceiling; surfacing the real limit is the fix. Logs
    /// a tracing warning and returns a transient [`ServerEvent::Info`] the
    /// caller folds into its event batch. Returns `None` when the limits match,
    /// either is unknown, or this session was already warned for this model.
    pub(crate) async fn context_window_notice(
        &self,
        session_id: &str,
        provider: &str,
        model: &str,
    ) -> Option<ServerEvent> {
        let catalog = self.catalog();
        let stated = catalog.lua_context_window(provider, model);
        let served = catalog.served_context_window(provider, model);
        let registry = catalog.registry_context_window(provider, model);
        // The window in use, against the figure the provider gives for it.
        let (window, other) = match stated {
            Some(stated) => (stated, served.or(registry)?),
            None => (served?, registry?),
        };
        if window == other {
            return None;
        }
        let key = (
            session_id.to_string(),
            provider.to_string(),
            model.to_string(),
        );
        if !self.ctx_window_warned.write().await.insert(key) {
            return None;
        }
        if let Some(stated) = stated {
            let source = if served.is_some() { "serves" } else { "lists" };
            let message = if stated > other {
                format!(
                    "{model}: context window {} (init.lua) is larger than the {} the provider \
                     {source}; requests past that limit will fail.",
                    fmt_token_limit(stated),
                    fmt_token_limit(other),
                )
            } else {
                format!(
                    "{model}: context window {} (init.lua); the provider {source} {}.",
                    fmt_token_limit(stated),
                    fmt_token_limit(other),
                )
            };
            return Some(ServerEvent::Info { message });
        }
        let (served, registry) = (window, other);
        tracing::warn!(
            provider = %provider,
            model = %model,
            served,
            registry,
            "served context window differs from registry; using served limit"
        );
        Some(ServerEvent::Info {
            message: format!(
                "{model}: subscription serves a {} context window \
                 (registry/API lists {}); using {}.",
                fmt_token_limit(served),
                fmt_token_limit(registry),
                fmt_token_limit(served),
            ),
        })
    }

    /// The models `/model` offers for `provider` and where the list came
    /// from: the list the endpoint served, else the provider's models with
    /// the registry's, then the user's `models` option over either. Empty
    /// when the provider is unknown. Validation reads this too, so a model
    /// the list offers is a model a switch or a spawn accepts.
    async fn menu(&self, provider: &str) -> (Vec<String>, ModelListSource) {
        if let Some(mut served) = self.cached_models(provider).await {
            self.catalog().apply_menu(provider, &mut served);
            return (served, ModelListSource::Cached);
        }
        // Registry-enriched catalogue: unions the provider's Lua models with
        // models.dev entries so newly published upstream models surface in
        // /model even for native drivers (issue #73). Falls back to the raw
        // Lua list when the catalogue degraded to empty at startup or does
        // not know the provider.
        let configured = match self
            .catalog()
            .list_models_for_provider(provider)
            .filter(|m| !m.is_empty())
        {
            Some(m) => m,
            None => {
                let providers = self.registry().await;
                rb_providers::available_models(provider, &providers)
            }
        };
        (configured, ModelListSource::Configured)
    }

    /// The models of `provider`, or of the provider `session_id` talks to.
    /// `current` is the session's model when the list is for its provider.
    /// With no session the selection is the one a new session gets.
    pub(crate) async fn list_models(
        &self,
        provider: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<ModelListing> {
        let registry = self.registry().await;
        self.list_models_in(provider, session_id, &registry).await
    }

    pub(crate) async fn list_models_in(
        &self,
        provider: Option<&str>,
        session_id: Option<&str>,
        registry: &[ProviderConfig],
    ) -> Result<ModelListing> {
        let (active_provider, active_model) = self.listing_selection(session_id).await;
        let provider_name = provider.unwrap_or(&active_provider).to_string();
        // An explicit `/model <provider>` (or a raw ListModels IPC) must not
        // enumerate an unregistered catalog provider's static model list —
        // gate it with the same actionable error as switching (issue #82/#83).
        // The aggregated (`None`) path already filters to registered providers
        // upstream, and the active provider is always registered.
        let entry = provider
            .map(|name| check_switchable(registry, name))
            .transpose()?;
        let current = match entry {
            Some(cfg) if provider_name != active_provider => cfg.default_model.clone(),
            _ => active_model,
        };
        let (mut models, source) = self.menu(&provider_name).await;
        // A custom endpoint can declare a default without listing any
        // other models. A served menu, even if filtered, stays authoritative.
        if models.is_empty()
            && source == ModelListSource::Configured
            && let Some(cfg) = entry
            && cfg.models.is_empty()
            && cfg.model_overrides.is_empty()
            && !cfg.default_model.is_empty()
        {
            models.push(cfg.default_model.clone());
        }
        if models.is_empty() {
            return Err(anyhow!("provider {provider_name} lists no models"));
        }

        let context_window = self.catalog().context_window(&provider_name, &current);
        let details = self.model_details(&provider_name, &models, "");
        Ok(ModelListing {
            provider: provider_name,
            models,
            current,
            source,
            context_window,
            details,
        })
    }

    /// What the catalog knows of each of `models` of `provider`, keyed by
    /// `prefix` and the model's name (`""` for a bare list, `"zai/"` for the
    /// aggregate). A model the catalog knows nothing of has no entry.
    fn model_details(
        &self,
        provider: &str,
        models: &[String],
        prefix: &str,
    ) -> BTreeMap<String, ModelDetail> {
        let catalog = self.catalog();
        models
            .iter()
            .filter_map(|model| {
                let info = catalog.effective_info(provider, model);
                let context_window = catalog.context_window(provider, model);
                let detail = ModelDetail {
                    context_window,
                    input_per_mtok: info.as_ref().and_then(|i| i.input_price_per_mtok),
                    output_per_mtok: info.as_ref().and_then(|i| i.output_price_per_mtok),
                    reasoning: info.as_ref().is_some_and(|i| i.supports_reasoning),
                    vision: info
                        .as_ref()
                        .is_some_and(|i| i.vision_known && i.supports_vision),
                };
                (detail != ModelDetail::default()).then(|| (format!("{prefix}{model}"), detail))
            })
            .collect()
    }

    /// Aggregate the model lists of *every* registered provider into a single
    /// flat, provider-qualified list (e.g. `zai/glm-5`, `anthropic/claude-...`).
    ///
    /// Each provider's models are sourced through the existing per-provider
    /// [`Self::list_models`] path (so its data-source logic — cache vs.
    /// configured — is the single owner of that decision), then prefixed with
    /// `"<provider>/"`. A provider that fails to resolve any models is skipped
    /// rather than aborting the whole aggregation. `current` stays the *bare*
    /// active model name (matching the single-provider `ModelList` and the
    /// `ModelChanged`/`ProviderChanged` events), since downstream consumers of
    /// `snapshot.model.current` — e.g. the dictation context — expect an
    /// unqualified model id; the picker keys off values, not `current`.
    ///
    /// Only *registered* providers are spanned (issue #82) — catalog entries the
    /// user has not registered never appear, replacing the interim auth-presence
    /// filter from #80. The explicit `/model <provider>/<model>` form is
    /// unaffected — it still targets any provider and surfaces an actionable
    /// error naming the register() line.
    pub(crate) async fn list_models_all_providers(&self, session_id: Option<&str>) -> ModelListing {
        let (active_provider, active_model) = self.listing_selection(session_id).await;

        let mut all_models = Vec::new();
        let mut all_details = BTreeMap::new();
        let providers = self.registry().await;
        for cfg in providers.iter() {
            if !cfg.registered {
                tracing::debug!(
                    provider = %cfg.name,
                    "skipping unregistered provider in aggregated model list"
                );
                continue;
            }
            match self
                .list_models_in(Some(&cfg.name), session_id, &providers)
                .await
            {
                Ok(ModelListing {
                    provider,
                    models,
                    details,
                    ..
                }) => {
                    for m in models {
                        all_models.push(format!("{provider}/{m}"));
                    }
                    all_details.extend(
                        details
                            .into_iter()
                            .map(|(model, detail)| (format!("{provider}/{model}"), detail)),
                    );
                }
                Err(e) => {
                    tracing::debug!(
                        provider = %cfg.name,
                        error = %e,
                        "skipping provider in aggregated model list"
                    );
                }
            }
        }

        let context_window = self
            .catalog()
            .context_window(&active_provider, &active_model);
        ModelListing {
            provider: "all".to_string(),
            models: all_models,
            current: active_model,
            source: ModelListSource::Configured,
            context_window,
            details: all_details,
        }
    }

    /// The set of models a provider offers, sourced through the *same*
    /// [`Self::list_models`] path the `/model` picker lists from — so listing
    /// and validation can never disagree. This matters once #73 folds
    /// registry-catalog models into `list_models`: a registry-only model shown
    /// in the picker must also validate here. Returns an empty vec when the
    /// provider yields no list.
    pub(crate) async fn models_for_provider(&self, provider: &str) -> Vec<String> {
        self.list_models(Some(provider), None)
            .await
            .map(|listing| listing.models)
            .unwrap_or_default()
    }

    /// Provider names that should be endpoint-probed: *registered* providers
    /// of a kind whose model list checks the key, with a base URL and a
    /// credential that are not already verified. Catalog entries are never
    /// probed (issue #82). Used by the picker's `VerifyProviders` pass.
    pub(crate) async fn to_verify(&self, settings: &Settings) -> Vec<String> {
        let mut candidates = Vec::new();
        for p in self.registry().await.iter() {
            if p.registered
                && self.drivers.kinds.probes_key(&p.kind)
                && p.base_url.is_some()
                && self.drivers.credential_present(p, settings)
            {
                candidates.push(p.clone());
            }
        }
        let checks = self.key_checks.read().await;
        candidates
            .iter()
            .filter(|p| !matches!(checks.get(&p.name), Some(KeyCheck::Verified)))
            .map(|p| p.name.clone())
            .collect()
    }

    /// Every provider of the registry with its auth status: whether the
    /// entry's credential source holds a credential, stored-token presence
    /// for the OAuth provider (`oauth_status`), and, for kinds whose model
    /// list checks the key, the recorded endpoint-verification outcome.
    pub(crate) async fn infos(
        &self,
        settings: &Settings,
        oauth_status: rb_providers::auth::OpenAiLoginStatus,
    ) -> Vec<ProviderInfo> {
        let checks = self.key_checks.read().await.clone();
        let mut providers = Vec::new();
        for p in self.registry().await.iter() {
            // Catalog (unregistered) entries are never env-sniffed or
            // probed (issue #82): pass placeholder inputs — derive_auth_status
            // short-circuits them to NotRegistered before reading these.
            let key_present = p.registered && self.drivers.credential_present(p, settings);
            let key_check = if p.registered && self.drivers.kinds.probes_key(&p.kind) && key_present
            {
                checks.get(&p.name).copied().unwrap_or(KeyCheck::Unverified)
            } else {
                KeyCheck::NotApplicable
            };
            let auth =
                crate::provider_status::derive_auth_status(p, key_present, oauth_status, key_check);
            providers.push(ProviderInfo {
                name: p.name.clone(),
                description: p.description(),
                kind: p.kind.to_string(),
                source: p.source.as_str().to_string(),
                register_env_var: p.api_key_env().map(str::to_string),
                auth,
            });
        }
        providers
    }

    /// The revision of daemon-observed changes to credentials and
    /// registrations.
    pub(crate) fn usage_epoch(&self) -> u64 {
        self.usage_epoch.load(Ordering::SeqCst)
    }

    /// Say credentials or registrations changed.
    pub(crate) fn bump_usage_epoch(&self) {
        self.usage_epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// Account-wide subscription usage of the registered providers of
    /// `registry`, without changing what `session_id` talks to. Unsupported
    /// kinds are not built (and thus never trigger credential reads or login).
    pub(crate) async fn usage(
        &self,
        session_id: &str,
        registry: &[ProviderConfig],
        settings: &Settings,
    ) -> BTreeMap<String, rb_schema::usage::ProviderUsage> {
        let current = self.hub.selection(session_id).await;
        let candidates: Vec<_> = registry
            .iter()
            .filter(|p| p.registered)
            .map(|p| {
                let name = p.name.clone();
                let provider = if p.kind.to_string() != "openai-codex" {
                    None
                } else if matches!(
                    p.auth,
                    rb_providers::config::AuthMethod::Command { .. }
                        | rb_providers::config::AuthMethod::Function { .. }
                ) {
                    Some(Err(anyhow!("credential helper not run for usage query")))
                } else if name == current.name {
                    Some(Ok(current.provider.clone()))
                } else {
                    Some(
                        self.drivers
                            .build(registry, &name, &p.default_model, settings),
                    )
                };
                (name, provider)
            })
            .collect();
        usage::fetch_provider_usage(candidates, std::time::Duration::from_secs(5)).await
    }
}
