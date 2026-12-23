//! Tests for how `Engine` wires providers: every provider it builds
//! retries transient failures, and the output limit handed to a turn comes
//! from the config and the model registry.

use super::*;
use crate::config::providers::{AuthMethod, ProviderKind};
use crate::providers::create_provider;
use futures_util::StreamExt;
use rb_providers::{ProviderEvent, ProviderMessage, ProviderRequest, ReasoningEffort};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn test_config() -> AppConfig {
    let dir = crate::testing::scratch_dir();
    AppConfig {
        paths: crate::config::Paths {
            sessions_dir: dir.join("sessions"),
            login_lock_path: dir.join("secrets.login.lock"),
            ..crate::config::Paths::new(dir.clone(), dir.clone())
        },
        settings: crate::config::Settings {
            provider: crate::config::providers::ProviderId::Custom("mock".to_string()),
            model: "mock-model".to_string(),
            max_retries: 2,
            max_retry_delay_secs: None,
            stream_idle_timeout_secs: 30,
            max_output_tokens: None,
            reasoning_effort: rb_providers::ReasoningEffort::default(),
            max_spawn_depth: 3,
            max_tool_result_chars: 100_000,
            compaction: Default::default(),
            snapshots: Default::default(),
            models_path_override: None,
            models_url: None,
            models_fetch_enabled: true,
            add_dirs: Vec::new(),
        },
        socket_path: dir.join("daemon.sock"),
        pid_path: dir.join("daemon.pid"),
    }
}

/// A registered OpenAI-compatible provider pointing at `base_url`.
fn mock_registry(base_url: String) -> Vec<ProviderConfig> {
    vec![ProviderConfig {
        name: "mock".to_string(),
        kind: ProviderKind::OPENAI_COMPAT,
        base_url: Some(base_url),
        auth: AuthMethod::Stored {
            resolved: Some("test-key".to_string()),
        },
        default_model: "mock-model".to_string(),
        models: vec!["mock-model".to_string()],
        registered: true,
        source: ProviderSource::Lua,
        registry_filter: None,
        billing: Default::default(),
        headers: Default::default(),
        auth_base_url: None,
        tls: Default::default(),
        options: Default::default(),
        max_concurrent_requests: None,
        model_overrides: Default::default(),
        transport: Default::default(),
    }]
}

/// Serve one canned raw HTTP response per connection, in order, and count
/// the requests. Each request is read in full before it is answered, so the
/// client never sees a reset caused by unread request bytes.
async fn mock_server(responses: Vec<String>) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let served = Arc::new(AtomicUsize::new(0));
    let counter = served.clone();
    tokio::spawn(async move {
        for response in responses {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            read_request(&mut sock).await;
            counter.fetch_add(1, Ordering::SeqCst);
            let _ = sock.write_all(response.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });
    (format!("http://{addr}"), served)
}

/// Read one HTTP request: the head, then `Content-Length` bytes of body.
/// Returns the head.
async fn read_request(sock: &mut tokio::net::TcpStream) -> String {
    let mut data = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let head_end = data.windows(4).position(|w| w == b"\r\n\r\n");
        if let Some(head_end) = head_end {
            let head = String::from_utf8_lossy(&data[..head_end]).to_string();
            let body_len = head
                .to_ascii_lowercase()
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if data.len() >= head_end + 4 + body_len {
                return head;
            }
        }
        match tokio::time::timeout(Duration::from_secs(5), sock.read(&mut buf)).await {
            Ok(Ok(n)) if n > 0 => data.extend_from_slice(&buf[..n]),
            _ => return String::from_utf8_lossy(&data).to_string(),
        }
    }
}

fn http_response(status_line: &str, extra_headers: &str, content_type: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\n{extra_headers}\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn sse_reply(text: &str) -> String {
    let chunk = serde_json::json!({
        "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": "stop"}]
    });
    http_response(
        "200 OK",
        "",
        "text/event-stream",
        &format!("data: {chunk}\n\ndata: [DONE]\n\n"),
    )
}

