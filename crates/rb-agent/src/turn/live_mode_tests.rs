use super::{RunTurnOptions, TurnInput, TurnOutcome};
use crate::session::{SessionRecord, store::SessionStore};
use futures_util::StreamExt as _;
use rb_providers::testing::{Script, ScriptedProvider, stop, text, tool_call};
use rb_schema::session::OwnerInput;
use rb_schema::transcript::{ContentBlock, TranscriptMessage};
use rb_tools::{
    AskInfo, GateCall, GateContext, GateDecision, Tool, ToolCategory, ToolContext, ToolDescriptor,
    ToolGate, ToolOutput, ToolPermissionSpec,
};
use std::sync::{Arc, Mutex};

struct SwitchTool {
    descriptor: ToolDescriptor,
    mode: Arc<Mutex<String>>,
    next: String,
}

#[async_trait::async_trait]
impl Tool for SwitchTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }
    async fn run(&self, _input: serde_json::Value, _ctx: &ToolContext) -> ToolOutput {
        *self.mode.lock().unwrap() = self.next.clone();
        ToolOutput::ok("switched")
    }
}

struct ModeGate;
#[async_trait::async_trait]
impl ToolGate for ModeGate {
    async fn check(
        &self,
        call: &GateCall<'_>,
        ctx: &GateContext<'_>,
    ) -> anyhow::Result<GateDecision> {
        Ok(match (ctx.mode, call.name) {
            (_, "switch") | ("dangerous", _) => GateDecision::Allow {
                settled: vec![],
                repo_programs_off: false,
            },
            ("plan", _) => GateDecision::Deny {
                reason: "plan forbids writing".into(),
            },
            _ => GateDecision::Ask(AskInfo {
                origin: rb_tools::AskOrigin::ModeDefault,
                standing: true,
                checkpoint: None,
                reason: Some("approval required".into()),
                matched_rules: vec![],
                tool_asked: true,
                scope: vec![],
                settled: vec![],
            }),
        })
    }
}

fn descriptor(name: &str) -> ToolDescriptor {
    ToolDescriptor {
        name: name.into(),
        description: name.into(),
        input_schema: serde_json::json!({"type":"object"}),
        category: ToolCategory::Write,
        permission: ToolPermissionSpec {
            category: ToolCategory::Write,
            params: vec![],
        },
        concurrency: Default::default(),
    }
}

#[tokio::test]
async fn a_mode_switch_between_calls_rejudges_the_unexecuted_batch() {
    for (initial, next, expected) in [
        ("dangerous", "regular", "ask"),
        ("regular", "dangerous", "run"),
        ("dangerous", "plan", "deny"),
    ] {
        let dir = rb_testing::TestDir::new();
        let mode = Arc::new(Mutex::new(initial.to_string()));
        let streams = if initial == "regular" {
            vec![
                [tool_call("first", "switch", "{}"), vec![stop(None)]].concat(),
                [tool_call("second", "write", "{}"), vec![stop(None)]].concat(),
                vec![text("done"), stop(None)],
            ]
        } else {
            vec![
                [
                    tool_call("first", "switch", "{}"),
                    tool_call("second", "write", "{}"),
                    vec![stop(None)],
                ]
                .concat(),
                vec![text("done"), stop(None)],
            ]
        };
        let provider = ScriptedProvider::streams(streams);
        let mut setup = crate::test_support::turn_setup(
            provider.clone(),
            Arc::new(crate::test_support::regular_engine()),
            dir.to_path_buf(),
            "m",
        );
        setup.mode = initial.into();
        setup.live_mode = Some(Arc::new({
            let mode = mode.clone();
            move || mode.lock().unwrap().clone()
        }));
        setup.gate = Arc::new(ModeGate);
        setup.tools = [
            Arc::new(SwitchTool {
                descriptor: descriptor("switch"),
                mode: mode.clone(),
                next: next.into(),
            }) as Arc<dyn Tool>,
            Arc::new(SwitchTool {
                descriptor: descriptor("write"),
                mode: mode.clone(),
                next: next.into(),
            }) as Arc<dyn Tool>,
        ]
        .into_iter()
        .collect();
        let mut session = SessionRecord::new("scripted", "m", &dir.to_string_lossy());
        session.messages.push(TranscriptMessage::user_text("work"));
        let store = SessionStore::new(dir.join("sessions"));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<rb_schema::event::TurnEvent>();
        let outcome = super::run_turn_with_options(
            &setup,
            &mut session,
            &store,
            tx.into(),
            TurnInput::Continue,
            RunTurnOptions::default(),
        )
        .await
        .unwrap();
        match expected {
            "ask" => assert!(
                matches!(outcome, TurnOutcome::AwaitingApproval { ref asks, .. } if asks.len() == 1 && asks[0].item.mode == "regular")
            ),
            _ => {
                assert!(matches!(outcome, TurnOutcome::Completed { .. }));
                let result = session
                    .messages
                    .iter()
                    .flat_map(|m| &m.content)
                    .find_map(|b| match b {
                        ContentBlock::ToolResult {
                            tool_use_id,
                            is_error,
                            ..
                        } if tool_use_id == "second" => Some(*is_error),
                        _ => None,
                    })
                    .unwrap();
                assert_eq!(result, expected == "deny");
            }
        }
    }
}

