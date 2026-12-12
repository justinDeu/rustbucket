//! The small model tools may call for a bounded job, such as `web_fetch`
//! extracting an answer from a page. The user names it with the `small_model`
//! global of `init.lua`. Without one, tools do their job without a model.

use crate::config::Settings;
use crate::config::providers::ProviderConfig;
use crate::providers::{Drivers, ProviderSlot};
use crate::{Engine, SessionRuntime};
use anyhow::{Result, anyhow};
use futures_util::StreamExt;
use rb_agent::host::ProviderHandle;
use rb_providers::ReasoningEffort;
use rb_providers::{ProviderEvent, ProviderMessage, ProviderRequest, SystemBlock};
use rb_schema::transcript::{ContentBlock, Role};
use rb_tools::ToolState;
use rb_tools::small_model::{SmallModel, SmallModelHandle};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Output budget of one call. The answers are short, and a small model has
/// no need to reason before giving one.
const MAX_TOKENS: u32 = 4_000;

/// A provider and the model it was built for.
struct ProviderSmallModel {
    provider: ProviderHandle,
    model: String,
}

#[async_trait::async_trait]
impl SmallModel for ProviderSmallModel {
    async fn complete(
        &self,
        system: &str,
        user: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<String> {
        let request = ProviderRequest {
            model: self.model.clone(),
            system: vec![SystemBlock {
                text: system.to_string(),
                cache: false,
            }],
            messages: vec![ProviderMessage {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: user.to_string(),
                }],
            }],
            max_tokens: Some(MAX_TOKENS),
            reasoning_effort: ReasoningEffort::Low,
            ..Default::default()
        };
        let exchange = async {
            let mut stream = self.provider.send(request).await?;
            let mut text = String::new();
            while let Some(event) = stream.next().await {
                match event? {
                    ProviderEvent::TextDelta { text: delta } => text.push_str(&delta),
                    ProviderEvent::MessageStop { .. } => break,
                    _ => {}
                }
            }
            anyhow::Ok(text)
        };
        let text = match cancel {
            Some(token) => tokio::select! {
                biased;
                () = token.cancelled() => return Err(anyhow!("cancelled")),
                result = exchange => result?,
            },
            None => exchange.await?,
        };
        if text.trim().is_empty() {
            return Err(anyhow!("the small model returned no text"));
        }
        Ok(text)
    }
}

pub(crate) struct LiveRepoGuard {
    pub(crate) mode: Arc<std::sync::Mutex<String>>,
    pub(crate) engine: Arc<rb_tools::permissions::PermissionEngine>,
}

impl rb_tools::exec::ExecWrapper for LiveRepoGuard {
    fn wrap(
        &self,
        spec: rb_tools::exec::ProcessSpec,
    ) -> std::result::Result<rb_tools::exec::ProcessSpec, rb_tools::exec::ExecError> {
        let mode = self.mode.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if self.engine.mode_runs_repo_programs(&mode) {
            Ok(spec)
        } else {
            rb_tools::git_guard::RepoProgramsOff.wrap(spec)
        }
    }
}

struct PermissionReviewer {
    permissions: Arc<rb_tools::permissions::PermissionEngine>,
    parent: ProviderSlot,
    catalog: Arc<rb_providers::models::merge::ModelCatalog>,
    providers: Option<Arc<Vec<ProviderConfig>>>,
    drivers: Drivers,
    settings: Settings,
    store: Arc<rb_agent::session::store::SessionStore>,
    session_id: String,
    /// Where the session runs: the working directory first, then its other
    /// workspace roots. Empty when the host knows none.
    dirs: Vec<crate::script::SessionDir>,
    /// Where the environment facts' git probes start. The engine's own
    /// `Exec`, so the probes live under the same bounds as every other
    /// process the daemon starts.
    exec: rb_tools::exec::Exec,
    /// What the session's git watch last read of the working directory, when
    /// it has read one. The reviewer's repository facts come from it, so the
    /// repository is read once for the status line and the reviewer both.
    git: Option<rb_schema::status::GitStatus>,
    /// The gathered facts, probed once per turn however many calls review.
    environment: tokio::sync::Mutex<Option<rb_agent::auto::ReviewEnvironment>>,
}

#[async_trait::async_trait]
impl rb_agent::auto::AutoReviewHost for PermissionReviewer {
    fn config(&self, mode: &str) -> Option<rb_schema::auto_review::AutoReviewConfig> {
        self.permissions.auto_review_config(mode)
    }

    async fn environment(&self) -> rb_agent::auto::ReviewEnvironment {
        let mut gathered = self.environment.lock().await;
        if let Some(facts) = gathered.as_ref() {
            return facts.clone();
        }
        let facts = self.probe_environment().await;
        *gathered = Some(facts.clone());
        facts
    }