fn request() -> ProviderRequest {
    ProviderRequest {
        model: "mock-model".to_string(),
        messages: vec![ProviderMessage {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "hi".to_string(),
            }],
        }],
        reasoning_effort: ReasoningEffort::Off,
        ..Default::default()
    }
}

/// End to end over a real socket: the server answers 503, then succeeds.
/// The provider `create_provider` builds must send the request again, wait
/// at least as long as the backoff even with a zero `Retry-After`, and deliver the reply.
///
/// Regression: retries used to live in an HTTP middleware that ignored
/// `Retry-After`.
#[tokio::test]
async fn built_provider_retries_a_transient_failure_and_honors_retry_after() {
    let (base_url, served) = mock_server(vec![
        http_response(
            "503 Service Unavailable",
            "Retry-After: 0\r\n",
            "application/json",
            r#"{"error":{"message":"try again shortly"}}"#,
        ),
        sse_reply("hello"),
    ])
    .await;
    let config = test_config();
    let provider = create_provider(
        &rb_providers::ProviderKinds::builtin(),
        &Default::default(),
        &mock_registry(base_url),
        "mock",
        "mock-model",
        &config.paths,
        &config.settings,
    )
    .expect("create_provider");

    let mut stream = provider.send(request()).await.expect("stream");
    let mut text = String::new();
    let mut retries = Vec::new();
    while let Some(event) = stream.next().await {
        match event.expect("the retry hides the 503") {
            ProviderEvent::TextDelta { text: delta } => text.push_str(&delta),
            ProviderEvent::Retry {
                attempt,
                max_retries,
                delay,
                reason,
                status,
                ..
            } => retries.push((attempt, max_retries, delay, reason, status)),
            ProviderEvent::MessageStop { .. } => break,
            _ => {}
        }
    }

    assert_eq!(text, "hello");
    assert_eq!(served.load(Ordering::SeqCst), 2);
    assert_eq!(retries.len(), 1);
    let delay = retries[0].2;
    assert!((Duration::from_millis(750)..=Duration::from_secs(1)).contains(&delay));
    assert_eq!(
        retries,
        vec![(
            1,
            2,
            delay,
            "127.0.0.1 server error (HTTP 503): try again shortly".to_string(),
            Some(503)
        )]
    );
}

#[tokio::test]
async fn built_provider_reports_a_fatal_status_without_retrying() {
    let (base_url, served) = mock_server(vec![
        http_response(
            "400 Bad Request",
            "",
            "application/json",
            r#"{"error":{"message":"max_tokens is too large"}}"#,
        ),
        sse_reply("never served"),
    ])
    .await;
    let config = test_config();
    let provider = create_provider(
        &rb_providers::ProviderKinds::builtin(),
        &Default::default(),
        &mock_registry(base_url),
        "mock",
        "mock-model",
        &config.paths,
        &config.settings,
    )
    .expect("create_provider");

    let mut stream = provider.send(request()).await.expect("stream");
    let error = stream
        .next()
        .await
        .expect("an item")
        .expect_err("a 400 is an error");
    assert_eq!(
        error.to_string(),
        "127.0.0.1 returned HTTP 400: max_tokens is too large"
    );
    assert_eq!(
        served.load(Ordering::SeqCst),
        1,
        "a 400 must not be retried"
    );
}

#[tokio::test]
async fn built_provider_gives_up_after_max_retries() {
    let unavailable = || {
        http_response(
            "529 Overloaded",
            "Retry-After: 0\r\n",
            "application/json",
            r#"{"error":{"message":"Overloaded"}}"#,
        )
    };
    let (base_url, served) = mock_server(vec![
        unavailable(),
        unavailable(),
        unavailable(),
        sse_reply("late"),
    ])
    .await;
    // max_retries = 2: the first attempt plus two retries.
    let config = test_config();
    let provider = create_provider(
        &rb_providers::ProviderKinds::builtin(),
        &Default::default(),
        &mock_registry(base_url),
        "mock",
        "mock-model",
        &config.paths,
        &config.settings,
    )
    .expect("create_provider");

    let mut stream = provider.send(request()).await.expect("stream");
    let mut error = None;
    while let Some(event) = stream.next().await {
        if let Err(e) = event {
            error = Some(e);
            break;
        }
    }
    assert_eq!(
        error.expect("the failure surfaces").to_string(),
        "127.0.0.1 is overloaded (HTTP 529): Overloaded (gave up after 2 retries)"
    );
    assert_eq!(served.load(Ordering::SeqCst), 3);
}

