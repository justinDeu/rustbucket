//! Tests for the system prompt as the daemon sends it: what a request
//! carries, and that a session keeps sending the same bytes.
//!
//! These go through `open_session`, `send_message`, `reload_permissions`, and
//! `spawn_child`, so they cover the wiring from the config dir to the request
//! that reaches the provider. Assembly, discovery, and overrides have their
//! own unit tests in `rb_agent::prompt`.

use super::*;
use rb_agent::prompt::HARNESS_NAME;
use rb_providers::{
    ChannelStream, ProviderEvent, ProviderEventStream, ProviderRequest, StopReason, SystemBlock,
};
use std::path::{Path, PathBuf};
use std::sync::Mutex as StdMutex;

mod component;
mod golden;

/// What the fake provider answers with.
enum Reply {
    /// A text message that ends the turn.
    Text,
    /// A `read_file` call, which the regular mode runs without an approval.
    ReadFile(&'static str),
    /// A `shell` call, which the regular mode asks the user about.
    Shell(&'static str),
}

/// Provider that records every request it receives and answers from a
/// script. The script sees the index of the request, and it runs before the
/// reply is sent, so a test can change the world between two requests.
struct RecordingProvider {
    requests: Arc<StdMutex<Vec<ProviderRequest>>>,
    script: Box<dyn Fn(usize) -> Reply + Send + Sync>,
}

#[async_trait::async_trait]
impl Provider for RecordingProvider {
    async fn send(&self, request: ProviderRequest) -> Result<ProviderEventStream> {
        let index = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(request);
            requests.len() - 1
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(Ok(ProviderEvent::MessageStart));
        match (self.script)(index) {
            Reply::Text => {
                let _ = tx.send(Ok(ProviderEvent::TextDelta {
                    text: "done".to_string(),
                }));
                let _ = tx.send(Ok(ProviderEvent::MessageStop {
                    stop_reason: StopReason::EndTurn,
                    usage: None,
                }));
            }
            Reply::ReadFile(path) => {
                send_tool_call(&tx, index, "read_file", serde_json::json!({ "path": path }));
            }
            Reply::Shell(command) => {
                send_tool_call(
                    &tx,
                    index,
                    "shell",
                    serde_json::json!({ "command": command }),
                );
            }
        }
        Ok(Box::pin(ChannelStream::new(rx)))
    }
}

fn send_tool_call(
    tx: &tokio::sync::mpsc::UnboundedSender<Result<ProviderEvent>>,
    index: usize,
    name: &str,
    args: serde_json::Value,
) {
    let id = format!("call-{index}");
    let _ = tx.send(Ok(ProviderEvent::ToolUseStart {
        id: id.clone(),
        name: name.to_string(),
    }));
    let _ = tx.send(Ok(ProviderEvent::ToolUseDelta {
        id: id.clone(),
        partial_json: args.to_string(),
    }));
    let _ = tx.send(Ok(ProviderEvent::ToolUseStop { id }));
    let _ = tx.send(Ok(ProviderEvent::MessageStop {
        stop_reason: StopReason::ToolUse,
        usage: None,
    }));
}

/// A daemon with a config dir, a project to work in, and a provider that
/// records what it is sent.
struct Fixture {
    config_dir: PathBuf,
    project: PathBuf,
    app: Arc<Engine>,
    requests: Arc<StdMutex<Vec<ProviderRequest>>>,
    // Last: fields drop in order, and the engine goes before its data dir.
    _tmp: tempfile::TempDir,
}

impl Fixture {
    async fn new(script: impl Fn(usize, &Path) -> Reply + Send + Sync + 'static) -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config_dir = tmp.path().join("config");
        let data_dir = tmp.path().join("data");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&config_dir).unwrap();
        // The `.git` entry marks the project root, where the `.rustbucket` walk ends.
        std::fs::create_dir_all(project.join(".git")).unwrap();
        // The session needs a registered provider to open on.
        std::fs::write(
            config_dir.join("init.lua"),
            "rb.providers.register(\"anthropic\")\n",
        )
        .unwrap();

        let config = AppConfig {
            paths: crate::config::Paths {
                sessions_dir: data_dir.join("sessions"),
                login_lock_path: data_dir.join("secrets.login.lock"),
                ..crate::config::Paths::new(data_dir.clone(), config_dir.clone())
            },
            settings: crate::config::Settings {
                provider: crate::config::providers::ProviderId::Anthropic,
                model: "claude-sonnet-4-5".to_string(),
                max_retries: 0,
                max_retry_delay_secs: None,
                stream_idle_timeout_secs: 600,
                max_output_tokens: None,
                reasoning_effort: Default::default(),
                max_spawn_depth: 3,
                max_tool_result_chars: 100_000,
                compaction: Default::default(),
                snapshots: Default::default(),
                models_path_override: None,
                models_url: None,
                models_fetch_enabled: true,
                add_dirs: Vec::new(),
            },
            socket_path: data_dir.join("daemon.sock"),
            pid_path: data_dir.join("daemon.pid"),
        };
        crate::testing::store_env_key(&config.paths, "ANTHROPIC_API_KEY", "test-key");
        let app = Arc::new(build_engine(config).expect("build_engine"));

        let requests = Arc::new(StdMutex::new(Vec::new()));
        let script_project = project.clone();
        app.providers
            .set_default_provider(Arc::new(RecordingProvider {
                requests: requests.clone(),
                script: Box::new(move |index| script(index, &script_project)),
            }))
            .await;

        Self {
            _tmp: tmp,
            config_dir,
            project,
            app,
            requests,
        }
    }

    /// Open a session in the project the way a client does.
    async fn open_session(&self) -> String {
        let (provider, model) = self.app.default_selection().await;
        let events = self
            .app
            .open_session(
                None,
                provider,
                model,
                self.project.to_string_lossy().to_string(),
            )
            .await
            .expect("open_session");
        events
            .into_iter()
            .find_map(|event| match event {
                ServerEvent::SessionOpened { session_id, .. } => Some(session_id),
                _ => None,
            })
            .expect("SessionOpened")
    }

    /// Run one user turn and return the events it emitted.
    async fn send(&self, session_id: &str, text: &str) -> Vec<ServerEvent> {
        let (sink, mut events) = tokio::sync::mpsc::unbounded_channel();
        let approval = self
            .app
            .clone()
            .send_message(
                session_id,
                vec![ContentBlock::Text {
                    text: text.to_string(),
                }],
                sink,
                CancellationToken::new(),
            )
            .await
            .expect("send_message");
        let mut emitted = Vec::new();
        while let Ok(event) = events.try_recv() {
            emitted.push(event);
        }
        emitted.extend(approval);
        emitted
    }

    /// The system blocks of every request so far, in order.
    fn systems(&self) -> Vec<Vec<SystemBlock>> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.system.clone())
            .collect()
    }
}

