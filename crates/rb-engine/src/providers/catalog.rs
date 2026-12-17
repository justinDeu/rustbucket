//! The model catalog, built off the daemon's accept path.
//!
//! Building the catalog parses the models.dev cache in the data dir: 5.7 MB
//! and 235 providers once a daemon has fetched it, against the 6.7 KB bundled
//! snapshot on a first run. At boot that took the daemon from 8 ms to 80 to
//! 94 ms before it accepted a connection. Nothing in the handshake needs the
//! catalog, so boot starts the build on a thread of its own and the daemon
//! listens at once. The first reader that needs the catalog before the
//! thread is done waits for it: no reader ever sees an empty or partial one.
//!
//! The registry itself needs nothing from the daemon VM, so its read starts
//! before the VM is built ([`RegistryRead`]) and the catalog build takes it.

use rb_providers::models::ModelsSource;
use rb_providers::models::merge::ModelCatalog;
use rb_providers::models::types::Registry;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;

/// The models.dev registry from the cache or the bundled snapshot, read on a
/// thread of its own. Taken once, by the catalog build, which then drops it.
///
/// It starts from the settings before the daemon VM, whose `rb.opt.models`
/// can name another registry file. A take for a source that reads another
/// file than the one read reads that file instead.
pub(crate) struct RegistryRead {
    source: ModelsSource,
    read: Mutex<Option<JoinHandle<Registry>>>,
}

impl RegistryRead {
    /// Start reading the registry `source` names. Returns at once.
    pub(crate) fn start(source: ModelsSource) -> Self {
        let thread_source = source.clone();
        let read = std::thread::Builder::new()
            .name("rb-model-registry".into())
            .spawn(move || rb_providers::models::load_cached_or_bundled(&thread_source))
            .inspect_err(|error| tracing::warn!(%error, "could not start the registry thread"))
            .ok();
        Self {
            source,
            read: Mutex::new(read),
        }
    }

    /// The registry from `source`: the one the thread read when `source`
    /// reads the same file. A second take, or one after the thread failed,
    /// reads it here.
    pub(crate) fn take(&self, source: &ModelsSource) -> Registry {
        // The sync load reads only the override or the data dir's cache; the
        // url and the fetch switch are the refresh's business.
        let same_file = source.path_override == self.source.path_override
            && source.cache_dir == self.source.cache_dir;
        let read = self.read.lock().unwrap_or_else(|e| e.into_inner()).take();
        read.filter(|_| same_file)
            .and_then(|read| read.join().ok())
            .unwrap_or_else(|| rb_providers::models::load_cached_or_bundled(source))
    }
}

/// The rules the user states for a model's reasoning, read from whichever
/// catalog is current when a request goes out. Drivers hold it, so a reload
/// that swaps the catalog changes what they apply. A request sent while the
/// first catalog is still building carries no rules: the build is never
/// waited for from the send path.
#[derive(Default)]
pub(crate) struct CatalogPolicies {
    cell: std::sync::RwLock<Option<Arc<CatalogCell>>>,
}

impl CatalogPolicies {
    pub(crate) fn set(&self, cell: Arc<CatalogCell>) {
        *self.cell.write().unwrap_or_else(|e| e.into_inner()) = Some(cell);
    }
}

impl rb_providers::models::overrides::EffortSource for CatalogPolicies {
    fn policy(
        &self,
        provider: &str,
        model: &str,
    ) -> Option<rb_providers::models::overrides::EffortPolicy> {
        self.cell
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()?
            .try_get()?
            .effort_policy(provider, model)
    }

    fn transport(&self, provider: &str, model: &str) -> rb_providers::TransportLimits {
        self.transport_against(provider, model, rb_providers::TransportLimits::from_env())
    }
}

impl CatalogPolicies {
    /// [`EffortSource::transport`](rb_providers::models::overrides::EffortSource::transport)
    /// against the limits the environment states, given as `env` so a test
    /// names them instead of inheriting the host's variables.
    fn transport_against(
        &self,
        provider: &str,
        model: &str,
        env: rb_providers::TransportLimits,
    ) -> rb_providers::TransportLimits {
        let stated = self
            .cell
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|cell| cell.try_get())
            .map(|catalog| catalog.transport_limits(provider, model))
            .unwrap_or_default();
        without_env_set(stated, env)
    }
}