struct FixtureReviewer(
    crate::host::ProviderHandle,
    String,
    rb_schema::auto_review::AutoReviewConfig,
);
#[async_trait::async_trait]
impl crate::auto::AutoReviewHost for FixtureReviewer {
    fn config(&self, mode: &str) -> Option<rb_schema::auto_review::AutoReviewConfig> {
        (mode == self.1).then(|| self.2.clone())
    }
    async fn resolve(
        &self,
        _: &rb_schema::auto_review::AutoReviewConfig,
    ) -> anyhow::Result<crate::auto::ReviewModel> {
        Ok(crate::auto::ReviewModel {
            provider: self.0.clone(),
            provider_name: "scripted".into(),
            model: "reviewer-model".into(),
            pricing: Default::default(),
        })
    }
}
fn enable_review(setup: &mut super::TurnSetup) {
    setup.state.insert(crate::auto::AutoAuthority::root());
    setup
        .state
        .insert(crate::auto::AutoReviewHandle(Arc::new(FixtureReviewer(
            setup.provider.clone(),
            setup.mode.clone(),
            Default::default(),
        ))));
}

#[tokio::test]
async fn auto_only_reviews_default_ask_with_verified_intent() {
    for trusted in [false, true] {
        let dir = rb_testing::TestDir::new();
        let provider = ScriptedProvider::streams(vec![
            [
                tool_call("call", "write", r#"{"path":"file.txt"}"#),
                vec![stop(None)],
            ]
            .concat(),
            vec![
                text(r#"{"decision":"allow","reason":"requested edit"}"#),
                stop(None),
            ],
            vec![text("finished"), stop(None)],
        ]);
        let mut setup = crate::test_support::turn_setup(
            provider.clone(),
            Arc::new(crate::test_support::regular_engine()),
            dir.to_path_buf(),
            "m",
        );
        setup.mode = "auto".into();
        enable_review(&mut setup);
        setup.gate = Arc::new(ModeGate);
        setup.tools = [Arc::new(SwitchTool {
            descriptor: descriptor("write"),
            mode: Arc::new(Mutex::new("auto".into())),
            next: "auto".into(),
        }) as Arc<dyn Tool>]
        .into_iter()
        .collect();
        let mut session = SessionRecord::new("scripted", "m", &dir.to_string_lossy());
        let message = TranscriptMessage::user_text("edit file.txt");
        if trusted {
            session.owner_inputs.push(OwnerInput {
                message_id: message.id.clone(),
                text: "edit file.txt".into(),
            });
        }
        session.messages.push(message);
        let store = SessionStore::new(dir.join("sessions"));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<rb_schema::event::TurnEvent>();
        let outcome = super::run_turn_with_options(
            &setup,
            &mut session,
            &store,
            tx.into(),
            TurnInput::Continue,
            RunTurnOptions::default(),
        )
        .await
        .unwrap();
        let approval = session
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .find_map(|block| match block {
                rb_schema::transcript::ContentBlock::ToolResult {
                    display: Some(display),
                    ..
                } => display.get("auto_approval").cloned(),
                _ => None,
            });
        if trusted {
            assert_eq!(
                approval,
                Some(serde_json::json!({
                    "reviewer":"scripted/reviewer-model",
                    "reason":"Auto reviewer approved this action against user intent and policy"
                }))
            );
            assert!(matches!(outcome, TurnOutcome::Completed { .. }));
            assert_eq!(provider.calls(), 3);
        } else {
            let TurnOutcome::AwaitingApproval { asks, .. } = outcome else {
                panic!("untrusted input must require approval");
            };
            let reason = &asks[0].item.reason;
            assert!(reason.contains("Auto review: defer"), "{reason}");
            assert!(reason.contains("owner-admitted instructions"), "{reason}");
            assert!(reason.contains("Reviewer:"), "{reason}");
            assert!(reason.contains("approval required"), "{reason}");
            assert_eq!(provider.calls(), 1);
            assert!(approval.is_none());
        }
    }
}

#[derive(Debug)]
struct ReviewSteer {
    ready: std::sync::atomic::AtomicBool,
    deliveries: std::sync::atomic::AtomicUsize,
    message: Mutex<Option<crate::inject::SteerMessage>>,
}
impl crate::inject::SteerQueue for ReviewSteer {
    fn pending(&self) -> Vec<crate::inject::SteerMessage> {
        if self
            .deliveries
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            == 0
        {
            return vec![];
        }
        self.message.lock().unwrap().clone().into_iter().collect()
    }
    fn has_pending(&self) -> bool {
        self.ready.load(std::sync::atomic::Ordering::SeqCst)
            && self.message.lock().unwrap().is_some()
    }
    fn delivered(&self, _: &[String]) {
        self.message.lock().unwrap().take();
    }
}
struct SteeringReviewer(FixtureReviewer, Arc<ReviewSteer>);
#[async_trait::async_trait]
impl crate::auto::AutoReviewHost for SteeringReviewer {
    fn config(&self, mode: &str) -> Option<rb_schema::auto_review::AutoReviewConfig> {
        crate::auto::AutoReviewHost::config(&self.0, mode)
    }
    async fn resolve(
        &self,
        config: &rb_schema::auto_review::AutoReviewConfig,
    ) -> anyhow::Result<crate::auto::ReviewModel> {
        self.1
            .ready
            .store(true, std::sync::atomic::Ordering::SeqCst);
        crate::auto::AutoReviewHost::resolve(&self.0, config).await
    }
}

#[tokio::test]
async fn auto_pending_guidance_before_or_during_review_retries_without_asking() {
    for before in [true, false] {
        let dir = rb_testing::TestDir::new();
        let mut streams = vec![
            [
                tool_call("first", "write", "{}"),
                tool_call("second", "write", "{}"),
                vec![stop(None)],
            ]
            .concat(),
        ];
        if !before {
            streams.push(vec![
                text(r#"{"decision":"deny","reason":"old intent"}"#),
                stop(None),
            ]);
        }
        streams.push(vec![text("reconsidered"), stop(None)]);
        let provider = ScriptedProvider::streams(streams);
        let steer = Arc::new(ReviewSteer {
            ready: std::sync::atomic::AtomicBool::new(before),
            deliveries: Default::default(),
            message: Mutex::new(Some(crate::inject::SteerMessage {
                message_id: "new-owner-guidance".into(),
                content: vec![ContentBlock::Text {
                    text: "stop editing".into(),
                }],
                owner_text: Some("stop editing".into()),
            })),
        });
        let mut setup = crate::test_support::turn_setup(
            provider.clone(),
            Arc::new(crate::test_support::regular_engine()),
            dir.to_path_buf(),
            "m",
        );
        setup.mode = "auto".into();
        setup.gate = Arc::new(ModeGate);
        let mode = Arc::new(Mutex::new("auto".into()));
        setup.tools = [Arc::new(SwitchTool {
            descriptor: descriptor("write"),
            mode: mode.clone(),
            next: "EXECUTED".into(),
        }) as Arc<dyn Tool>]
        .into_iter()
        .collect();
        let authority = crate::auto::AutoAuthority::root();
        setup.state.insert(authority.clone());
        setup
            .state
            .insert(crate::auto::AutoReviewHandle(Arc::new(SteeringReviewer(
                FixtureReviewer(provider.clone(), "auto".into(), Default::default()),
                steer.clone(),
            ))));
        let mut session = SessionRecord::new("scripted", "m", &dir.to_string_lossy());
        let message = TranscriptMessage::user_text("edit file.txt");
        session.owner_inputs.push(OwnerInput {
            message_id: message.id.clone(),
            text: "edit file.txt".into(),
        });
        session.messages.push(message);
        let store = SessionStore::new(dir.join("sessions"));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<rb_schema::event::TurnEvent>();
        let mut options = RunTurnOptions::default();
        options.inject.steer = Some(steer.clone());
        let budget = options.auto_budget.clone();
        let outcome = super::run_turn_with_options(
            &setup,
            &mut session,
            &store,
            tx.into(),
            TurnInput::Continue,
            options,
        )
        .await
        .unwrap();
        assert!(matches!(outcome, TurnOutcome::Completed { .. }));
        assert_eq!(*mode.lock().unwrap(), "auto", "no call executed");
        assert_eq!(
            budget.lock().unwrap().total,
            0,
            "changed guidance is not a model denial"
        );
        let results: Vec<_> = session
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|b| {
                if let ContentBlock::ToolResult {
                    is_error, output, ..
                } = b
                {
                    Some((*is_error, output))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(results.len(), 2);
        assert!(
            results
                .iter()
                .all(|(error, text)| *error && text.contains("No call in this batch ran"))
        );
        let requests = provider.requests();
        let last = serde_json::to_string(
            &requests
                .last()
                .unwrap()
                .messages
                .iter()
                .map(|m| &m.content)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert!(last.contains("stop editing"));
        if !before {
            let review = serde_json::to_string(
                &requests[1]
                    .messages
                    .iter()
                    .map(|m| &m.content)
                    .collect::<Vec<_>>(),
            )
            .unwrap();
            assert!(
                !review.contains("stop editing"),
                "undelivered guidance is not review authority"
            );
        }
        assert!(
            session
                .owner_inputs
                .iter()
                .any(|input| input.message_id == "new-owner-guidance")
        );
    }
}

#[tokio::test]
async fn three_review_denials_stop_the_turn() {
    let dir = rb_testing::TestDir::new();
    let mut streams = Vec::new();
    for n in 0..3 {
        streams.push(
            [
                tool_call(&format!("call{n}"), "write", "{}"),
                vec![stop(None)],
            ]
            .concat(),
        );
        streams.push(vec![
            text(r#"{"decision":"deny","reason":"unrelated"}"#),
            stop(None),
        ]);
    }
    let provider = ScriptedProvider::streams(streams);
    let mut setup = crate::test_support::turn_setup(
        provider.clone(),
        Arc::new(crate::test_support::regular_engine()),
        dir.to_path_buf(),
        "m",
    );
    setup.mode = "auto".into();
    enable_review(&mut setup);
    setup.gate = Arc::new(ModeGate);
    setup.tools = [Arc::new(SwitchTool {
        descriptor: descriptor("write"),
        mode: Arc::new(Mutex::new("auto".into())),
        next: "auto".into(),
    }) as Arc<dyn Tool>]
    .into_iter()
    .collect();
    let mut session = SessionRecord::new("scripted", "m", &dir.to_string_lossy());
    let message = TranscriptMessage::user_text("edit file.txt");
    session.owner_inputs.push(OwnerInput {
        message_id: message.id.clone(),
        text: "edit file.txt".into(),
    });
    session.messages.push(message);
    let store = SessionStore::new(dir.join("sessions"));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<rb_schema::event::TurnEvent>();
    let outcome = super::run_turn_with_options(
        &setup,
        &mut session,
        &store,
        tx.into(),
        TurnInput::Continue,
        RunTurnOptions::default(),
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, TurnOutcome::Completed { stop_reason: rb_providers::StopReason::Other(ref label) } if label == "auto_denial_limit")
    );
    assert_eq!(provider.calls(), 6);
}

struct PausedTool {
    descriptor: ToolDescriptor,
    started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

#[async_trait::async_trait]
impl Tool for PausedTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }
    async fn run(&self, _input: serde_json::Value, _ctx: &ToolContext) -> ToolOutput {
        self.started
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(())
            .unwrap();
        self.release.lock().await.take().unwrap().await.unwrap();
        ToolOutput::ok("finished")
    }
}

#[tokio::test]
async fn an_external_mode_change_waits_for_the_running_tool_then_checks_the_next_one() {
    let dir = rb_testing::TestDir::new();
    let mode = Arc::new(Mutex::new("dangerous".to_string()));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let provider = ScriptedProvider::streams(vec![
        [
            tool_call("first", "switch", "{}"),
            tool_call("second", "write", "{}"),
            vec![stop(None)],
        ]
        .concat(),
    ]);
    let mut setup = crate::test_support::turn_setup(
        provider,
        Arc::new(crate::test_support::regular_engine()),
        dir.to_path_buf(),
        "m",
    );
    setup.mode = "dangerous".into();
    setup.live_mode = Some(Arc::new({
        let mode = mode.clone();
        move || mode.lock().unwrap().clone()
    }));
    setup.gate = Arc::new(ModeGate);
    setup.tools = [
        Arc::new(PausedTool {
            descriptor: descriptor("switch"),
            started: Mutex::new(Some(started_tx)),
            release: tokio::sync::Mutex::new(Some(release_rx)),
        }) as Arc<dyn Tool>,
        Arc::new(SwitchTool {
            descriptor: descriptor("write"),
            mode: mode.clone(),
            next: "regular".into(),
        }) as Arc<dyn Tool>,
    ]
    .into_iter()
    .collect();
    let mut session = SessionRecord::new("scripted", "m", &dir.to_string_lossy());
    session.messages.push(TranscriptMessage::user_text("work"));
    let store = SessionStore::new(dir.join("sessions"));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<rb_schema::event::TurnEvent>();
    let turn = super::run_turn_with_options(
        &setup,
        &mut session,
        &store,
        tx.into(),
        TurnInput::Continue,
        RunTurnOptions::default(),
    );
    let change = async {
        started_rx.await.unwrap();
        *mode.lock().unwrap() = "regular".into();
        release_tx.send(()).unwrap();
    };
    let (outcome, ()) = tokio::join!(turn, change);
    assert!(
        matches!(outcome.unwrap(), TurnOutcome::AwaitingApproval { ref asks, .. } if asks.len() == 1)
    );
    let result = session
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id,
                is_error,
                ..
            } if tool_use_id == "first" => Some(*is_error),
            _ => None,
        });
    assert_eq!(result, Some(false), "the running call finished naturally");
}

#[tokio::test]
async fn custom_mode_denial_cap_bounds_a_parallel_batch() {
    let dir = rb_testing::TestDir::new();
    let provider = ScriptedProvider::streams(vec![
        [
            tool_call("first", "write", "{}"),
            tool_call("second", "write", "{}"),
            vec![stop(None)],
        ]
        .concat(),
        vec![
            text(r#"{"decision":"deny","reason":"not requested"}"#),
            stop(None),
        ],
    ]);
    let mut setup = crate::test_support::turn_setup(
        provider.clone(),
        Arc::new(crate::test_support::regular_engine()),
        dir.to_path_buf(),
        "m",
    );
    setup.mode = "custom".into();
    setup.gate = Arc::new(ModeGate);
    setup.state.insert(crate::auto::AutoAuthority::root());
    setup
        .state
        .insert(crate::auto::AutoReviewHandle(Arc::new(FixtureReviewer(
            provider.clone(),
            "custom".into(),
            rb_schema::auto_review::AutoReviewConfig {
                max_consecutive_denials: 1,
                ..Default::default()
            },
        ))));
    setup.tools = [Arc::new(SwitchTool {
        descriptor: descriptor("write"),
        mode: Arc::new(Mutex::new("custom".into())),
        next: "custom".into(),
    }) as Arc<dyn Tool>]
    .into_iter()
    .collect();
    let mut session = SessionRecord::new("scripted", "m", &dir.to_string_lossy());
    let message = TranscriptMessage::user_text("fix the parser");
    session.owner_inputs.push(OwnerInput {
        message_id: message.id.clone(),
        text: "fix the parser".into(),
    });
    session.messages.push(message);
    let store = SessionStore::new(dir.join("sessions"));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<rb_schema::event::TurnEvent>();
    let outcome = super::run_turn_with_options(
        &setup,
        &mut session,
        &store,
        tx.into(),
        TurnInput::Continue,
        RunTurnOptions::default(),
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, TurnOutcome::Completed { stop_reason: rb_providers::StopReason::Other(ref label) } if label == "auto_denial_limit")
    );
    assert_eq!(
        provider.calls(),
        3,
        "both calls of the batch were reviewed concurrently, then the denial cap stopped the turn"
    );
    assert!(crate::session::transcript::open_tool_calls(&session.messages).is_empty());
}

/// Holding an Auto verdict is not a human approval. Recheck its exact evidence
/// and the filesystem checkpoint after the other item receives approval.
#[tokio::test]
async fn held_review_rechecks_symlink_mode_authority_and_config() {
    use rb_tools::permissions::{
        PermissionEffect, PermissionEngine, PermissionMode, PermissionRegistry,
    };
    struct LiveReviewer(Arc<PermissionEngine>, crate::host::ProviderHandle);
    #[async_trait::async_trait]
    impl crate::auto::AutoReviewHost for LiveReviewer {
        fn config(&self, mode: &str) -> Option<rb_schema::auto_review::AutoReviewConfig> {
            self.0.auto_review_config(mode)
        }
        async fn resolve(
            &self,
            _: &rb_schema::auto_review::AutoReviewConfig,
        ) -> anyhow::Result<crate::auto::ReviewModel> {
            Ok(crate::auto::ReviewModel {
                provider: self.1.clone(),
                provider_name: "scripted".into(),
                model: "m".into(),
                pricing: Default::default(),
            })
        }
    }
    for mutation in ["none", "symlink", "mode", "authority", "config", "steer"] {
        let dir = rb_testing::TestDir::new();
        std::fs::write(dir.join("ordinary.txt"), "old\n").unwrap();
        std::fs::write(dir.join("AGENTS.md"), "old\n").unwrap();
        let auto_mode = PermissionMode {
            name: "auto".into(),
            label: "Auto".into(),
            description: None,
            default_effect: PermissionEffect::Ask,
            rule_ids: vec![],
            standing_allows: true,
            repo_programs: false,
            auto_review: Some(Default::default()),
            honor_tool_defaults: true,
            launch_only: false,
            inherit_env: false,
        };
        let mut registry = PermissionRegistry::default();
        registry.register_mode(auto_mode.clone());
        registry.register_mode(PermissionMode {
            name: "regular".into(),
            auto_review: None,
            honor_tool_defaults: true,
            launch_only: false,
            inherit_env: false,
            ..auto_mode.clone()
        });
        let registry = Arc::new(Mutex::new(registry));
        let engine = Arc::new(PermissionEngine::new(registry.clone()));
        let provider = ScriptedProvider::streams(vec![
            [
                tool_call(
                    "edit",
                    "edit_file",
                    r#"{"path":"ordinary.txt","old_string":"old","new_string":"new"}"#,
                ),
                tool_call(
                    "human",
                    "edit_file",
                    r#"{"path":"AGENTS.md","old_string":"old","new_string":"human"}"#,
                ),
                vec![stop(None)],
            ]
            .concat(),
            vec![
                text(r#"{"decision":"allow","reason":"requested"}"#),
                stop(None),
            ],
        ]);
        let mode = Arc::new(Mutex::new("auto".to_string()));
        // The queue's authority revision, as the engine reports it for a
        // top-level session: a steer admitted in the approval pause moves
        // it, and nothing else.
        let revision = Arc::new(Mutex::new(1u64));
        let mut setup = crate::test_support::turn_setup(
            provider.clone(),
            engine.clone(),
            dir.to_path_buf(),
            "m",
        );
        setup.mode = "auto".into();
        setup.live_mode = Some(Arc::new({
            let mode = mode.clone();
            move || mode.lock().unwrap().clone()
        }));
        setup.live_auth_revision = Some(Arc::new({
            let revision = revision.clone();
            move || *revision.lock().unwrap()
        }));
        setup.tools = [Arc::new(rb_tools::edit_file::EditFileTool::new()) as Arc<dyn Tool>]
            .into_iter()
            .collect();
        setup.state.insert(crate::auto::AutoAuthority::root());
        setup
            .state
            .insert(crate::auto::AutoReviewHandle(Arc::new(LiveReviewer(
                engine,
                provider.clone(),
            ))));
        let mut session = SessionRecord::new("scripted", "m", &dir.to_string_lossy());
        let message = TranscriptMessage::user_text("edit ordinary.txt and AGENTS.md");
        session.owner_inputs.push(OwnerInput {
            message_id: message.id.clone(),
            text: "edit ordinary.txt and AGENTS.md".into(),
        });
        session.messages.push(message);
        let store = SessionStore::new(dir.join("sessions"));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<rb_schema::event::TurnEvent>();
        let TurnOutcome::AwaitingApproval { asks, held } = super::run_turn_with_options(
            &setup,
            &mut session,
            &store,
            tx.clone().into(),
            TurnInput::Continue,
            RunTurnOptions::default(),
        )
        .await
        .unwrap() else {
            panic!("expected mixed pause: {mutation}")
        };
        assert_eq!(asks.len(), 1);
        assert_eq!(asks[0].pending.tool_use_id, "human");
        assert_eq!(held.len(), 1);
        assert_eq!(provider.calls(), 2, "protected item must not be reviewed");
        match mutation {
            "symlink" => {
                std::fs::remove_file(dir.join("ordinary.txt")).unwrap();
                std::os::unix::fs::symlink("AGENTS.md", dir.join("ordinary.txt")).unwrap();
            }
            "mode" => *mode.lock().unwrap() = "regular".into(),
            "authority" => {
                let message = TranscriptMessage::user_text("stop editing ordinary.txt");
                session.owner_inputs.push(OwnerInput {
                    message_id: message.id.clone(),
                    text: "stop editing ordinary.txt".into(),
                });
                session.messages.push(message);
            }
            "config" => {
                let mut changed = auto_mode.clone();
                changed.auto_review.as_mut().unwrap().policy = "changed policy".into();
                registry.lock().unwrap().register_mode(changed);
            }
            // The owner types a steer while the approval card waits: the
            // queue admits it, the revision moves, the mode does not.
            "steer" => *revision.lock().unwrap() += 1,
            _ => {}
        }
        let input = TurnInput::Approved {
            tool_use_ids: vec!["edit".into(), "human".into()],
            held_policy_key: Some(held[0].policy_key.clone()),
            held,
            settled: Default::default(),
            edited: Default::default(),
            end_turn: true,
        };
        super::run_turn_with_options(
            &setup,
            &mut session,
            &store,
            tx.into(),
            input,
            RunTurnOptions::default(),
        )
        .await
        .unwrap();
        let result = session
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .find_map(|b| match b {
                ContentBlock::ToolResult {
                    tool_use_id,
                    is_error,
                    ..
                } if tool_use_id == "edit" => Some(*is_error),
                _ => None,
            });
        assert_eq!(result, Some(mutation != "none"), "{mutation}");
        if mutation == "steer" {
            let refused = session
                .messages
                .iter()
                .flat_map(|m| m.content.iter())
                .find_map(|b| match b {
                    ContentBlock::ToolResult {
                        tool_use_id,
                        output,
                        ..
                    } if tool_use_id == "edit" => Some(output.clone()),
                    _ => None,
                });
            assert_eq!(
                refused.as_deref(),
                Some(crate::auto::STEERED_REVIEW),
                "a steer defers the call it reviewed, and says why"
            );
        }
        assert_eq!(
            std::fs::read_to_string(dir.join("AGENTS.md")).unwrap(),
            "human\n",
            "only the explicitly approved edit may touch instructions: {mutation}"
        );
        if mutation != "symlink" {
            assert_eq!(
                std::fs::read_to_string(dir.join("ordinary.txt")).unwrap(),
                if mutation == "none" { "new\n" } else { "old\n" },
                "{mutation}"
            );
        }
    }
}

/// The shared scaffolding of the reviewer-failure tests: a `custom` mode
/// that asks for every `write`, one tool call per provider round, and an
/// owner-admitted instruction so review has authority. Every pause is
/// approved and the same turn goes on, so the failure budget the circuit
/// breaker reads is shared by all rounds. Returns the session, the outcome
/// of each round (the last one never an approval pause) and every turn
/// event the run sent.
async fn run_reviewer_failures(
    provider: Arc<dyn rb_providers::Provider>,
    config: rb_schema::auto_review::AutoReviewConfig,
) -> (
    SessionRecord,
    Vec<TurnOutcome>,
    Vec<rb_schema::event::TurnEvent>,
) {
    let dir = rb_testing::TestDir::new();
    let mut setup = crate::test_support::turn_setup(
        provider.clone(),
        Arc::new(crate::test_support::regular_engine()),
        dir.to_path_buf(),
        "m",
    );
    setup.mode = "custom".into();
    setup.gate = Arc::new(ModeGate);
    setup.state.insert(crate::auto::AutoAuthority::root());
    setup
        .state
        .insert(crate::auto::AutoReviewHandle(Arc::new(FixtureReviewer(
            provider,
            "custom".into(),
            config,
        ))));
    setup.tools = [Arc::new(SwitchTool {
        descriptor: descriptor("write"),
        mode: Arc::new(Mutex::new("custom".into())),
        next: "custom".into(),
    }) as Arc<dyn Tool>]
    .into_iter()
    .collect();
    let mut session = SessionRecord::new("scripted", "m", &dir.to_string_lossy());
    let message = TranscriptMessage::user_text("fix the parser");
    session.owner_inputs.push(OwnerInput {
        message_id: message.id.clone(),
        text: "fix the parser".into(),
    });
    session.messages.push(message);
    let store = SessionStore::new(dir.join("sessions"));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<rb_schema::event::TurnEvent>();
    let options = RunTurnOptions::default();
    let mut outcomes = Vec::new();
    let mut input = TurnInput::Continue;
    // A scripted provider repeats its last script, so a script list whose
    // flow does not end keeps pausing forever. The cap turns that into a
    // loud failure instead of a session that grows without bound.
    const MAX_ROUNDS: usize = 12;
    for _ in 0..MAX_ROUNDS {
        let outcome = super::run_turn_with_options(
            &setup,
            &mut session,
            &store,
            tx.clone().into(),
            input,
            options.clone(),
        )
        .await
        .unwrap();
        let TurnOutcome::AwaitingApproval { asks, .. } = &outcome else {
            outcomes.push(outcome);
            let events = drain_events(&mut rx);
            return (session, outcomes, events);
        };
        input = TurnInput::Approved {
            tool_use_ids: asks
                .iter()
                .map(|ask| ask.pending.tool_use_id.clone())
                .collect(),
            held: Vec::new(),
            held_policy_key: None,
            settled: Default::default(),
            edited: Default::default(),
            end_turn: false,
        };
        outcomes.push(outcome);
    }
    panic!(
        "the scripted flow never finished: every one of {MAX_ROUNDS} rounds paused for approval"
    );
}

/// Every event the run sent, in order.
fn drain_events(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<rb_schema::event::TurnEvent>,
) -> Vec<rb_schema::event::TurnEvent> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

/// One timed-out review is this call's card; the next call is still reviewed.
#[tokio::test]
async fn one_review_timeout_leaves_the_next_call_reviewed() {
    let provider = ScriptedProvider::new(vec![
        // The model asks for `first`.
        Script::Stream(tool_call("first", "write", "{}")),
        // Its review hangs past the deadline.
        Script::Hang,
        // The model asks for `second`; its review answers.
        Script::Stream(tool_call("second", "write", "{}")),
        Script::Stream(vec![
            text(r#"{"decision":"allow","reason":"requested"}"#),
            stop(None),
        ]),
        Script::Stream(vec![stop(None)]),
    ]);
    let config = rb_schema::auto_review::AutoReviewConfig {
        timeout_ms: 150,
        ..Default::default()
    };
    let (session, outcomes, _events) = run_reviewer_failures(provider.clone(), config).await;
    assert_eq!(outcomes.len(), 2);
    assert!(matches!(
        &outcomes[0],
        TurnOutcome::AwaitingApproval { asks, .. }
            if asks.len() == 1
                && asks[0].pending.tool_use_id == "first"
                && asks[0].item.reason.contains("Auto review: unavailable")
    ));
    assert!(
        matches!(outcomes[1], TurnOutcome::Completed { .. }),
        "the next call must still be reviewed: {:?}",
        outcomes[1]
    );
    let second = session
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id,
                is_error,
                ..
            } if tool_use_id == "second" => Some(*is_error),
            _ => None,
        });
    assert_eq!(second, Some(false), "the second call ran after its review");
    assert_eq!(
        provider.calls(),
        5,
        "one timeout must not stop the next call's review"
    );
}

/// `max_provider_failures` provider failures in a row open the circuit: the
/// next call is not sent to the reviewer, it is the user's card.
#[tokio::test]
async fn three_review_failures_in_a_row_open_the_circuit() {
    let provider = ScriptedProvider::new(vec![
        Script::Stream(tool_call("a", "write", "{}")),
        Script::Hang,
        Script::Stream(tool_call("b", "write", "{}")),
        Script::Hang,
        Script::Stream(tool_call("c", "write", "{}")),
        Script::Hang,
        // The circuit is open now, so this call is the user's card without
        // a review. Approving it runs `d`, and the final round ends the
        // turn — a scripted provider repeats its last script, so the flow
        // must reach a stop.
        Script::Stream(tool_call("d", "write", "{}")),
        Script::Stream(vec![stop(None)]),
    ]);
    let config = rb_schema::auto_review::AutoReviewConfig {
        timeout_ms: 150,
        max_provider_failures: 3,
        ..Default::default()
    };
    let (_session, outcomes, _events) = run_reviewer_failures(provider.clone(), config).await;
    assert_eq!(outcomes.len(), 5);
    for outcome in &outcomes[..4] {
        assert!(matches!(outcome, TurnOutcome::AwaitingApproval { .. }));
    }
    let TurnOutcome::AwaitingApproval { asks, .. } = &outcomes[3] else {
        panic!("the fourth call is the user's card");
    };
    assert_eq!(asks.len(), 1);
    assert_eq!(asks[0].pending.tool_use_id, "d");
    assert!(
        asks[0].item.reason.contains("Auto review: skipped"),
        "{}",
        asks[0].item.reason
    );
    assert!(
        asks[0].item.reason.contains("not contacted"),
        "{}",
        asks[0].item.reason
    );
    // Four acting rounds, three hanging reviews (the fourth round sends
    // none, the circuit is open) and the round that ends the turn.
    assert_eq!(provider.calls(), 8);
}

/// Every call sent to the reviewer says so before its review runs, in the
/// model's call order, and only those calls: a call the open circuit kept
/// from the reviewer says nothing.
#[tokio::test]
async fn reviewed_calls_announce_themselves_and_the_circuit_opening() {
    use rb_schema::event::TurnEvent;
    let provider = ScriptedProvider::new(vec![
        // The model asks for `a`; its review hangs past the deadline.
        Script::Stream(tool_call("a", "write", "{}")),
        Script::Hang,
        // The circuit is open (one failure at a cap of one), so `b` goes to
        // the user without a review. Approving it runs, and the last round
        // ends the turn.
        Script::Stream(tool_call("b", "write", "{}")),
        Script::Stream(vec![stop(None)]),
    ]);
    let config = rb_schema::auto_review::AutoReviewConfig {
        timeout_ms: 150,
        max_provider_failures: 1,
        ..Default::default()
    };
    let (_session, outcomes, events) = run_reviewer_failures(provider, config).await;
    assert_eq!(
        outcomes.len(),
        3,
        "the timeout is a card, the skipped call a card, then the turn ends"
    );
    for outcome in &outcomes[..2] {
        assert!(matches!(outcome, TurnOutcome::AwaitingApproval { .. }));
    }
    let started: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            TurnEvent::ToolReviewStarted { tool_use_id } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        started,
        vec!["a"],
        "only the reviewed call announces itself"
    );
    let circuits: Vec<bool> = events
        .iter()
        .filter_map(|event| match event {
            TurnEvent::AutoReviewCircuit { open } => Some(*open),
            _ => None,
        })
        .collect();
    assert_eq!(circuits, vec![true], "the cap opens the circuit once");
    // The announcement precedes the circuit it is judged under.
    let announced_at = events
        .iter()
        .position(|event| matches!(event, TurnEvent::ToolReviewStarted { .. }))
        .unwrap();
    let circuit_at = events
        .iter()
        .position(|event| matches!(event, TurnEvent::AutoReviewCircuit { open: true }))
        .unwrap();
    assert!(announced_at < circuit_at);
}