fn text_of(system: &[SystemBlock]) -> String {
    system
        .iter()
        .map(|block| block.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn assert_identical(a: &[SystemBlock], b: &[SystemBlock]) {
    assert_eq!(a.len(), b.len(), "block count differs");
    for (index, (x, y)) in a.iter().zip(b).enumerate() {
        assert_eq!(
            x.text.as_bytes(),
            y.text.as_bytes(),
            "block {index} differs between the two requests"
        );
        assert_eq!(x.cache, y.cache, "cache flag of block {index} differs");
    }
}

/// The acceptance test for cache stability: the second request of a turn
/// carries system blocks byte-identical to the first, although the
/// instruction file changed on disk between them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_requests_of_one_turn_carry_byte_identical_system_blocks() {
    let fx = Fixture::new(|index, project| {
        if index == 0 {
            // Between the first request and the second, the file the prompt
            // was built from changes.
            std::fs::write(project.join("AGENTS.md"), "rule: version two").unwrap();
            Reply::ReadFile("notes.txt")
        } else {
            Reply::Text
        }
    })
    .await;
    std::fs::write(fx.project.join("AGENTS.md"), "rule: version one").unwrap();
    std::fs::write(fx.project.join("notes.txt"), "hello").unwrap();
    let session_id = fx.open_session().await;

    fx.send(&session_id, "read the notes").await;

    let systems = fx.systems();
    assert_eq!(systems.len(), 2, "one tool call makes two requests");
    assert_identical(&systems[0], &systems[1]);
    assert!(text_of(&systems[1]).contains("rule: version one"));
    assert!(!text_of(&systems[1]).contains("rule: version two"));
}

/// `rb.opt.prompt.instruction_files` picks the files the system prompt
/// carries, and a reload applies a change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_instruction_file_names_reach_the_system_prompt() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    std::fs::write(fx.project.join("AGENTS.md"), "rule: from agents").unwrap();
    std::fs::write(fx.project.join("GEMINI.md"), "rule: from gemini").unwrap();
    std::fs::write(
        fx.config_dir.join("init.lua"),
        "rb.opt.prompt={instruction_files={'GEMINI.md'}}",
    )
    .unwrap();
    let id = fx.open_session().await;
    fx.send(&id, "hello").await;
    let text = text_of(&fx.systems()[0]);
    assert!(text.contains("rule: from gemini"), "{text}");
    assert!(!text.contains("rule: from agents"), "{text}");

    std::fs::write(fx.config_dir.join("init.lua"), "").unwrap();
    fx.app.reload_permissions(&id).await.unwrap();
    fx.send(&id, "again").await;
    let text = text_of(&fx.systems()[1]);
    assert!(text.contains("rule: from agents"), "{text}");
    assert!(!text.contains("rule: from gemini"), "{text}");
}

/// The `reminders` plugin finds subdirectory instruction files by the names
/// of `rb.opt.prompt.instruction_files`, not a list of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_instruction_notes_follow_the_configured_names() {
    let fx = Fixture::new(|index, _| {
        if index == 0 {
            Reply::ReadFile("sub/x.rs")
        } else {
            Reply::Text
        }
    })
    .await;
    std::fs::create_dir_all(fx.project.join("sub")).unwrap();
    std::fs::write(fx.project.join("sub/RULES.md"), "nested: house rules").unwrap();
    std::fs::write(fx.project.join("sub/AGENTS.md"), "nested: agents rules").unwrap();
    std::fs::write(fx.project.join("sub/x.rs"), "x").unwrap();
    std::fs::write(
        fx.config_dir.join("init.lua"),
        "rb.opt.prompt={instruction_files={'RULES.md'}}",
    )
    .unwrap();
    let id = fx.open_session().await;
    fx.send(&id, "read it").await;
    let all = format!("{:?}", fx.requests.lock().unwrap());
    assert!(all.contains("nested: house rules"), "{all}");
    assert!(!all.contains("nested: agents rules"), "{all}");
}

/// A turn that pauses for an approval resumes through a different entry
/// point. The request after the approval must still carry the session's
/// prompt, not a freshly assembled one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_after_an_approval_carries_the_same_system_blocks() {
    let fx = Fixture::new(|index, _| {
        if index == 0 {
            Reply::Shell("echo approved")
        } else {
            Reply::Text
        }
    })
    .await;
    std::fs::write(fx.project.join("AGENTS.md"), "rule: version one").unwrap();
    let session_id = fx.open_session().await;

    let events = fx.send(&session_id, "run it").await;
    let approval_id = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::BatchApprovalRequested { items, .. } => Some(items[0].approval_id.clone()),
            _ => None,
        })
        .expect("the shell call waits for an approval");
    assert_eq!(fx.systems().len(), 1, "the turn paused after one request");

    std::fs::write(fx.project.join("AGENTS.md"), "rule: version two").unwrap();
    let (sink, _events) = tokio::sync::mpsc::unbounded_channel();
    let decisions =
        std::collections::HashMap::from([(approval_id, rb_ipc::ApprovalDecision::approve_once())]);
    fx.app
        .clone()
        .handle_batch_approval(
            &session_id,
            decisions,
            Vec::new(),
            sink,
            CancellationToken::new(),
        )
        .await
        .expect("handle_batch_approval");

    let systems = fx.systems();
    assert_eq!(
        systems.len(),
        2,
        "the approved call led to a second request"
    );
    assert_identical(&systems[0], &systems[1]);
    assert!(text_of(&systems[1]).contains("rule: version one"));
}

/// One prompt serves every turn of a session. `/reload` is the way to pick
/// up a changed file, the same as for the rest of the session's config.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turns_of_one_session_share_the_prompt_until_reload() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    std::fs::write(fx.project.join("AGENTS.md"), "rule: version one").unwrap();
    let session_id = fx.open_session().await;

    fx.send(&session_id, "first").await;
    std::fs::write(fx.project.join("AGENTS.md"), "rule: version two").unwrap();
    std::fs::write(fx.config_dir.join("AGENTS.md"), "global rule").unwrap();
    fx.send(&session_id, "second").await;

    let systems = fx.systems();
    assert_eq!(systems.len(), 2);
    assert_identical(&systems[0], &systems[1]);

    // The shape of a top-level prompt: base prompt, instruction files, env.
    // The stable blocks are flagged for caching and the env block is not.
    let first = &systems[0];
    assert_eq!(first.len(), 3);
    assert!(
        first[0]
            .text
            .starts_with(&format!("You are {HARNESS_NAME}, a coding agent."))
    );
    assert!(first[1].text.contains("rule: version one"));
    assert!(first[2].text.starts_with("<env>"));
    assert!(
        first[2]
            .text
            .contains(&format!("Working directory: {}", fx.project.display()))
    );
    let flags: Vec<bool> = first.iter().map(|block| block.cache).collect();
    assert_eq!(flags, vec![true, true, false]);

    fx.app
        .reload_permissions(&session_id)
        .await
        .expect("reload_permissions");
    fx.send(&session_id, "third").await;

    let systems = fx.systems();
    let reloaded = text_of(&systems[2]);
    assert!(reloaded.contains("rule: version two"));
    // The global file comes from the daemon's config dir and precedes the
    // project's file.
    let global = reloaded.find("global rule").expect("global file loaded");
    let project = reloaded.find("rule: version two").unwrap();
    assert!(global < project);
}