/// `limits` without the fields `env` states: the variables are a run-level
/// override that beats the model's and the provider's limits, and the
/// driver's own limits already hold their values. A variable that did not
/// parse is not in `env`, so the stated limits stand.
pub(crate) fn without_env_set(
    mut limits: rb_providers::TransportLimits,
    env: rb_providers::TransportLimits,
) -> rb_providers::TransportLimits {
    if env.max_retries.is_some() {
        limits.max_retries = None;
    }
    if env.max_retry_delay_secs.is_some() {
        limits.max_retry_delay_secs = None;
    }
    if env.stream_idle_timeout_secs.is_some() {
        limits.stream_idle_timeout_secs = None;
    }
    limits
}

type Build = Box<dyn Fn() -> ModelCatalog + Send + Sync>;

/// One catalog, built at most once, by whichever comes first: the boot
/// thread or a reader.
pub(crate) struct CatalogCell {
    catalog: OnceLock<Arc<ModelCatalog>>,
    /// Kept after the build: if it panicked, the next reader runs it again
    /// rather than reading an empty catalog.
    build: Option<Build>,
}

impl CatalogCell {
    /// A cell holding `catalog`.
    pub(crate) fn ready(catalog: ModelCatalog) -> Arc<Self> {
        Arc::new(Self {
            catalog: OnceLock::from(Arc::new(catalog)),
            build: None,
        })
    }

    /// A cell whose catalog `build` makes, started now on a thread of its
    /// own. Returns before the build is done.
    pub(crate) fn building(build: impl Fn() -> ModelCatalog + Send + Sync + 'static) -> Arc<Self> {
        let cell = Arc::new(Self {
            catalog: OnceLock::new(),
            build: Some(Box::new(build)),
        });
        let prefetch = cell.clone();
        let spawned = std::thread::Builder::new()
            .name("rb-model-catalog".into())
            .spawn(move || {
                prefetch.get();
                // After the catalog is out, so no reader waits on the trim.
                release_freed_heap();
            });
        if let Err(error) = spawned {
            // The first reader builds it instead.
            tracing::warn!(%error, "could not start the model catalog thread");
        }
        cell
    }

    /// The catalog. Blocks while another thread builds it; builds it here
    /// when nothing has started yet.
    pub(crate) fn get(&self) -> Arc<ModelCatalog> {
        self.catalog
            .get_or_init(|| {
                let build = self
                    .build
                    .as_ref()
                    .expect("a cell without a catalog has a build");
                Arc::new(build())
            })
            .clone()
    }

    /// The catalog if it is built, without waiting for it.
    pub(crate) fn try_get(&self) -> Option<Arc<ModelCatalog>> {
        self.catalog.get().cloned()
    }

    /// Whether the catalog is built, without waiting for it.
    #[cfg(test)]
    pub(crate) fn is_built(&self) -> bool {
        self.catalog.get().is_some()
    }
}