/// The configured `max_output_tokens` reaches the turn. An unknown model is
/// used so the result does not depend on which registry snapshot is loaded.
#[tokio::test]
async fn output_limit_carries_the_configured_override() {
    let app = build_engine(test_config()).expect("build_engine");
    assert_eq!(
        app.output_limit("mock", "model-the-registry-never-heard-of")
            .await,
        OutputLimit {
            default: None,
            ceiling: None
        }
    );

    let mut config = test_config();
    config.settings.max_output_tokens = Some(12_345);
    let app = build_engine(config).expect("build_engine");
    assert_eq!(
        app.output_limit("mock", "model-the-registry-never-heard-of")
            .await,
        OutputLimit {
            default: Some(12_345),
            ceiling: None
        }
    );
}

/// A host's own kind of provider: `kind = "scripted"` in an entry builds
/// the provider the factory holds.
struct ScriptedKind {
    provider: Arc<rb_providers::testing::ScriptedProvider>,
    built_for: std::sync::Mutex<Vec<(String, String)>>,
}

impl rb_providers::ProviderFactory for ScriptedKind {
    fn kind(&self) -> &str {
        "scripted"
    }

    fn build(
        &self,
        spec: &ProviderConfig,
        _creds: Arc<dyn rb_providers::CredentialSource>,
        _http: &rb_providers::HttpOptions,
    ) -> Result<Arc<dyn Provider>, rb_providers::ProviderError> {
        self.built_for
            .lock()
            .unwrap()
            .push((spec.name.clone(), spec.default_model.clone()));
        Ok(self.provider.clone())
    }
}

/// A test host registers a fourth kind through `ProviderKinds::register`,
/// names it in a provider entry, and runs a turn on it. Nothing in the
/// engine knows the kind.
#[tokio::test]
async fn a_host_registers_a_fourth_kind_and_runs_a_turn() {
    use rb_providers::testing::{ScriptedProvider, stop, text};

    let config = crate::testing::fake_config_registering(&["anthropic"]);
    let init = config.paths.config_dir.join("init.lua");
    let mut lua = std::fs::read_to_string(&init).expect("init.lua");
    lua.push_str(
        r#"rb.providers.add{ name = "mine", kind = "scripted", default_model = "m-one" }
"#,
    );
    std::fs::write(&init, lua).expect("write init.lua");

    let provider = ScriptedProvider::streams(vec![vec![text("from the fourth kind"), stop(None)]]);
    let kind = Arc::new(ScriptedKind {
        provider: provider.clone(),
        built_for: Default::default(),
    });
    let mut kinds = rb_providers::ProviderKinds::builtin();
    kinds.register(kind.clone()).expect("register the kind");
    let engine = Arc::new(
        Engine::builder(config.paths, config.settings)
            .bundled_plugins(crate::testing::bundled_plugins())
            .provider_kinds(kinds)
            .build()
            .expect("build the engine"),
    );

    let cwd = crate::testing::scratch_dir().display().to_string();
    let events = engine
        .open_session(None, "mine".into(), "m-two".into(), cwd)
        .await
        .expect("open a session on the new kind");
    let session_id = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .expect("SessionOpened");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    engine
        .clone()
        .send_message(
            &session_id,
            vec![ContentBlock::Text { text: "hi".into() }],
            tx,
            CancellationToken::new(),
        )
        .await
        .expect("the turn runs");

    // The factory built the driver for the model the session asked for.
    assert!(
        kind.built_for
            .lock()
            .unwrap()
            .contains(&("mine".to_string(), "m-two".to_string()))
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 1, "the scripted driver answered the turn");
    assert_eq!(requests[0].model, "m-two");
    let mut streamed = String::new();
    while let Ok(event) = rx.try_recv() {
        if let ServerEvent::AssistantTextDelta { text, .. } = event {
            streamed.push_str(&text);
        }
    }
    assert_eq!(streamed, "from the fourth kind");
}