/// The user's `SYSTEM.md` and `APPEND_SYSTEM.md` reach a real request, with
/// the project's `.rustbucket/` ahead of the config dir once the user trusts the
/// workspace. An untrusted project's files replace nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn override_files_shape_the_base_prompt_of_a_request() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    std::fs::write(fx.config_dir.join("SYSTEM.md"), "GLOBAL BASE").unwrap();
    std::fs::write(fx.config_dir.join("APPEND_SYSTEM.md"), "GLOBAL APPENDIX").unwrap();
    std::fs::create_dir_all(fx.project.join(".rustbucket")).unwrap();
    std::fs::write(fx.project.join(".rustbucket/SYSTEM.md"), "PROJECT BASE").unwrap();
    let session_id = fx.open_session().await;

    fx.send(&session_id, "hello").await;

    let systems = fx.systems();
    assert!(
        systems[0][0]
            .text
            .starts_with("GLOBAL BASE\n\nGLOBAL APPENDIX\n\nText in `<reminder"),
        "an untrusted project's SYSTEM.md is not read: {}",
        systems[0][0].text
    );

    crate::testing::trust_project(&fx.app.paths, &fx.project);
    fx.app
        .reload_permissions(&session_id)
        .await
        .expect("reload_permissions");
    fx.send(&session_id, "again").await;

    let systems = fx.systems();
    // What notes are follows the base prompt whatever replaced it.
    assert!(
        systems[1][0]
            .text
            .starts_with("PROJECT BASE\n\nGLOBAL APPENDIX\n\nText in `<reminder"),
        "{}",
        systems[1][0].text
    );
    assert!(systems[1][0].cache);
}

/// Register an agent named `probe` on the session and run it as a child.
async fn spawn_probe(fx: &Fixture, parent_id: &str, prompt: rb_agent::agents::AgentPrompt) {
    use rb_agent::agents::{
        AgentContext, AgentDefinition, AgentModelDefaults, AgentPermissionDefaults,
        SpawnCapability, ToolCapability,
    };

    let runtime = fx.app.get_runtime(parent_id).await.expect("runtime");
    runtime
        .host
        .agents_registry()
        .lock()
        .unwrap()
        .register_agent(AgentDefinition {
            name: "probe".to_string(),
            label: "Probe".to_string(),
            description: String::new(),
            prompt,
            model: AgentModelDefaults::default(),
            tools: ToolCapability::None,
            permission: AgentPermissionDefaults::default(),
            spawn: SpawnCapability::default(),
            context: AgentContext::default(),
            output_schema: None,
            limits: Default::default(),
            isolation: Default::default(),
        })
        .unwrap();
    spawn_agent(fx, parent_id, "probe").await;
}

/// Run agent `agent` as a child of the session.
async fn spawn_agent(fx: &Fixture, parent_id: &str, agent: &str) {
    use rb_agent::agents::{SpawnRequest, SpawnSurface};
    let result = fx
        .app
        .clone()
        .spawn_child(SpawnRequest {
            write_refusals: Default::default(),
            parent_session_id: parent_id.to_string(),
            agent: agent.to_string(),
            task: "look around".to_string(),
            cwd: fx.project.clone(),
            title: None,
            mode_override: None,
            provider_override: None,
            model_override: None,
            effort: None,
            surface: SpawnSurface::Inline,
            workspace_roots: Vec::new(),
            parent_tool_use_id: None,
            output_schema: None,
            isolation: None,
        })
        .await
        .expect("spawn_child");
    assert!(!result.is_error, "{}", result.output);
}

/// A child agent's request: its own prompt in place of the base prompt, then
/// the same instruction files and environment block a top-level session
/// gets, read from the same config dir as its parent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_agent_request_has_its_prompt_the_instruction_files_and_env() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    std::fs::write(fx.config_dir.join("SYSTEM.md"), "TOP LEVEL BASE").unwrap();
    std::fs::write(fx.config_dir.join("AGENTS.md"), "global rule").unwrap();
    std::fs::write(fx.project.join("AGENTS.md"), "project rule").unwrap();
    let parent_id = fx.open_session().await;

    spawn_probe(
        &fx,
        &parent_id,
        rb_agent::agents::AgentPrompt::Text {
            text: "PROBE AGENT PROMPT".to_string(),
        },
    )
    .await;

    let systems = fx.systems();
    assert_eq!(systems.len(), 1, "the child made one request");
    let system = &systems[0];
    assert_eq!(system.len(), 3);

    assert!(
        system[0]
            .text
            .starts_with("PROBE AGENT PROMPT\n\nYou are running as a subagent.")
    );
    assert!(!system[0].text.contains("TOP LEVEL BASE"));
    assert!(
        !system[0]
            .text
            .contains(&format!("You are {HARNESS_NAME}, a coding agent"))
    );

    let global = system[1].text.find("global rule").expect("global file");
    let project = system[1].text.find("project rule").expect("project file");
    assert!(global < project);

    assert!(system[2].text.starts_with("<env>"));
    assert!(
        system[2]
            .text
            .contains(&format!("Working directory: {}", fx.project.display()))
    );
    let flags: Vec<bool> = system.iter().map(|block| block.cache).collect();
    assert_eq!(flags, vec![true, true, false]);
}

/// A function-valued agent prompt runs when the child assembles its prompt,
/// with the child's context, and its text leads the role band ahead of the
/// subagent contract. A patch that hands the definition back keeps it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_with_a_function_prompt_gets_what_the_function_made() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    fx.init_lua(
        "rb.agents.register(\"probe\", { tools = {}, prompt = function(ctx) \
         return \"You probe for \" .. ctx.agent .. (ctx.is_child and \" as a child\" or \"\") end })\n\
         rb.agents.patch(\"probe\", function(spec) spec.label = \"Probe\" return spec end)\n",
    );
    let parent_id = fx.open_session().await;

    spawn_agent(&fx, &parent_id, "probe").await;

    let systems = fx.systems();
    let role = &systems[0][0];
    assert!(
        role.text
            .starts_with("You probe for probe as a child\n\nYou are running as a subagent."),
        "{}",
        role.text
    );
    assert!(role.cache);
}