    async fn resolve(
        &self,
        config: &rb_schema::auto_review::AutoReviewConfig,
    ) -> Result<rb_agent::auto::ReviewModel> {
        let providers = self
            .providers
            .as_deref()
            .ok_or_else(|| anyhow!("session reviewer provider registry unavailable"))?;
        // Nothing guesses the reviewer: a session whose reviewer names no
        // provider or model does not open in its mode (`reviewer_gap`).
        let (Some(provider_name), Some(model)) = (config.provider.as_deref(), &config.model) else {
            return Err(anyhow!("the reviewer names no provider and model"));
        };
        let model = model.clone();
        let provider = if provider_name == self.parent.name && model == self.parent.model {
            self.parent.provider.clone()
        } else {
            self.drivers
                .build(providers, provider_name, &model, &self.settings)?
        };
        Ok(rb_agent::auto::ReviewModel {
            provider,
            provider_name: provider_name.into(),
            pricing: self.catalog.pricing(provider_name, &model),
            context_window: self.catalog.context_window(provider_name, &model),
            model,
        })
    }

    async fn audit(&self, record: &rb_agent::auto::AutoAuditRecord) -> Result<()> {
        let data = serde_json::to_value(record)?;
        tracing::info!(
            target: "rustbucket::auto_review",
            session_id = %record.session_id,
            turn_id = %record.turn_id,
            tool_use_id = %record.tool_use_id,
            tool = %record.tool,
            scope = ?record.scope,
            decision = %data["decision"].as_str().unwrap_or("unknown"),
            reason = %data["reason"].as_str().unwrap_or("unknown"),
            explanation = %record.explanation.as_deref().unwrap_or(""),
            reviewer_provider = %record.reviewer.provider,
            reviewer_model = %record.reviewer.model,
            reviewer_status = record.reviewer.status,
            checkpoint = %data["checkpoint"].as_str().unwrap_or("unknown"),
            elapsed_ms = record.elapsed_ms,
            input_bytes = record.input_bytes,
            "Auto reviewer outcome"
        );
        self.store
            .append_entry(&self.session_id, "rustbucket.core", "auto_review", data)?;
        self.store.flush_entries_durable(&self.session_id).await
    }
}

impl PermissionReviewer {
    /// The facts the reviewer is told about where the session runs. The git
    /// probes are bounded, read-only and cached for the reviewer's lifetime
    /// (one turn), so a batch of parallel reviews probes once.
    async fn probe_environment(&self) -> rb_agent::auto::ReviewEnvironment {
        let mut facts = rb_agent::auto::ReviewEnvironment {
            cwd: self.dirs.first().map(|dir| dir.path.display().to_string()),
            workspace_roots: self
                .dirs
                .iter()
                .skip(1)
                .map(|dir| dir.path.display().to_string())
                .collect(),
            os: Some(std::env::consts::OS.to_string()),
            ..Default::default()
        };
        let Some(cwd) = self.dirs.first() else {
            return facts;
        };
        // The watch has read the repository already, unless the session is
        // too new for its first read or is no repository. Then the same read
        // runs here.
        let git = match &self.git {
            Some(git) => Some(git.clone()),
            None => match rb_tools::git_status::read(&self.exec, &cwd.path).await {
                rb_tools::git_status::Reading::Repo(git) => Some(git),
                _ => None,
            },
        };
        if let Some(git) = git {
            facts.repo_name = std::path::Path::new(&git.root)
                .file_name()
                .map(|name| name.to_string_lossy().to_string());
            facts.branch = git.head.branch().map(str::to_string);
        }
        let remote = self
            .git(&["config", "--get", "remote.origin.url"], &cwd.path)
            .await;
        facts.git_remote_host = remote.as_deref().and_then(remote_host);
        facts
    }

    /// One bounded git probe that reads config; `None` when git says nothing
    /// useful.
    async fn git(&self, args: &[&str], cwd: &std::path::Path) -> Option<String> {
        let mut spec = rb_tools::exec::ProcessSpec::new(
            "git",
            cwd.to_path_buf(),
            rb_tools::exec::ExecPurpose::Helper,
        )
        .args(args);
        spec.timeout = Some(std::time::Duration::from_secs(5));
        spec.max_output_bytes = 4096;
        match self.exec.capture(spec, None).await.ok()? {
            rb_tools::exec::ExecOutcome::Completed(capture) if capture.exit.success() => {
                let text = capture.stdout.text();
                (!text.is_empty()).then_some(text)
            }
            _ => None,
        }
    }
}