/// An entry that names a kind nothing builds fails with the kinds that
/// exist, when the provider is chosen.
#[test]
fn an_unregistered_kind_is_refused_with_the_known_ones() {
    let mut entry = mock_registry("http://127.0.0.1:1/v1".into());
    entry[0].kind = ProviderKind::parse("nope").unwrap();
    let config = test_config();
    let error = create_provider(
        &rb_providers::ProviderKinds::builtin(),
        &Default::default(),
        &entry,
        "mock",
        "mock-model",
        &config.paths,
        &config.settings,
    )
    .err()
    .expect("no factory builds the kind");
    let message = error.to_string();
    assert!(
        message.contains("nope") && message.contains("openai-compat"),
        "{message}"
    );
}

/// A key stored for a variable in `secrets.json` is for the entries that read that variable.
/// The old fallback handed it to every openai-compat entry and the Anthropic
/// one to every anthropic entry.
#[tokio::test]
async fn the_stored_variable_keys_reach_only_the_entries_that_name_their_variable() {
    use rb_providers::credential::{Credential, Secret, credential_source};
    let config = test_config();
    // A variable of the test's own: no host sets it, so the stored key is
    // the only source (`ZAI_API_KEY` in a developer's shell would win).
    crate::testing::store_env_key(&config.paths, "RB_TEST_STORED_VARIABLE", "legacy-zai");
    crate::testing::store_env_key(&config.paths, "ANTHROPIC_API_KEY", "legacy-anthropic");
    let context = config.settings.credential_context(&config.paths);
    let http = config.settings.http_options();
    let key_of = |entry: &ProviderConfig| {
        let source = credential_source(entry, &context, &http);
        async move { source.credential().await }
    };
    let entry = |kind: ProviderKind, auth: AuthMethod| ProviderConfig {
        auth,
        kind,
        ..mock_registry("http://127.0.0.1:1/v1".into()).remove(0)
    };

    // The variable the key stands in for: found when the process has none.
    let stored_for = entry(
        ProviderKind::OPENAI_COMPAT,
        AuthMethod::env("RB_TEST_STORED_VARIABLE"),
    );
    assert_eq!(
        key_of(&stored_for).await.unwrap(),
        Credential::ApiKey(Secret::new("legacy-zai"))
    );
    // A chat entry on another variable, with no auth, or with a stored key
    // of its own never sees that key.
    let other = entry(
        ProviderKind::OPENAI_COMPAT,
        AuthMethod::env("RB_NEVER_SET_VARIABLE"),
    );
    assert!(key_of(&other).await.unwrap_err().missing);
    let none = entry(ProviderKind::OPENAI_COMPAT, AuthMethod::None);
    assert_eq!(key_of(&none).await.unwrap(), Credential::None);
    let stored = entry(
        ProviderKind::OPENAI_COMPAT,
        AuthMethod::Stored {
            resolved: Some("mine".into()),
        },
    );
    assert_eq!(
        key_of(&stored).await.unwrap(),
        Credential::ApiKey(Secret::new("mine"))
    );
    // An Anthropic-kind entry on an unrelated variable gets nothing.
    let anthropic = entry(
        ProviderKind::ANTHROPIC,
        AuthMethod::env("RB_NEVER_SET_VARIABLE"),
    );
    assert!(key_of(&anthropic).await.unwrap_err().missing);
}