impl Fixture {
    /// Open a session with the client's options.
    async fn open_with(&self, resume: Option<String>, options: OpenOptions) -> Vec<ServerEvent> {
        let (provider, model) = self.app.default_selection().await;
        self.app
            .open_session_with(
                resume,
                provider,
                model,
                self.project.to_string_lossy().to_string(),
                options,
            )
            .await
            .expect("open_session")
    }

    /// A plugin in the user's plugin directory, on by default, with
    /// `manifest` merged into its `plugin.json` and `files` beside it.
    fn plugin(&self, name: &str, manifest: serde_json::Value, files: &[(&str, &str)]) {
        let dir = self.config_dir.join("plugins").join(name);
        let mut json = serde_json::json!({ "name": name, "default_enabled": true });
        for (key, value) in manifest.as_object().unwrap() {
            json[key] = value.clone();
        }
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("plugin.json"), json.to_string()).unwrap();
        for (rel, text) in files {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    fn init_lua(&self, extra: &str) {
        std::fs::write(
            self.config_dir.join("init.lua"),
            format!("rb.providers.register(\"anthropic\")\n{extra}"),
        )
        .unwrap();
    }
}

fn opened_id(events: &[ServerEvent]) -> String {
    events
        .iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .expect("SessionOpened")
}

fn notices(events: &[ServerEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::MessageAdded { message } => match message.content.first() {
                Some(ContentBlock::Text { text }) => Some(text.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn section<'a>(
    report: &'a rb_schema::prompt::PromptReport,
    id: &str,
) -> &'a rb_schema::prompt::PromptSectionInfo {
    report
        .sections
        .iter()
        .find(|s| s.id == id)
        .unwrap_or_else(|| panic!("no section {id} in {:?}", report.sections))
}

fn git_plugin(fx: &Fixture) {
    fx.plugin(
        "git",
        serde_json::json!({ "prompt": { "sections": ["git.rules", "git.facts"] } }),
        &[
            (
                "prompts/rules.md",
                "---\nid: git.rules\nband: context\n---\nCommit with care.\n",
            ),
            (
                "plugin/prompt.lua",
                "rb.prompt.register({ id = \"git.facts\", band = \"env\", \
                 build = function(ctx) return \"remote for \" .. ctx.model end })\n",
            ),
        ],
    );
}

/// Sections a plugin declares, from a file and from Lua, reach the request
/// in their bands, wrapped with the plugin's name, and the report names
/// their owner. The user's own section follows the plugins' unwrapped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_section_reaches_the_request_in_its_band_with_its_owner() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    git_plugin(&fx);
    fx.init_lua("rb.prompt.register({ id = \"user.style\", text = \"Write tersely.\" })\n");
    std::fs::write(fx.project.join("AGENTS.md"), "project rule").unwrap();
    let id = opened_id(&fx.open_with(None, OpenOptions::default()).await);

    fx.send(&id, "hello").await;

    let system = &fx.systems()[0];
    assert_eq!(system.len(), 3);
    assert!(
        system[1].text.ends_with(
            "<plugin-section plugin=\"git\" id=\"git.rules\">\nCommit with care.\n</plugin-section>\
             \n\nWrite tersely."
        ),
        "{}",
        system[1].text
    );
    assert!(system[1].text.starts_with("# Instruction files"));
    assert!(system[2].text.ends_with(
        "<plugin-section plugin=\"git\" id=\"git.facts\">\nremote for claude-sonnet-4-5\n</plugin-section>"
    ));
    assert!(!system[2].cache);

    let report = fx.app.prompt_report(&id, None).await.expect("report");
    assert_eq!(
        report.snapshot_from,
        rb_schema::prompt::SnapshotFrom::SessionStart
    );
    let rules = section(&report, "git.rules");
    assert_eq!(rules.band, rb_schema::prompt::Band::Context);
    assert_eq!(rules.owner.plugin.as_deref(), Some("git"));
    assert_eq!(rules.owner.layer, rb_schema::registry::Layer::Plugin);
    assert_eq!(
        section(&report, "git.facts").band,
        rb_schema::prompt::Band::Env
    );
    assert_eq!(
        section(&report, "user.style").owner.layer,
        rb_schema::registry::Layer::User
    );
    // The session keeps what it sent.
    let session = fx.app.get_session(&id).await.unwrap();
    let kept = session.lock().await.prompt.clone().expect("kept prompt");
    assert_eq!(kept.plugins, ["git"]);
    assert_eq!(kept.blocks.len(), 3);
}

/// A plugin replaces a section only with an approved `prompt_replace` grant
/// naming it. Without one the call fails, its file applies nothing, and the
/// built-in text stands. With one the file's text takes the section.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replacement_without_a_grant_is_refused() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    let terse = "---\nreplaces: core.base.communicating\n---\nTalk like a pirate.\n";
    fx.plugin(
        "voice",
        serde_json::json!({ "grants": { "prompt_replace": ["core.base.communicating"] } }),
        &[
            ("prompts/terse.md", terse),
            (
                "plugin/voice.lua",
                "rb.prompt.replace(\"core.base.communicating\", { file = \"prompts/terse.md\" })\n",
            ),
        ],
    );
    let id = opened_id(&fx.open_with(None, OpenOptions::default()).await);
    fx.send(&id, "hello").await;

    let role = &fx.systems()[0][0].text;
    assert!(role.contains("# Communicating"));
    assert!(!role.contains("pirate"));
    let runtime = fx.app.get_runtime(&id).await.unwrap();
    let voice = runtime.plugins.set.get("voice").expect("voice");
    let messages: Vec<&str> = voice
        .info
        .diagnostics
        .iter()
        .map(|d| d.message.as_str())
        .collect();
    assert!(
        messages
            .iter()
            .any(|m| m
                .contains("needs an approved prompt_replace grant naming core.base.communicating")),
        "{messages:?}"
    );

    // A run that grants it.
    let id = opened_id(
        &fx.open_with(
            None,
            OpenOptions {
                grants: vec!["voice:prompt_replace:core.base.communicating".to_string()],
                ..OpenOptions::default()
            },
        )
        .await,
    );
    fx.send(&id, "hello").await;
    let role = &fx.systems()[1][0].text;
    assert!(role.contains(
        "<plugin-section plugin=\"voice\" id=\"core.base.communicating\">\nTalk like a pirate.\n</plugin-section>"
    ));
    assert!(!role.contains("# Communicating"));
    let report = fx.app.prompt_report(&id, None).await.unwrap();
    let info = section(&report, "core.base.communicating");
    assert_eq!(info.owner.plugin.as_deref(), Some("voice"));
    assert_eq!(
        info.replaced.as_ref().map(|o| o.layer),
        Some(rb_schema::registry::Layer::Builtin)
    );
}

/// A resumed session sends the bytes it started with though its plugins
/// changed, and says so. `/reload` assembles the prompt again and marks the
/// point.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_session_replays_its_prompt_after_the_plugin_set_changed() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    git_plugin(&fx);
    let id = opened_id(&fx.open_with(None, OpenOptions::default()).await);
    fx.send(&id, "first").await;
    assert!(text_of(&fx.systems()[0]).contains("Commit with care."));
    fx.app.close_session(&id).await.expect("close");