/// A batch the reviewer allows whole announces each of its calls and never
/// touches the circuit.
#[tokio::test]
async fn an_allowed_batch_announces_each_call_once() {
    use rb_schema::event::TurnEvent;
    let provider = ScriptedProvider::streams(vec![
        [
            tool_call("first", "write", "{}"),
            tool_call("second", "write", "{}"),
            vec![stop(None)],
        ]
        .concat(),
        vec![
            text(r#"{"decision":"allow","reason":"requested"}"#),
            stop(None),
        ],
        vec![
            text(r#"{"decision":"allow","reason":"requested"}"#),
            stop(None),
        ],
        vec![stop(None)],
    ]);
    let (_session, outcomes, events) = run_reviewer_failures(provider, Default::default()).await;
    assert_eq!(outcomes.len(), 1);
    let started: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            TurnEvent::ToolReviewStarted { tool_use_id } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(started, vec!["first", "second"]);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, TurnEvent::AutoReviewCircuit { .. })),
        "a healthy batch leaves the circuit alone"
    );
}

/// A provider whose review answers only once a second review runs with it:
/// the calls of one batch are reviewed concurrently, never one after the
/// other.
struct BarrierProvider {
    barrier: Arc<tokio::sync::Barrier>,
    acting_rounds: std::sync::atomic::AtomicUsize,
}
#[async_trait::async_trait]
impl rb_providers::Provider for BarrierProvider {
    async fn send(
        &self,
        request: rb_providers::ProviderRequest,
    ) -> anyhow::Result<rb_providers::ProviderEventStream> {
        // Review requests carry no tools; the acting model's carry them.
        if request.tools.is_empty() {
            let barrier = self.barrier.clone();
            let verdict = async move {
                barrier.wait().await;
                anyhow::Ok(rb_providers::ProviderEvent::TextDelta {
                    text: r#"{"decision":"allow","reason":"in parallel"}"#.into(),
                })
            };
            Ok(Box::pin(futures_util::stream::once(verdict).chain(
                futures_util::stream::iter(vec![stop(None).map_err(anyhow::Error::from)]),
            )))
        } else if self
            .acting_rounds
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            == 0
        {
            Ok(Box::pin(futures_util::stream::iter(
                [
                    tool_call("left", "write", "{}"),
                    tool_call("right", "write", "{}"),
                ]
                .concat()
                .into_iter()
                .map(|item| item.map_err(anyhow::Error::from)),
            )))
        } else {
            Ok(Box::pin(futures_util::stream::iter(
                vec![stop(None)]
                    .into_iter()
                    .map(|item| item.map_err(anyhow::Error::from)),
            )))
        }
    }
}