/// A key function in `init.lua` runs when the first request needs a key, not
/// when the engine loads `init.lua`. The vendor rotated the key it accepts,
/// so the first request is rejected with 401, the function runs again, and
/// the request goes out once more with its new key. The engine keeps the VM
/// that holds the function alive for the functions it hands out.
#[tokio::test]
async fn a_lua_key_function_is_called_on_demand_and_again_after_a_401() {
    // The endpoint accepts only the second key the function returns.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen_by_server = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let head = read_request(&mut sock).await;
            let auth = head
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .starts_with("authorization:")
                        .then(|| line.split_once(':').unwrap().1.trim().to_string())
                })
                .unwrap_or_default();
            seen_by_server.lock().unwrap().push(auth.clone());
            let reply = if auth == "Bearer key-2" {
                sse_reply("hello")
            } else {
                http_response(
                    "401 Unauthorized",
                    "",
                    "application/json",
                    r#"{"error":{"message":"bad key"}}"#,
                )
            };
            let _ = sock.write_all(reply.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let config = test_config();
    let counter = config.paths.config_dir.join("key-calls");
    std::fs::write(
        config.paths.config_dir.join("init.lua"),
        format!(
            r#"
            local calls = 0
            rb.providers.add{{
              name = "keyed",
              kind = "openai-compat",
              base_url = "{base_url}",
              default_model = "mock-model",
              auth = function()
                calls = calls + 1
                local f = assert(io.open("{counter}", "a"))
                f:write("call\n")
                f:close()
                return "key-" .. calls
              end,
            }}
        "#,
            counter = counter.display()
        ),
    )
    .expect("write init.lua");

    let engine = Engine::builder(config.paths, config.settings)
        .bundled_plugins(crate::testing::bundled_plugins())
        .build()
        .expect("build the engine");
    assert!(
        !counter.exists(),
        "loading init.lua must not run the key function"
    );

    let provider = {
        let settings = engine.settings.get().await;
        engine
            .providers
            .build(
                &engine.providers.registry().await,
                "keyed",
                "mock-model",
                &settings,
            )
            .expect("create_provider")
    };
    let mut stream = provider.send(request()).await.expect("stream");
    let mut text = String::new();
    while let Some(event) = stream.next().await {
        match event.expect("the second key is accepted") {
            ProviderEvent::TextDelta { text: delta } => text.push_str(&delta),
            ProviderEvent::MessageStop { .. } => break,
            _ => {}
        }
    }

    assert_eq!(text, "hello");
    assert_eq!(
        *seen.lock().unwrap(),
        ["Bearer key-1", "Bearer key-2"],
        "the rejected key, then the one the function returned the second time"
    );
    assert_eq!(
        std::fs::read_to_string(&counter).unwrap().lines().count(),
        2
    );
}

/// A provider whose model list answers only when the test releases it.
struct HeldModelList {
    asked: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl Provider for HeldModelList {
    async fn send(
        &self,
        _request: ProviderRequest,
    ) -> anyhow::Result<rb_providers::ProviderEventStream> {
        unreachable!("no turn runs")
    }

    async fn list_models(&self) -> rb_providers::ModelListing {
        self.asked.notify_one();
        self.release.notified().await;
        rb_providers::ModelListing::Listed(rb_providers::ModelList {
            slugs: vec!["gpt-5.4".to_string()],
            context_windows: [("gpt-5.4".to_string(), 50_000)].into(),
        })
    }
}

struct HeldKind(Arc<HeldModelList>);

impl rb_providers::ProviderFactory for HeldKind {
    fn kind(&self) -> &str {
        "held"
    }