    fx.init_lua(r#"rb.plugins.setup({ spec = { { "git", enabled = false } } })"#);
    let events = fx.open_with(Some(id.clone()), OpenOptions::default()).await;
    let said = notices(&events);
    assert!(
        said.iter()
            .any(|n| n.contains("git no longer enabled but still in it") && n.contains("/reload")),
        "{said:?}"
    );
    fx.send(&id, "second").await;
    let systems = fx.systems();
    assert_identical(&systems[0], &systems[1]);
    let report = fx.app.prompt_report(&id, None).await.unwrap();
    assert_eq!(
        report.snapshot_from,
        rb_schema::prompt::SnapshotFrom::ResumedSnapshot
    );

    fx.app.reload_permissions(&id).await.expect("reload");
    fx.send(&id, "third").await;
    assert!(!text_of(&fx.systems()[2]).contains("Commit with care."));
    let session = fx.app.get_session(&id).await.unwrap();
    let record = session.lock().await;
    assert_eq!(record.prompt_epochs.len(), 1);
    assert_eq!(
        record.prompt_epochs[0].reason,
        rb_schema::prompt::EpochReason::Reload
    );
    assert!(record.prompt_epochs[0].at_message > 0);
}

/// The prompt text of the bundled `explore` agent in session `id`.
async fn explore_prompt(fx: &Fixture, id: &str) -> String {
    let runtime = fx.app.get_runtime(id).await.unwrap();
    let registry = runtime.host.agents_registry();
    let agent = registry.lock().unwrap().get_agent("explore").cloned();
    match agent.expect("the bundled explore agent").prompt {
        rb_agent::agents::AgentPrompt::Text { text } => text.trim().to_string(),
        other => panic!("{other:?}"),
    }
}

/// `rustbucket run --agent <name> --child`: the agent's prompt, the subagent
/// contract and what notes are, the shape of a spawned child. Without
/// `--child` the agent's prompt takes the base prompt's place and no
/// contract follows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_run_assembles_the_child_shape() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    let contract = rb_agent::prompt::builtin_text("core.subagent").unwrap();
    let reminders = rb_agent::prompt::builtin_text("core.reminders").unwrap();
    assert!(contract.starts_with("You are running as a subagent."));

    let child = fx.open_session().await;
    fx.app
        .set_run_options(&child, None, None, None, Some("explore".into()), None, true)
        .await
        .expect("child run options");
    let runtime = fx.app.get_runtime(&child).await.unwrap();
    let init = Engine::prompt_init(&runtime.system_prompt).expect("assembled for init");
    let ids: Vec<&str> = init.sections.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(
        ids,
        ["core.agent", "core.subagent", "core.reminders", "core.env"]
    );
    fx.send(&child, "look").await;
    let own = explore_prompt(&fx, &child).await;
    assert_eq!(
        fx.systems()[0][0].text,
        format!("{own}\n\n{contract}\n\n{reminders}")
    );
    let report = fx.app.prompt_report(&child, None).await.unwrap();
    assert_eq!(report.shape, rb_schema::prompt::Shape::Child);
    assert_eq!(report.agent.as_deref(), Some("explore"));

    let lead = fx.open_session().await;
    fx.app
        .set_run_options(&lead, None, None, None, Some("explore".into()), None, false)
        .await
        .expect("lead run options");
    fx.send(&lead, "look").await;
    assert_eq!(fx.systems()[1][0].text, format!("{own}\n\n{reminders}"));

    // `--child` names an agent.
    let bare = fx.open_session().await;
    let refused = fx
        .app
        .set_run_options(&bare, None, None, None, None, None, true)
        .await;
    assert!(refused.is_err());
}

/// `GetPrompt` with an agent reports the prompt a child of that agent gets,
/// assembled for the report and not the session's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_report_of_an_agent_is_its_child_shape() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    let id = fx.open_session().await;
    let events = fx
        .app
        .get_prompt(&id, Some("explore".to_string()))
        .await
        .expect("get_prompt");
    let ServerEvent::PromptReport { report, .. } = &events[0] else {
        panic!("{events:?}");
    };
    assert_eq!(report.shape, rb_schema::prompt::Shape::Child);
    assert_eq!(
        report.snapshot_from,
        rb_schema::prompt::SnapshotFrom::AssembledNow
    );
    assert!(report.sections.iter().any(|s| s.id == "core.subagent"));
    // Asking does not fix the session's own prompt.
    let runtime = fx.app.get_runtime(&id).await.unwrap();
    assert!(!runtime.system_prompt.is_assembled());
    assert!(fx.app.get_prompt(&id, Some("nobody".into())).await.is_err());
}

/// `prompt.remove` and `prompt.use` of `rb.opt.prompt`: the user's word on
/// any section, and the variant a plugin offers taking a section's place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_removes_a_section_and_selects_an_offered_variant() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    fx.plugin(
        "house",
        serde_json::json!({ "prompt": { "sections": ["house.terse"] } }),
        &[(
            "prompts/terse.md",
            "---\noffers: core.base.communicating\nid: house.terse\n---\nBe terse.\n",
        )],
    );
    let id = opened_id(&fx.open_with(None, OpenOptions::default()).await);
    fx.send(&id, "hello").await;
    let role = fx.systems()[0][0].text.clone();
    assert!(role.contains("# Communicating"), "offered, not selected");
    assert!(role.contains("# Delegating"));

    fx.init_lua(
        "rb.opt.prompt = { remove = { 'core.base.delegating' }, \
         use = { ['core.base.communicating'] = 'house.terse' } }",
    );
    let id = opened_id(&fx.open_with(None, OpenOptions::default()).await);
    fx.send(&id, "hello").await;
    let role = fx.systems()[1][0].text.clone();
    assert!(!role.contains("# Delegating"));
    assert!(role.contains(
        "<plugin-section plugin=\"house\" id=\"core.base.communicating\">\nBe terse.\n</plugin-section>"
    ));
    let report = fx.app.prompt_report(&id, None).await.unwrap();
    assert_eq!(
        section(&report, "core.base.delegating").omitted.as_deref(),
        Some("removed by user")
    );
    assert_eq!(
        section(&report, "core.base.communicating").offered,
        ["house.terse"]
    );
}