#[tokio::test]
async fn both_calls_of_a_batch_are_reviewed_concurrently() {
    let dir = rb_testing::TestDir::new();
    let provider: crate::host::ProviderHandle = Arc::new(BarrierProvider {
        barrier: Arc::new(tokio::sync::Barrier::new(2)),
        acting_rounds: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut setup = crate::test_support::turn_setup(
        provider.clone(),
        Arc::new(crate::test_support::regular_engine()),
        dir.to_path_buf(),
        "m",
    );
    setup.mode = "custom".into();
    setup.gate = Arc::new(ModeGate);
    setup.state.insert(crate::auto::AutoAuthority::root());
    setup
        .state
        .insert(crate::auto::AutoReviewHandle(Arc::new(FixtureReviewer(
            provider,
            "custom".into(),
            rb_schema::auto_review::AutoReviewConfig {
                // A sequential second review would wait alone at the barrier
                // past this deadline; two reviews in flight pass it at once.
                timeout_ms: 3_000,
                ..Default::default()
            },
        ))));
    setup.tools = [Arc::new(SwitchTool {
        descriptor: descriptor("write"),
        mode: Arc::new(Mutex::new("custom".into())),
        next: "custom".into(),
    }) as Arc<dyn Tool>]
    .into_iter()
    .collect();
    let mut session = SessionRecord::new("scripted", "m", &dir.to_string_lossy());
    let message = TranscriptMessage::user_text("fix the parser");
    session.owner_inputs.push(OwnerInput {
        message_id: message.id.clone(),
        text: "fix the parser".into(),
    });
    session.messages.push(message);
    let store = SessionStore::new(dir.join("sessions"));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<rb_schema::event::TurnEvent>();
    let outcome = super::run_turn_with_options(
        &setup,
        &mut session,
        &store,
        tx.into(),
        TurnInput::Continue,
        RunTurnOptions::default(),
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "both reviews must be in flight at once, or the barrier times them out"
    );
    for id in ["left", "right"] {
        let result = session
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .find_map(|b| match b {
                ContentBlock::ToolResult {
                    tool_use_id,
                    is_error,
                    ..
                } if tool_use_id == id => Some(*is_error),
                _ => None,
            });
        assert_eq!(result, Some(false), "{id} ran after its review");
    }
}