    fn build(
        &self,
        _spec: &ProviderConfig,
        _creds: Arc<dyn rb_providers::CredentialSource>,
        _http: &rb_providers::HttpOptions,
    ) -> Result<Arc<dyn Provider>, rb_providers::ProviderError> {
        Ok(self.0.clone())
    }
}

/// An engine whose provider `mine` lists its models only when the test
/// releases the list, built over `config` after the test wrote what an
/// earlier daemon kept there.
fn engine_with_held_list(config: AppConfig) -> (Arc<Engine>, Arc<HeldModelList>) {
    let init = config.paths.config_dir.join("init.lua");
    let mut lua = std::fs::read_to_string(&init).expect("init.lua");
    lua.push_str(
        r#"rb.providers.add{ name = "mine", kind = "held", default_model = "gpt-5.4" }
rb.providers.register("mine")
"#,
    );
    std::fs::write(&init, lua).expect("write init.lua");
    let provider = Arc::new(HeldModelList {
        asked: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let mut kinds = rb_providers::ProviderKinds::builtin();
    kinds
        .register(Arc::new(HeldKind(provider.clone())))
        .expect("register the kind");
    let engine = Arc::new(
        Engine::builder(config.paths, config.settings)
            .bundled_plugins(crate::testing::bundled_plugins())
            .provider_kinds(kinds)
            .build()
            .expect("build the engine"),
    );
    (engine, provider)
}

/// Open a session on `mine` in `cwd` while its model list is held. Returns
/// the session's id, the context window the open reported, and the events of
/// the open.
async fn open_while_held(
    engine: &Arc<Engine>,
    provider: &HeldModelList,
    cwd: &std::path::Path,
) -> (String, Option<u32>, Vec<ServerEvent>) {
    let cwd = cwd.display().to_string();
    let events = tokio::time::timeout(
        Duration::from_secs(10),
        engine.open_session(None, "mine".into(), "gpt-5.4".into(), cwd),
    )
    .await
    .expect("the session opens while the model list is held")
    .expect("open a session");
    tokio::time::timeout(Duration::from_secs(10), provider.asked.notified())
        .await
        .expect("the model list is still asked for");
    let (id, window) = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened {
                session_id,
                context_window,
                ..
            } => Some((session_id.clone(), *context_window)),
            _ => None,
        })
        .expect("SessionOpened");
    (id, window, events)
}

fn status_window(events: &[ServerEvent]) -> Option<u32> {
    events
        .iter()
        .find_map(|event| match event {
            ServerEvent::StatusChanged { status } => Some(status.context.window),
            _ => None,
        })
        .expect("the open carries the status")
}

fn has_window_notice(events: &[ServerEvent]) -> bool {
    events.iter().any(|event| {
        matches!(event, ServerEvent::Info { message } if message.contains("subscription serves"))
    })
}

/// Read the session's stream into `seen` up to the first event `wanted`
/// takes.
async fn read_until(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Arc<rb_ipc::ServerMessage>>,
    seen: &mut Vec<ServerEvent>,
    wanted: impl Fn(&ServerEvent) -> bool,
) {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("an event in time")
            .expect("the bus is open");
        let events = message.to_server_events();
        let found = events.iter().any(&wanted);
        seen.extend(events);
        if found {
            return;
        }
    }
}

/// Served windows an earlier daemon kept on disk apply to a session from its
/// open. The open reads them from the file the daemon loaded at start, and
/// does not wait for the model list.
#[tokio::test]
async fn a_session_opens_on_the_served_windows_kept_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let config = crate::testing::fake_config_in(dir.path(), &["anthropic"]);
    rb_providers::openai_models::save_served_cache(
        &config.paths.cache_dir,
        "mine",
        &[rb_providers::openai_models::ServedModel {
            slug: "gpt-5.4".to_string(),
            context_window: Some(40_000),
            ..Default::default()
        }],
    )
    .expect("keep a served model list");
    let (engine, provider) = engine_with_held_list(config);
    assert_eq!(
        engine.providers.cached_models("mine").await,
        Some(vec!["gpt-5.4".to_string()]),
        "the persisted exact slug seeds the picker before a live refresh"
    );

    let cwd = tempfile::tempdir().unwrap();
    let (_, window, events) = open_while_held(&engine, &provider, cwd.path()).await;

    assert_eq!(window, Some(40_000));
    assert_eq!(status_window(&events), Some(40_000));
    assert!(has_window_notice(&events), "{events:?}");
}