/// Project declarations are inert without trust and outrank user acts with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn modular_prompt_project_requires_trust_and_outranks_user() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    fx.plugin(
        "house",
        serde_json::json!({ "prompt": { "sections": ["house.terse"] } }),
        &[(
            "prompts/terse.md",
            "---\noffers: core.base.communicating\nid: house.terse\n---\nPROJECT VARIANT\n",
        )],
    );
    std::fs::write(
        fx.config_dir.join("init.lua"),
        "rb.opt.prompt={remove={'core.base.communicating'}}",
    )
    .unwrap();
    std::fs::create_dir_all(fx.project.join(".rustbucket")).unwrap();
    std::fs::write(
        fx.project.join(".rustbucket/init.lua"),
        "rb.opt.prompt={use={['core.base.communicating']='house.terse'}}",
    )
    .unwrap();
    let id = opened_id(&fx.open_with(None, OpenOptions::default()).await);
    fx.send(&id, "hello").await;
    assert!(!text_of(&fx.systems()[0]).contains("PROJECT VARIANT"));
    crate::testing::trust_project(&fx.app.paths, &fx.project);
    fx.app.reload_permissions(&id).await.unwrap();
    fx.send(&id, "again").await;
    assert!(text_of(&fx.systems()[1]).contains("PROJECT VARIANT"));
    let report = fx.app.prompt_report(&id, None).await.unwrap();
    assert!(
        section(&report, "core.base.communicating")
            .omitted
            .is_none()
    );
}

/// Declarative arrays replace across authorities without clearing runtime acts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn modular_prompt_project_removal_list_replaces_user_list() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    std::fs::write(
        fx.config_dir.join("init.lua"),
        "rb.opt.prompt={remove={'core.base.delegating'}}",
    )
    .unwrap();
    // A removal acts on what is registered, so it runs once the plugins are.
    std::fs::create_dir_all(fx.config_dir.join("after")).unwrap();
    std::fs::write(
        fx.config_dir.join("after/init.lua"),
        "rb.prompt.remove('core.base.tools')",
    )
    .unwrap();
    std::fs::create_dir_all(fx.project.join(".rustbucket")).unwrap();
    let project_init = fx.project.join(".rustbucket/init.lua");
    std::fs::write(&project_init, "rb.opt.prompt={remove={}}").unwrap();
    crate::testing::trust_project(&fx.app.paths, &fx.project);
    let id = opened_id(&fx.open_with(None, OpenOptions::default()).await);
    fx.send(&id, "empty list").await;
    assert!(text_of(&fx.systems()[0]).contains("# Delegating"));
    let report = fx.app.prompt_report(&id, None).await.unwrap();
    assert!(section(&report, "core.base.delegating").omitted.is_none());
    assert_eq!(
        section(&report, "core.base.tools").omitted.as_deref(),
        Some("removed by user")
    );

    std::fs::write(
        &project_init,
        "rb.opt.prompt={remove={'core.base.communicating'}}",
    )
    .unwrap();
    crate::testing::trust_project(&fx.app.paths, &fx.project);
    fx.app.reload_permissions(&id).await.unwrap();
    fx.send(&id, "replacement list").await;
    let text = text_of(&fx.systems()[1]);
    assert!(text.contains("# Delegating"));
    assert!(!text.contains("# Communicating"));
    let report = fx.app.prompt_report(&id, None).await.unwrap();
    assert!(section(&report, "core.base.delegating").omitted.is_none());
    assert_eq!(
        section(&report, "core.base.communicating")
            .omitted
            .as_deref(),
        Some("removed by project")
    );
    assert_eq!(
        section(&report, "core.base.tools").omitted.as_deref(),
        Some("removed by user")
    );

    // An id the prompt gate refuses (`core.agent` is the agent's own prompt)
    // is an error at the line that assigned it. Only that id is dropped: the
    // project's valid removals in the same list apply, and the user's
    // `after/init.lua` removal is untouched.
    std::fs::write(
        &project_init,
        "rb.opt.prompt={remove={'core.agent','core.base.communicating'}}",
    )
    .unwrap();
    crate::testing::trust_project(&fx.app.paths, &fx.project);
    let events = fx
        .app
        .reload_permissions(&id)
        .await
        .expect("a config error never refuses a reload");
    let errors = fx.app.get_runtime(&id).await.unwrap().config_errors.clone();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].path.contains(".rustbucket/init.lua:1"),
        "{:?}",
        errors[0]
    );
    assert!(errors[0].message.contains("core.agent"), "{:?}", errors[0]);
    let said = notices(&events);
    assert!(
        said.iter()
            .any(|n| n.starts_with("config error") && n.contains("core.agent")),
        "{said:?}"
    );
    fx.send(&id, "after the reload").await;
    let text = text_of(&fx.systems()[2]);
    assert!(!text.is_empty(), "the session still sends a prompt");
    assert!(
        !text.contains("# Communicating"),
        "the valid removal applied"
    );
    let report = fx.app.prompt_report(&id, None).await.unwrap();
    assert_eq!(
        section(&report, "core.base.communicating")
            .omitted
            .as_deref(),
        Some("removed by project")
    );
    assert_eq!(
        section(&report, "core.base.tools").omitted.as_deref(),
        Some("removed by user"),
        "the user's after/init.lua removal is untouched"
    );
}