/// Return the heap a one-time large parse freed to the system. glibc keeps
/// freed heap mapped, so the daemon stayed at the parse's high-water mark
/// for its whole life. Idle daemon RSS, release, 5.7 MB registry, load 3 to
/// 5: 76 to 111 MB with the cached registry and 79 to 82 MB on a first run
/// that fetches it, before the parse got cheaper; 39 and 48 MB after, with
/// no trim; 33 and 36 MB with this trim. A fresh daemon holding an
/// 805-message session went from 62 to 57 MB with it.
pub(crate) fn release_freed_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim has no preconditions. It only returns free pages
    // and takes the arena locks it needs.
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_providers::models::merge::ModelSelection;
    use rb_providers::models::types::Registry;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    fn catalog_with_default(model: &str) -> ModelCatalog {
        ModelCatalog::build(
            Vec::new(),
            &Registry::default(),
            ModelSelection::new(Some(format!("p/{model}")), None),
        )
    }

    #[test]
    fn building_returns_before_the_build_is_done_and_readers_wait_for_it() {
        let (release, gate) = mpsc::channel::<()>();
        let gate = std::sync::Mutex::new(gate);
        let builds = Arc::new(AtomicUsize::new(0));
        let counted = builds.clone();
        let cell = CatalogCell::building(move || {
            gate.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .expect("the test releases the build");
            counted.fetch_add(1, Ordering::SeqCst);
            catalog_with_default("built")
        });
        // Boot got its cell back while the build is held.
        assert!(!cell.is_built());

        let readers: Vec<_> = (0..4)
            .map(|_| {
                let cell = cell.clone();
                std::thread::spawn(move || cell.get().selection().default_model.clone())
            })
            .collect();
        #[expect(
            clippy::disallowed_methods,
            reason = "ratchet: a test sleeps instead of waiting on a signal"
        )]
        std::thread::sleep(Duration::from_millis(50));
        assert!(!cell.is_built(), "no reader got a catalog before the build");
        release.send(()).unwrap();

        for reader in readers {
            assert_eq!(reader.join().unwrap().as_deref(), Some("p/built"));
        }
        assert_eq!(builds.load(Ordering::SeqCst), 1, "built exactly once");
    }

    #[test]
    fn a_build_that_panicked_runs_again_for_the_next_reader() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counted = attempts.clone();
        let cell = Arc::new(CatalogCell {
            catalog: OnceLock::new(),
            build: Some(Box::new(move || {
                if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("first build fails");
                }
                catalog_with_default("second")
            })),
        });
        let first = cell.clone();
        assert!(std::thread::spawn(move || first.get()).join().is_err());
        assert_eq!(
            cell.get().selection().default_model.as_deref(),
            Some("p/second")
        );
    }

    #[test]
    fn a_registry_read_is_taken_once_and_then_read_again() {
        let dir = rb_testing::TestDir::new();
        std::fs::write(
            rb_providers::models::cache_path(dir.path()),
            r#"{ "cachedco": { "models": { "m": {} } } }"#,
        )
        .unwrap();
        let source = ModelsSource {
            cache_dir: dir.path().to_path_buf(),
            path_override: None,
            url: None,
            fetch_enabled: false,
        };
        let read = RegistryRead::start(source.clone());
        assert!(read.take(&source).providers.contains_key("cachedco"));
        // The thread's registry is gone; a retry of a failed build still
        // gets the registry, not an empty one.
        assert!(read.take(&source).providers.contains_key("cachedco"));
    }

    #[test]
    fn a_registry_read_for_another_source_reads_that_source() {
        let dir = rb_testing::TestDir::new();
        std::fs::write(
            rb_providers::models::cache_path(dir.path()),
            r#"{ "cachedco": { "models": { "m": {} } } }"#,
        )
        .unwrap();
        let named = dir.path().join("named.json");
        std::fs::write(&named, r#"{ "namedco": { "models": { "m": {} } } }"#).unwrap();
        let before_vm = ModelsSource {
            cache_dir: dir.path().to_path_buf(),
            path_override: None,
            url: None,
            fetch_enabled: false,
        };
        let read = RegistryRead::start(before_vm.clone());
        // init.lua named a file through `rb.opt.models.registry.path`.
        let after_vm = ModelsSource {
            path_override: Some(named),
            ..before_vm
        };
        let registry = read.take(&after_vm);
        assert!(registry.providers.contains_key("namedco"));
        assert!(!registry.providers.contains_key("cachedco"));
    }

    #[test]
    fn a_registry_read_serves_a_source_that_reads_the_same_file() {
        let dir = rb_testing::TestDir::new();
        let cache = rb_providers::models::cache_path(dir.path());
        std::fs::write(&cache, r#"{ "firstco": { "models": { "m": {} } } }"#).unwrap();
        let before_vm = ModelsSource {
            cache_dir: dir.path().to_path_buf(),
            path_override: None,
            url: None,
            fetch_enabled: true,
        };
        let read = RegistryRead::start(before_vm.clone());
        let registry_of_thread = read.read.lock().unwrap().take().unwrap().join().unwrap();
        assert!(registry_of_thread.providers.contains_key("firstco"));
        // Put the thread's read back and change the file under it: a take
        // that rereads would see the change.
        *read.read.lock().unwrap() = Some(std::thread::spawn(move || registry_of_thread));
        std::fs::write(&cache, r#"{ "secondco": { "models": { "m": {} } } }"#).unwrap();
        // init.lua changed only the url and the fetch switch.
        let after_vm = ModelsSource {
            url: Some("http://127.0.0.1:9/api.json".into()),
            fetch_enabled: false,
            ..before_vm
        };
        assert!(read.take(&after_vm).providers.contains_key("firstco"));
    }

    fn provider_with_transport(
        provider: rb_providers::TransportLimits,
        model: rb_providers::TransportLimits,
    ) -> rb_providers::config::ProviderConfig {
        use rb_providers::config::{AuthMethod, ProviderConfig, ProviderKind, ProviderSource};
        use rb_providers::models::overrides::ModelOverride;
        let mut cfg = ProviderConfig {
            name: "p".into(),
            kind: ProviderKind::OPENAI_COMPAT,
            base_url: Some("https://example.test".into()),
            auth: AuthMethod::None,
            default_model: "m".into(),
            models: vec![],
            registered: true,
            source: ProviderSource::Lua,
            registry_filter: None,
            billing: Default::default(),
            headers: Default::default(),
            auth_base_url: None,
            tls: Default::default(),
            options: Default::default(),
            model_overrides: Default::default(),
            transport: provider,
        };
        cfg.model_overrides.models.insert(
            "m".into(),
            ModelOverride {
                transport: model,
                ..Default::default()
            },
        );
        cfg
    }

    fn limits(retries: Option<u32>, idle: Option<u64>) -> rb_providers::TransportLimits {
        rb_providers::TransportLimits {
            max_retries: retries,
            max_retry_delay_secs: None,
            stream_idle_timeout_secs: idle,
        }
    }

    fn policies_over(cfg: rb_providers::config::ProviderConfig) -> CatalogPolicies {
        use rb_providers::models::overrides::EffortSource as _;
        let policies = CatalogPolicies::default();
        policies.set(CatalogCell::ready(ModelCatalog::build(
            vec![cfg],
            &Registry::default(),
            ModelSelection::default(),
        )));
        // The environment of the test run decides nothing here.
        assert!(policies.policy("p", "m").is_none());
        policies
    }

    #[test]
    fn a_request_gets_the_model_limits_over_the_providers_field_by_field() {
        let policies = policies_over(provider_with_transport(
            limits(Some(2), Some(120)),
            limits(Some(6), None),
        ));
        // The environment states nothing, whatever the host's shell sets.
        let none = limits(None, None);
        assert_eq!(
            policies.transport_against("p", "m", none),
            limits(Some(6), Some(120))
        );
        // Another model of the provider gets the provider's.
        assert_eq!(
            policies.transport_against("p", "other", none),
            limits(Some(2), Some(120))
        );
        // A provider the catalog does not know states nothing.
        assert_eq!(
            policies.transport_against("q", "m", none),
            limits(None, None)
        );
    }

    #[test]
    fn a_catalog_swap_changes_what_the_next_request_carries() {
        let none = limits(None, None);
        let policies = policies_over(provider_with_transport(
            limits(None, None),
            limits(Some(1), None),
        ));
        assert_eq!(
            policies.transport_against("p", "m", none).max_retries,
            Some(1)
        );
        policies.set(CatalogCell::ready(ModelCatalog::build(
            vec![provider_with_transport(
                limits(None, None),
                limits(Some(8), None),
            )],
            &Registry::default(),
            ModelSelection::default(),
        )));
        assert_eq!(
            policies.transport_against("p", "m", none).max_retries,
            Some(8)
        );
    }

    #[test]
    fn an_environment_variable_beats_the_model_and_the_provider() {
        let stated = limits(Some(6), Some(1800));
        assert_eq!(
            without_env_set(stated, limits(Some(0), None)),
            limits(None, Some(1800))
        );
        assert_eq!(
            without_env_set(stated, limits(None, Some(5))),
            limits(Some(6), None)
        );
        assert_eq!(without_env_set(stated, limits(None, None)), stated);
        assert_eq!(
            without_env_set(stated, limits(Some(1), Some(1))),
            limits(None, None)
        );
    }

    #[test]
    fn an_unparseable_environment_variable_leaves_the_stated_limits() {
        let env = |value: &'static str| {
            rb_providers::TransportLimits::from_vars(|_| Some(value.into()), |_, _| {})
        };
        for bad in ["abc", "-1", "", "1.5"] {
            assert_eq!(
                without_env_set(limits(Some(6), Some(1800)), env(bad)),
                limits(Some(6), Some(1800))
            );
        }
        let all = rb_providers::TransportLimits {
            max_retry_delay_secs: Some(7),
            ..limits(Some(7), Some(7))
        };
        assert_eq!(env("7"), all);
        assert_eq!(without_env_set(all, env("7")), limits(None, None));
    }

    #[test]
    fn a_ready_cell_never_builds() {
        let cell = CatalogCell::ready(catalog_with_default("ready"));
        assert!(cell.is_built());
        assert_eq!(
            cell.get().selection().default_model.as_deref(),
            Some("p/ready")
        );
    }
}