/// With no served windows kept on disk, a session opens on the registry's
/// window without waiting for its provider's model list. The served window
/// the list brings reaches the session when it lands, in the middle of a
/// turn here, and the turn goes on to its end.
///
/// Regression: the open waited for the list, a network round trip that held
/// every TUI start for most of a second.
#[tokio::test]
async fn a_served_window_that_lands_mid_turn_reaches_the_open_session() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, provider) =
        engine_with_held_list(crate::testing::fake_config_in(dir.path(), &["anthropic"]));
    let cwd = tempfile::tempdir().unwrap();
    let (id, window, events) = open_while_held(&engine, &provider, cwd.path()).await;
    assert!(window.is_some_and(|w| w != 50_000), "{window:?}");
    assert_eq!(status_window(&events), window);
    assert!(!has_window_notice(&events), "{events:?}");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    engine
        .attach_writer(&id, tx)
        .await
        .expect("attach a writer");

    // A turn whose model answers only when the test sends the reply.
    let model =
        rb_providers::testing::ScriptedProvider::new(vec![rb_providers::testing::Script::Hang]);
    engine
        .providers
        .select(
            &id,
            ProviderSlot {
                provider: model.clone(),
                name: "mine".into(),
                model: "gpt-5.4".into(),
            },
        )
        .await;
    let runner = TurnRunner::new(engine.clone());
    let cancel = runner.claim(&id).await.expect("a free turn slot");
    let bus = engine.get_bus(&id).await.expect("bus");
    let turn = tokio::spawn({
        let id = id.clone();
        async move {
            runner
                .run(
                    id,
                    bus,
                    cancel,
                    TurnWork::Message(vec![ContentBlock::Text { text: "hi".into() }]),
                )
                .await
        }
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let reply = loop {
        if let Some(reply) = model.take_hung() {
            break reply;
        }
        assert!(Instant::now() < deadline, "the turn never asked the model");
        tokio::time::sleep(Duration::from_millis(5)).await;
    };

    let mut seen = Vec::new();
    provider.release.notify_one();
    read_until(&mut rx, &mut seen, |event| {
        matches!(event, ServerEvent::StatusChanged { status } if status.context.window == Some(50_000))
    })
    .await;
    read_until(&mut rx, &mut seen, |event| {
        has_window_notice(std::slice::from_ref(event))
    })
    .await;
    assert_eq!(
        engine
            .compaction_settings("", "mine", "gpt-5.4")
            .await
            .context_window,
        Some(50_000),
        "the next compaction check runs on the served window"
    );

    for item in [
        rb_providers::testing::text("done"),
        rb_providers::testing::stop(None),
    ] {
        reply
            .send(item.map_err(anyhow::Error::from))
            .expect("the turn reads the reply");
    }
    drop(reply);
    read_until(&mut rx, &mut seen, |event| {
        matches!(event, ServerEvent::TurnReady { .. })
    })
    .await;
    turn.await.expect("the turn ends");
    assert!(
        seen.iter().any(|event| matches!(
            event,
            ServerEvent::AssistantMessageFinished { message }
                if message.content == [ContentBlock::Text { text: "done".into() }]
        )),
        "{seen:?}"
    );
    assert_eq!(
        engine.providers.cached_models("mine").await.unwrap(),
        ["gpt-5.4"]
    );
}

/// The auto reviewer resolved through the engine's own driver stack
/// (`Drivers::build`: the model rules' `PolicyProvider` over the retrying
/// driver) makes one HTTP request per review attempt. Its requests ask for
/// no transport retries, and the policy layer, which fills in the
/// provider's limits, keeps that: the reviewer's `max_attempts` is the
/// whole retry budget, however many retries `max_retries` gives the agent.
#[tokio::test]
async fn the_reviewer_makes_one_http_request_per_attempt_through_the_driver_stack() {
    struct Reviewer(rb_agent::host::ProviderHandle);
    #[async_trait::async_trait]
    impl rb_agent::auto::AutoReviewHost for Reviewer {
        fn config(&self, _: &str) -> Option<rb_schema::auto_review::AutoReviewConfig> {
            None
        }
        async fn resolve(
            &self,
            _: &rb_schema::auto_review::AutoReviewConfig,
        ) -> anyhow::Result<rb_agent::auto::ReviewModel> {
            Ok(rb_agent::auto::ReviewModel {
                provider: self.0.clone(),
                provider_name: "mock".into(),
                model: "mock-model".into(),
                pricing: Default::default(),
                context_window: None,
            })
        }
    }
    let unavailable = || {
        http_response(
            "503 Service Unavailable",
            "Retry-After: 0\r\n",
            "application/json",
            r#"{"error":{"message":"busy"}}"#,
        )
    };
    // Enough answers for every transport retry of every attempt, were the
    // retries to run.
    let (base_url, served) = mock_server((0..9).map(|_| unavailable()).collect()).await;
    let config = test_config();
    assert_eq!(
        config.settings.max_retries, 2,
        "the agent's transport retries"
    );
    let app = build_engine(config.clone()).expect("build_engine");
    let provider = app
        .providers
        .drivers()
        .build(
            &mock_registry(base_url),
            "mock",
            "mock-model",
            &config.settings,
        )
        .expect("the reviewer's driver");
    let review = rb_schema::auto_review::AutoReviewConfig {
        max_attempts: 2,
        retry_base_ms: 0,
        retry_max_ms: 0,
        ..Default::default()
    };
    let report = rb_agent::auto::review_configured(
        &rb_agent::auto::AutoReviewHandle(Arc::new(Reviewer(provider))),
        &review,
        &["run the tests".into()],
        &rb_agent::auto::ReviewContext::owner(),
        "shell",
        &serde_json::json!({"command": "cargo test"}),
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(report.verdict, rb_agent::auto::Review::Unavailable);
    assert_eq!(report.attempts, vec!["HTTP 503", "HTTP 503"]);
    assert_eq!(
        served.load(Ordering::SeqCst),
        2,
        "one HTTP request per attempt, no transport retries under it"
    );
}

/// A reviewer whose server takes the request and never answers fails on
/// the reviewer's own stall timeout, through the engine's driver stack,
/// while the agent's transport idle timeout is far longer: the attempt ends
/// as a timeout in about a second, not in thirty.
#[tokio::test]
async fn a_silent_reviewer_fails_on_its_own_idle_timeout() {
    struct Reviewer(rb_agent::host::ProviderHandle);
    #[async_trait::async_trait]
    impl rb_agent::auto::AutoReviewHost for Reviewer {
        fn config(&self, _: &str) -> Option<rb_schema::auto_review::AutoReviewConfig> {
            None
        }
        async fn resolve(
            &self,
            _: &rb_schema::auto_review::AutoReviewConfig,
        ) -> anyhow::Result<rb_agent::auto::ReviewModel> {
            Ok(rb_agent::auto::ReviewModel {
                provider: self.0.clone(),
                provider_name: "mock".into(),
                model: "mock-model".into(),
                pricing: Default::default(),
                context_window: None,
            })
        }
    }
    // A server that reads the request and holds the connection open,
    // answering nothing, until the test ends.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base_url = format!("http://{}", listener.local_addr().expect("addr"));
    let (held_tx, mut held_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            read_request(&mut sock).await;
            let _ = held_tx.send(sock);
        }
    });
    let config = test_config();
    assert_eq!(
        config.settings.stream_idle_timeout_secs, 30,
        "the agent's idle timeout"
    );
    let app = build_engine(config.clone()).expect("build_engine");
    let provider = app
        .providers
        .drivers()
        .build(
            &mock_registry(base_url),
            "mock",
            "mock-model",
            &config.settings,
        )
        .expect("the reviewer's driver");
    let review = rb_schema::auto_review::AutoReviewConfig {
        max_attempts: 1,
        idle_timeout_ms: 1_000,
        ..Default::default()
    };
    // Backstop: were the agent's 30 s to apply, this fails instead of
    // passing late.
    let report = tokio::time::timeout(
        Duration::from_secs(15),
        rb_agent::auto::review_configured(
            &rb_agent::auto::AutoReviewHandle(Arc::new(Reviewer(provider))),
            &review,
            &["run the tests".into()],
            &rb_agent::auto::ReviewContext::owner(),
            "shell",
            &serde_json::json!({"command": "cargo test"}),
            &CancellationToken::new(),
        ),
    )
    .await
    .expect("the reviewer's own stall timeout ends the attempt");
    assert_eq!(report.verdict, rb_agent::auto::Review::Unavailable);
    assert_eq!(report.reason, rb_agent::auto::ReviewReason::TimedOut);
    assert_eq!(report.attempts, vec!["timeout"]);
    assert!(held_rx.try_recv().is_ok(), "the server held the request");
}