/// Later patches replay over earlier ones before acts are emitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn modular_prompt_replays_earlier_patches_and_preserves_callbacks() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    fx.plugin(
        "house",
        serde_json::json!({ "prompt": { "sections": ["house.terse", "house.note"] } }),
        &[
            (
                "prompts/terse.md",
                "---\noffers: core.base.communicating\nid: house.terse\n---\nMODULAR TERSE\n",
            ),
            (
                "prompts/note.md",
                "---\nid: house.note\n---\nDROPPABLE NOTE\n",
            ),
        ],
    );
    std::fs::create_dir_all(fx.config_dir.join("lua/user")).unwrap();
    std::fs::write(
        fx.config_dir.join("init.lua"),
        "rb.opt.prompt = { max_total_bytes = 1, remove = { 'core.base.delegating' }, \
         use = { ['core.base.communicating'] = 'house.terse' } }\nrequire('user.prompt')",
    )
    .unwrap();
    let module = fx.config_dir.join("lua/user/prompt.lua");
    std::fs::write(
        &module,
        r#"
        rb.opt.prompt = {max_total_bytes=rb.json.null, remove={}, use={}}
        rb.prompt.register({id='user.callback', text='CALLBACK SURVIVES'})
    "#,
    )
    .unwrap();
    let id = opened_id(&fx.open_with(None, OpenOptions::default()).await);
    fx.send(&id, "hello").await;
    let text = text_of(&fx.systems()[0]);
    assert!(
        text.contains("# Delegating"),
        "an empty list replaces the earlier removal: {text}"
    );
    assert!(
        text.contains("MODULAR TERSE"),
        "an empty map keeps the earlier selection"
    );
    assert!(text.contains("CALLBACK SURVIVES"));
    assert!(
        text.contains("DROPPABLE NOTE"),
        "null clears the earlier cap"
    );
    let report = fx.app.prompt_report(&id, None).await.unwrap();
    assert!(section(&report, "core.base.delegating").omitted.is_none());

    std::fs::write(&module, "rb.opt.prompt={remove={'core.base.delegating'},use={['core.base.communicating']='house.terse'}}").unwrap();
    // Keep the explicit cap clear while testing source attribution.
    std::fs::write(
        fx.config_dir.join("init.lua"),
        "rb.opt.prompt={max_total_bytes=rb.json.null}\nrequire('user.prompt')",
    )
    .unwrap();
    fx.app.reload_permissions(&id).await.unwrap();
    fx.send(&id, "again").await;
    assert!(!text_of(&fx.systems()[1]).contains("# Delegating"));
    let report = fx.app.prompt_report(&id, None).await.unwrap();
    assert_eq!(
        section(&report, "core.base.delegating").omitted.as_deref(),
        Some("removed by user")
    );
    assert_eq!(
        section(&report, "core.base.communicating")
            .owner
            .plugin
            .as_deref(),
        Some("house")
    );
    std::fs::write(&module, "rb.opt.prompt={max_total_bytes=1}").unwrap();
    fx.app.reload_permissions(&id).await.unwrap();
    fx.send(&id, "capped").await;
    assert!(!text_of(&fx.systems()[2]).contains("DROPPABLE NOTE"));
    let report = fx.app.prompt_report(&id, None).await.unwrap();
    assert!(section(&report, "house.note").omitted.is_some());
}

/// The first session of a config writes the baseline and says nothing. A
/// later one that a plugin added a section to says what changed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_plugin_section_is_a_change_against_the_baseline() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    let first = fx.open_session().await;
    fx.send(&first, "hello").await;
    let report = fx.app.prompt_report(&first, None).await.unwrap();
    assert!(report.changes.is_empty());
    assert!(
        fx.app
            .paths
            .data_dir
            .join(crate::prompt::BASELINE_FILE)
            .is_file()
    );

    git_plugin(&fx);
    let second = opened_id(&fx.open_with(None, OpenOptions::default()).await);
    fx.send(&second, "hello").await;
    let report = fx.app.prompt_report(&second, None).await.unwrap();
    assert!(
        report
            .changes
            .contains(&rb_schema::prompt::PromptChange::Added {
                section: "git.rules".to_string(),
                owner: "plugin:git".to_string()
            }),
        "{:?}",
        report.changes
    );

    // The same config again: nothing new.
    let third = opened_id(&fx.open_with(None, OpenOptions::default()).await);
    fx.send(&third, "hello").await;
    assert!(
        fx.app
            .prompt_report(&third, None)
            .await
            .unwrap()
            .changes
            .is_empty()
    );
}