/// The host a git remote URL names, when it names one plainly. Both spellings
/// count: `https://github.com/owner/repo` and `git@github.com:owner/repo`.
/// A local path remote names no host.
fn remote_host(url: &str) -> Option<String> {
    let rest = ["ssh://", "git://", "https://", "http://"]
        .into_iter()
        .find_map(|scheme| url.strip_prefix(scheme))
        .unwrap_or(url);
    // A `user@` prefix is not part of the host.
    let rest = rest.split_once('@').map_or(rest, |(_, after)| after);
    if rest.starts_with(['/', '.', '~']) {
        return None;
    }
    let host = rest.split([':', '/']).next()?.trim();
    (!host.is_empty()).then(|| host.to_string())
}

impl Engine {
    /// `state` with what the host provides to tools: the command that
    /// converts web pages, the session's `Exec` and the small model when
    /// there is one.
    pub(crate) async fn with_host_values(
        &self,
        session_id: &str,
        runtime: &SessionRuntime,
    ) -> ToolState {
        let mut state = runtime.tool_state.clone();
        // The limits `rb.opt.tools` sets, read for every turn like the
        // result cap, so a reload reaches the next one.
        state.insert(runtime.host.configured_tool_limits());
        if let Some(helper) = &self.html_helper {
            state.insert(helper.clone());
        }
        state.insert(self.session_exec(runtime).await);
        match self
            .cancel_grace_ms
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            0 => {}
            ms => state.insert(rb_agent::executor::CancelGrace(
                std::time::Duration::from_millis(ms),
            )),
        }
        // The read deny list as compiled for this turn, for the walks of the
        // file tools.
        state.insert(runtime.engine.read_deny());
        // Never substitute the daemon registry here: a session override may
        // deliberately keep private review context on a local endpoint.
        let providers = self
            .providers_for_session(session_id)
            .await
            .ok()
            .map(Arc::new);
        state.insert(rb_agent::auto::AutoReviewHandle(Arc::new(
            PermissionReviewer {
                permissions: runtime.engine.clone(),
                parent: self.providers.selection(session_id).await,
                catalog: self.model_catalog(),
                providers,
                drivers: self.providers.drivers(),
                settings: self.settings.get().await,
                store: self.store.clone(),
                session_id: session_id.to_string(),
                dirs: runtime.host.session_dirs(session_id),
                exec: self.exec.clone(),
                git: self
                    .status_snapshot(session_id)
                    .await
                    .and_then(|status| status.git),
                environment: Default::default(),
            },
        )));
        self.with_small_model(session_id, state).await
    }

    /// The `Exec` the session's shell calls and monitor checks start
    /// processes with. In a mode that keeps the repository's programs off,
    /// such as `plan`, git runs none of them (`rb_tools::git_guard`).
    pub(crate) async fn session_exec(&self, runtime: &SessionRuntime) -> rb_tools::exec::Exec {
        // The Exec survives for the whole turn. Decide at process start, not
        // setup, or a switch to plan while another tool runs leaves git's
        // repository-defined programs enabled for the next shell call.
        let guard = LiveRepoGuard {
            mode: runtime.mode_handle(),
            engine: runtime.engine.clone(),
        };
        // A mode that sets `inherit_env` (`regular`, where the owner answers
        // every command, and `dangerous`, which the owner chose to trust)
        // drops only secret-looking names. Every other mode (auto, plan, any
        // custom mode) may run commands nobody reviews first, so it fails
        // closed to the allowlist.
        let env_mode = runtime.mode_handle();
        let env_engine = runtime.engine.clone();
        self.exec
            .clone()
            .with_wrapper(Arc::new(rb_tools::exec::ShellEnvGuard::with_strict(
                runtime.host.configured_shell_env_passthrough(),
                move || {
                    let mode = env_mode.lock().unwrap_or_else(|e| e.into_inner());
                    !env_engine.mode_inherits_env(&mode)
                },
            )))
            .with_wrapper(Arc::new(guard))
            .with_wrapper(runtime.host.exec_wrapper())
    }

    /// `state` with the small model in it when the user named one and its
    /// provider can be built. Called per turn: the provider comes from the
    /// hub's cache, and a model named in `init.lua` after the daemon
    /// started needs `ReloadDaemonScripts` to be seen.
    pub(crate) async fn with_small_model(
        &self,
        session_id: &str,
        mut state: ToolState,
    ) -> ToolState {
        let catalog = self.model_catalog();
        let Some(named) = catalog.selection().small_model.as_deref() else {
            return state;
        };
        let parent = self.providers.selection(session_id).await;
        let (provider_name, model) = catalog.resolve_small_model(&parent.name, &parent.model);
        match self.resolve_provider(&parent, &provider_name, &model).await {
            Ok(provider) => state.insert(SmallModelHandle(Arc::new(ProviderSmallModel {
                provider,
                model,
            }))),
            Err(error) => tracing::warn!(
                %error,
                small_model = named,
                "the small model is not usable; tools run without it"
            ),
        }
        state
    }
}