/// What `rb.prompt` refuses, as each owner sees it. The script collects the
/// errors and puts them in a section of its own, which the report shows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rb_prompt_holds_each_owner_to_its_own_ids_and_grants() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    let collect = |id: &str, calls: &str| {
        format!(
            "local errs = {{}}\n\
             local function try(f, ...) local ok, err = pcall(f, ...) \
             if ok then table.insert(errs, \"ok\") else table.insert(errs, tostring(err)) end end\n\
             {calls}\n\
             rb.prompt.register({{ id = \"{id}\", text = table.concat(errs, \"\\n\") }})\n"
        )
    };
    fx.plugin(
        "kit",
        serde_json::json!({ "prompt": { "sections": ["kit.errors", "kit.ok", "kit.variant"] } }),
        &[
            ("prompts/variant.md", "Be brief."),
            (
                "plugin/kit.lua",
                &collect(
                    "kit.errors",
                    r#"try(rb.prompt.register, { id = "kit.undeclared", text = "x" })
try(rb.prompt.register, { id = "other.x", text = "x" })
try(rb.prompt.register, { id = "kit.ok", text = "x", band = "nowhere" })
try(rb.prompt.register, { id = "kit.ok", text = "x", file = "prompts/variant.md" })
try(rb.prompt.register, { id = "kit.ok", text = "x", color = "red" })
try(rb.prompt.replace, "core.base.tools", { text = "x" })
try(rb.prompt.replace, "core.base.safety", { file = "prompts/variant.md" })
try(rb.prompt.remove, "core.reminders")
try(rb.prompt.remove, "core.base")
try(rb.prompt.remove, "core.instructions")
try(rb.prompt.core, "core.env", { text = "x" })
try(rb.prompt.use, "core.base.tools", "kit.variant")
try(rb.prompt.offer, { section = "core.base.tools", id = "kit.variant", file = "prompts/variant.md" })
try(rb.prompt.offer, { section = "core.base.tools", id = "kit.variant", file = "../plugin.json" })
try(rb.prompt.register, { id = "kit.ok", text = "fine" })"#,
                ),
            ),
        ],
    );
    fx.init_lua(&collect(
        "user.errors",
        r#"try(rb.prompt.register, { id = "kit.mine", text = "x" })
try(rb.prompt.register, { id = "user.file", file = "prompts/x.md" })
try(rb.prompt.replace, "core.agent", { text = "x" })
try(rb.prompt.replace, "core.base.tools", { text = "x", agents = "children" })
try(rb.prompt.replace, "core.base.safety", { text = "Be safe, user." })
try(rb.prompt.offer, { section = "core.base.tools", id = "user.v", file = "prompts/x.md" })
try(rb.prompt.use, "core.base.tools", "kit.variant")"#,
    ));
    let id = opened_id(&fx.open_with(None, OpenOptions::default()).await);
    let report = fx.app.prompt_report(&id, None).await.unwrap();
    let text = |id: &str| {
        report
            .texts
            .iter()
            .find(|t| t.id == id)
            .unwrap_or_else(|| panic!("no text of {id}: {:?}", report.sections))
            .text
            .clone()
    };
    let kit: Vec<String> = text("kit.errors").lines().map(str::to_string).collect();
    let expect = [
        "kit.undeclared is not declared under prompt.sections",
        "\"other.x\" is not \"kit.<name>\"",
        "band \"nowhere\" is not role, context or env",
        "give exactly one of text, file or build",
        "unknown key \"color\"",
        "a plugin replaces a section with a prompts/*.md file",
        "needs an approved prompt_replace grant naming core.base.safety",
        "needs an approved prompt_replace grant naming core.reminders",
        "needs an approved prompt_replace grant naming core.base",
        "core.instructions is protected",
        "only the runtime's prompt component defines core sections",
        "needs an approved prompt_replace grant naming core.base.tools",
        "ok",
        "is not a prompts/*.md path",
        "ok",
    ];
    assert_eq!(kit.len(), expect.len(), "{kit:#?}");
    for (line, want) in kit.iter().zip(expect) {
        assert!(line.contains(want), "{line:?} lacks {want:?}");
    }
    let user: Vec<String> = text("user.errors").lines().map(str::to_string).collect();
    let expect = [
        "\"kit.mine\" is not \"user.<name>\"",
        "file names a plugin's prompts/ file",
        "change it with rb.agents.patch",
        "exists only in the top-level prompt",
        "ok",
        "only a plugin offers a variant",
        "ok",
    ];
    assert_eq!(user.len(), expect.len(), "{user:#?}");
    for (line, want) in user.iter().zip(expect) {
        assert!(line.contains(want), "{line:?} lacks {want:?}");
    }
    // The user may replace a protected section, and select a variant.
    assert_eq!(text("core.base.safety"), "Be safe, user.");
    assert_eq!(text("core.base.tools"), "Be brief.");
    assert_eq!(text("kit.ok"), "fine");

    // After the load the registry is frozen.
    let runtime = fx.app.get_runtime(&id).await.unwrap();
    let frozen = runtime
        .host
        .lua()
        .load(r#"return select(2, pcall(rb.prompt.register, { id = "user.late", text = "x" }))"#)
        .eval::<String>()
        .unwrap();
    assert!(
        frozen.contains("registry frozen") || frozen.contains("only while the user's files load"),
        "{frozen}"
    );
    let listed = runtime
        .host
        .lua()
        .load(r#"local n = 0 for _, row in ipairs(rb.prompt.list()) do if row.id == "kit.ok" and row.owner == "plugin:kit" then n = n + 1 end end return n"#)
        .eval::<i64>()
        .unwrap();
    assert_eq!(listed, 1);
}

/// A mode registered by a file that no longer loads is gone. A reload, a
/// resume and an open succeed in the default mode, with an error diagnostic
/// that names the mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mode_that_is_no_longer_registered_falls_back_to_the_default() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    let register =
        "rb.permissions.register_mode('late', { label = 'Late', default = 'ask', rules = {} })";
    fx.init_lua(register);
    let id = opened_id(&fx.open_with(None, OpenOptions::default()).await);
    fx.app
        .set_permission_mode(&id, "late".to_string())
        .await
        .expect("the mode is registered");
    let mode_of = |app: &std::sync::Arc<crate::Engine>, id: String| {
        let app = app.clone();
        async move { app.get_runtime(&id).await.unwrap().current_mode().await }
    };
    assert_eq!(mode_of(&fx.app, id.clone()).await, "late");

    // An edit puts an error above the registration.
    fx.init_lua(&format!("error('above the mode')\n{register}"));
    let events = fx
        .app
        .reload_permissions(&id)
        .await
        .expect("a missing mode never refuses a reload");
    assert_eq!(mode_of(&fx.app, id.clone()).await, "regular");
    let said = notices(&events);
    assert!(
        said.iter()
            .any(|n| n.starts_with("config error") && n.contains("'late'")),
        "{said:?}"
    );

    // The file is fixed: a reload restores the mode, as a resume would.
    fx.init_lua(register);
    fx.app.reload_permissions(&id).await.unwrap();
    assert_eq!(mode_of(&fx.app, id.clone()).await, "late");

    // Resume: the saved mode is `late`.
    fx.app
        .set_permission_mode(&id, "regular".to_string())
        .await
        .unwrap();
    fx.init_lua(register);
    fx.app.reload_permissions(&id).await.unwrap();
    fx.app
        .set_permission_mode(&id, "late".to_string())
        .await
        .unwrap();
    fx.app.close_session(&id).await.unwrap();
    fx.init_lua(&format!("error('above the mode')\n{register}"));
    let events = fx.open_with(Some(id.clone()), OpenOptions::default()).await;
    assert_eq!(opened_id(&events), id);
    assert_eq!(mode_of(&fx.app, id.clone()).await, "regular");
    let said = notices(&events);
    assert!(
        said.iter().any(|n| n.contains("'late'")),
        "resume names the mode: {said:?}"
    );
    let errors = fx.app.get_runtime(&id).await.unwrap().config_errors.clone();
    assert!(
        errors
            .iter()
            .any(|e| e.message.contains("'late'") && e.path.ends_with("init.lua")),
        "{errors:?}"
    );
    fx.app.close_session(&id).await.unwrap();

    // Open: `default_permission_mode` names a mode nobody registered.
    fx.init_lua("rb.opt.permissions = { default_mode = 'nowhere' }");
    let events = fx.open_with(None, OpenOptions::default()).await;
    let fresh = opened_id(&events);
    assert_eq!(mode_of(&fx.app, fresh).await, "regular");
    let said = notices(&events);
    assert!(
        said.iter().any(|n| n.contains("nowhere")),
        "open names the mode: {said:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn goal_restored_on_first_request_after_compaction_with_a_fresh_system_prompt() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    let rules = fx.project.join("AGENTS.md");
    std::fs::write(&rules, "project instruction one").unwrap();
    let id = fx.open_session().await;
    fx.app
        .run_command(
            &id,
            "goal",
            "set Exercise the parser",
            rb_ipc::CommandOrigin::Client,
            &fx.app.get_bus(&id).await.unwrap(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    for n in 0..4 {
        fx.send(&id, &format!("question {n}")).await;
    }
    std::fs::write(&rules, "project instruction two").unwrap();
    let (tx, _events) = tokio::sync::mpsc::unbounded_channel();
    fx.app
        .clone()
        .compact_session(&id, None, tx, CancellationToken::new())
        .await
        .unwrap();
    fx.send(&id, "continue").await;
    let requests = fx.requests.lock().unwrap();
    let last = requests.last().unwrap();
    assert!(text_of(&requests[0].system).contains("project instruction one"));
    let system = text_of(&last.system);
    assert!(system.contains("project instruction two"));
    assert!(!system.contains("Exercise the parser"));
    // Look at the fresh note, not an earlier occurrence in retained history.
    for request in [&requests[0], last] {
        let latest = request.messages.last().unwrap();
        assert!(
            latest.content.iter().any(|block| matches!(block,
                ContentBlock::Reminder { kind, text, .. }
                    if kind == "goal" && text.contains("Active session goal: Exercise the parser")
            )),
            "{latest:?}"
        );
    }
}
