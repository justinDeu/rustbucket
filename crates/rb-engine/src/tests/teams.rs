//! Runtime teams created from templates, and their messages.

use super::*;
use crate::teams::TeamMemberStatus;
use rb_agent::agents::{FailurePolicy, TeamPolicy, TeamTemplateDefinition, TeamTemplateMember};
use rb_providers::{ProviderEvent, ProviderEventStream, ProviderRequest, StopReason};
use rb_schema::transcript::ContentBlock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc as StdArc, Mutex as StdMutex};
use tokio::sync::{Notify, Semaphore};

fn team_template(
    name: &str,
    members: &[(&str, &str)],
    concurrency: usize,
    failure: FailurePolicy,
) -> TeamTemplateDefinition {
    TeamTemplateDefinition {
        name: name.into(),
        label: name.into(),
        description: None,
        lead: None,
        members: members
            .iter()
            .map(|(name, agent)| TeamTemplateMember {
                name: Some((*name).into()),
                agent: (*agent).into(),
                count: 1,
            })
            .collect(),
        policy: TeamPolicy {
            concurrency,
            failure,
            shared_context: true,
        },
        pipeline: None,
    }
}

async fn team_engine(
    provider: ProviderHandle,
    template: TeamTemplateDefinition,
) -> (Arc<Engine>, String) {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    app.providers.set_default_provider(provider).await;
    let parent = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let parent_id = parent.id.clone();
    app.insert_session_for_test(parent).await;
    install_test_runtime(&app, &parent_id).await;
    for member in &template.members {
        register_test_agent(&app, &parent_id, &member.agent).await;
    }
    let runtime = app.get_runtime(&parent_id).await.expect("runtime");
    runtime
        .host
        .agents_registry()
        .lock()
        .unwrap()
        .register_team_template(template)
        .unwrap();
    app.sessions
        .insert_bus(parent_id.clone(), Arc::new(SessionBus::new(&parent_id)))
        .await;
    (app, parent_id)
}

fn provider_stream(text: &str) -> ProviderEventStream {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let _ = tx.send(Ok(ProviderEvent::MessageStart));
    let _ = tx.send(Ok(ProviderEvent::TextDelta { text: text.into() }));
    let _ = tx.send(Ok(ProviderEvent::MessageStop {
        stop_reason: StopReason::EndTurn,
        usage: None,
    }));
    Box::pin(rb_providers::ChannelStream::new(rx))
}

fn request_agent(request: &ProviderRequest) -> String {
    request
        .system
        .iter()
        .find_map(|block| {
            let rest = block.text.split("[agent ").nth(1)?;
            rest.split(']').next().map(str::to_owned)
        })
        .unwrap_or_else(|| "lead".into())
}

struct ActiveRequestGuard {
    active: StdArc<AtomicUsize>,
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
    }
}

struct ControlledProvider {
    started: StdArc<StdMutex<Vec<String>>>,
    active: StdArc<AtomicUsize>,
    max_active: StdArc<AtomicUsize>,
    entered: StdArc<Notify>,
    permits: StdArc<Semaphore>,
    fail: bool,
}

#[async_trait::async_trait]
impl Provider for ControlledProvider {
    async fn send(&self, request: ProviderRequest) -> Result<ProviderEventStream> {
        let agent = request_agent(&request);
        let should_fail = {
            let mut started = self.started.lock().unwrap();
            let should_fail = self.fail && started.is_empty();
            started.push(agent.clone());
            should_fail
        };
        if should_fail {
            while self.active.load(Ordering::SeqCst) == 0 {
                self.entered.notified().await;
            }
            return Err(anyhow!("controlled failure for {agent}"));
        }
        let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(now, Ordering::SeqCst);
        let _guard = ActiveRequestGuard {
            active: self.active.clone(),
        };
        self.entered.notify_one();
        let permit = self.permits.acquire().await.expect("test semaphore open");
        permit.forget();
        Ok(provider_stream("done"))
    }
}

struct Controls {
    started: StdArc<StdMutex<Vec<String>>>,
    active: StdArc<AtomicUsize>,
    max_active: StdArc<AtomicUsize>,
    entered: StdArc<Notify>,
    permits: StdArc<Semaphore>,
}

fn controlled_provider(fail: Option<&str>) -> (ProviderHandle, Controls) {
    let controls = Controls {
        started: Default::default(),
        active: Default::default(),
        max_active: Default::default(),
        entered: Default::default(),
        permits: StdArc::new(Semaphore::new(0)),
    };
    let provider = ControlledProvider {
        started: controls.started.clone(),
        active: controls.active.clone(),
        max_active: controls.max_active.clone(),
        entered: controls.entered.clone(),
        permits: controls.permits.clone(),
        fail: fail.is_some(),
    };
    (StdArc::new(provider), controls)
}

async fn wait_until(label: &str, predicate: impl Fn() -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !predicate() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {label}"));
}

/// `/team <template> <task>` end-to-end: register a team template,
/// register the agents it references, then create-from-template
/// with a task. Asserts each member spawned a child session and
/// produced a `TeamMemberAssigned` event, and that listing the
/// teams returns the new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn create_team_from_template_assigns_each_member() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    install_echo_provider(&app).await;

    // Parent session + bus + runtime so spawn lifecycle has
    // somewhere to land and template lookup has an engine.
    let parent = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let parent_id = parent.id.clone();
    app.insert_session_for_test(parent).await;
    install_test_runtime(&app, &parent_id).await;
    register_test_agent(&app, &parent_id, "explore-test").await;
    register_test_agent(&app, &parent_id, "executor-test").await;

    // Register a template with 2 members of different agents on the
    // parent session's runtime — that's the registry the public
    // `create_team_from_template` looks up against.
    {
        let runtime = app.get_runtime(&parent_id).await.expect("runtime");
        let reg = runtime.host.agents_registry();
        let mut locked = reg.lock().unwrap();
        locked
            .register_team_template(TeamTemplateDefinition {
                name: "smoke".to_string(),
                label: "smoke".to_string(),
                description: None,
                lead: None,
                members: vec![
                    TeamTemplateMember {
                        name: None,
                        agent: "explore-test".to_string(),
                        count: 1,
                    },
                    TeamTemplateMember {
                        name: None,
                        agent: "executor-test".to_string(),
                        count: 1,
                    },
                ],
                policy: TeamPolicy {
                    concurrency: 2,
                    failure: FailurePolicy::FailFast,
                    shared_context: true,
                },
                pipeline: None,
            })
            .unwrap();
    }

    app.sessions
        .insert_bus(parent_id.clone(), Arc::new(SessionBus::new(&parent_id)))
        .await;

    let runtime = app.get_runtime(&parent_id).await.expect("runtime");
    runtime.host.set_session_dirs(
        &parent_id,
        vec![
            crate::script::SessionDir {
                path: "/tmp".into(),
                writable: true,
            },
            crate::script::SessionDir {
                path: "/srv/shared".into(),
                writable: false,
            },
            crate::script::SessionDir {
                path: "/srv/writable".into(),
                writable: true,
            },
        ],
    );
    let parent_handle = app.get_session(&parent_id).await.expect("parent");
    let parent_guard = parent_handle.lock().await;
    let events = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        app.clone().create_team_from_template(
            parent_id.clone(),
            "smoke".into(),
            None,
            Some("ack".into()),
        ),
    )
    .await
    .expect("team assignment completed without waiting for the locked session record")
    .expect("create_team_from_template");
    drop(parent_guard);

    let mut team_id: Option<String> = None;
    let mut assigned_count = 0;
    let mut children = Vec::new();
    for ev in &events {
        match ev {
            ServerEvent::TeamCreated {
                team_id: tid,
                members,
                ..
            } => {
                team_id = Some(tid.clone());
                assert_eq!(members.len(), 2);
            }
            ServerEvent::TeamMemberAssigned {
                child_session_id, ..
            } => {
                assigned_count += 1;
                children.push(child_session_id.clone());
            }
            _ => {}
        }
    }
    let team_id = team_id.expect("TeamCreated event present");
    assert_eq!(
        assigned_count, 2,
        "expected one TeamMemberAssigned per member"
    );

    // Listing returns the new team.
    let listed = app.list_teams(Some(&parent_id)).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, team_id);
    assert_eq!(listed[0].member_count, 2);
    for child in children {
        let record = app.store.load(&child).await.expect("saved child");
        assert_eq!(record.working_dir.as_deref(), Some("/tmp"));
        assert_eq!(record.workspace_roots.len(), 2);
        assert_eq!(record.workspace_roots[0].path, "/srv/shared");
        assert_eq!(
            record.workspace_roots[0].access,
            rb_schema::session::RootAccess::Read
        );
        assert_eq!(record.workspace_roots[1].path, "/srv/writable");
        assert_eq!(
            record.workspace_roots[1].access,
            rb_schema::session::RootAccess::ReadWrite
        );
    }
}

fn created_team_id(events: &[ServerEvent]) -> String {
    events
        .iter()
        .find_map(|event| match event {
            ServerEvent::TeamCreated { team_id, .. } => Some(team_id.clone()),
            _ => None,
        })
        .expect("TeamCreated event")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn team_policy_concurrency_one_and_two_bound_actual_overlap() {
    for (cap, expected) in [(1, 1), (2, 2)] {
        let (provider, controls) = controlled_provider(None);
        let template = team_template(
            &format!("cap-{cap}"),
            &[("a", "agent-a"), ("b", "agent-b")],
            cap,
            FailurePolicy::Collect,
        );
        let (app, parent) = team_engine(provider, template).await;
        let task = tokio::spawn(app.clone().create_team_from_template(
            parent,
            format!("cap-{cap}"),
            None,
            Some("work".into()),
        ));
        // The provider updates active before max_active. Observe its last
        // write before asserting on either count. Both requests remain
        // parked until this test grants their permits.
        wait_until("expected active children", || {
            controls.max_active.load(Ordering::SeqCst) >= expected
        })
        .await;
        assert_eq!(controls.active.load(Ordering::SeqCst), expected);
        assert_eq!(controls.max_active.load(Ordering::SeqCst), expected);
        if cap == 1 {
            assert_eq!(
                controls.started.lock().unwrap().len(),
                1,
                "queued member must not start at cap one"
            );
        }
        controls.permits.add_permits(2);
        let events = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, ServerEvent::TeamMemberAssigned { .. }))
                .count(),
            2
        );
        assert_eq!(controls.max_active.load(Ordering::SeqCst), expected);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fail_fast_cancels_and_drains_live_member_without_starting_queued_member() {
    let (provider, controls) = controlled_provider(Some("agent-fail"));
    let template = team_template(
        "fail-fast",
        &[
            ("a-fail", "agent-fail"),
            ("b-live", "agent-live"),
            ("c-queued", "agent-queued"),
        ],
        2,
        FailurePolicy::FailFast,
    );
    let (app, parent) = team_engine(provider, template).await;
    let events = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        app.clone().create_team_from_template(
            parent,
            "fail-fast".into(),
            None,
            Some("work".into()),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        controls.active.load(Ordering::SeqCst),
        0,
        "live provider request was cancelled and drained"
    );
    let started = controls.started.lock().unwrap().clone();
    assert_eq!(
        started.len(),
        2,
        "fail-fast started queued member: {started:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, ServerEvent::Error { .. }))
            .count(),
        3
    );
    let team_id = created_team_id(&events);
    let store = app.team_runtime.teams.read().await;
    let team = store.get(&team_id).unwrap();
    assert_eq!(team.members["a-fail"].status, TeamMemberStatus::Failed);
    assert_eq!(team.members["b-live"].status, TeamMemberStatus::Failed);
    assert_eq!(team.members["c-queued"].status, TeamMemberStatus::Idle);
    assert!(
        app.spawns
            .runs_of(&team.session_id)
            .iter()
            .all(|run| run.outcome.is_some())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn collect_continues_with_queued_member_after_failure() {
    let (provider, controls) = controlled_provider(Some("agent-fail"));
    let template = team_template(
        "collect",
        &[
            ("a-fail", "agent-fail"),
            ("b-live", "agent-live"),
            ("c-queued", "agent-queued"),
        ],
        2,
        FailurePolicy::Collect,
    );
    let (app, parent) = team_engine(provider, template).await;
    let task = tokio::spawn(app.clone().create_team_from_template(
        parent,
        "collect".into(),
        None,
        Some("work".into()),
    ));
    wait_until("collect starts queued member", || {
        controls.max_active.load(Ordering::SeqCst) >= 2
    })
    .await;
    assert_eq!(controls.started.lock().unwrap().len(), 3);
    assert_eq!(controls.active.load(Ordering::SeqCst), 2);
    controls.permits.add_permits(2);
    let events = tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, ServerEvent::TeamMemberAssigned { .. }))
            .count(),
        2
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, ServerEvent::Error { .. }))
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_team_creation_leaves_no_live_or_phantom_running_members() {
    let (provider, controls) = controlled_provider(None);
    let template = team_template(
        "cancel",
        &[("a", "agent-a"), ("b", "agent-b"), ("c", "agent-c")],
        2,
        FailurePolicy::Collect,
    );
    let (app, parent) = team_engine(provider, template).await;
    let task = tokio::spawn(app.clone().create_team_from_template(
        parent.clone(),
        "cancel".into(),
        None,
        Some("work".into()),
    ));
    wait_until("two live children", || {
        controls.active.load(Ordering::SeqCst) == 2
    })
    .await;
    task.abort();
    let _ = task.await;
    // Aborting the creation drops the assignment futures. Each one's guard
    // settles its member from a task of its own, so the members leave
    // Running after the children drain, not with them.
    wait_until("cancelled children drain and members settle", || {
        controls.active.load(Ordering::SeqCst) == 0
            && app
                .spawns
                .runs_of(&parent)
                .iter()
                .all(|run| run.outcome.is_some())
            && app.team_runtime.teams.try_read().is_ok_and(|teams| {
                teams.list_for_session(&parent).iter().all(|team| {
                    team.members.values().all(|member| {
                        member.status != TeamMemberStatus::Running
                            && member.status != TeamMemberStatus::Assigned
                    })
                })
            })
    })
    .await;
    let teams = app
        .team_runtime
        .teams
        .read()
        .await
        .list_for_session(&parent);
    assert_eq!(teams.len(), 1);
    assert!(
        teams[0]
            .members
            .values()
            .all(|member| member.status != TeamMemberStatus::Running
                && member.status != TeamMemberStatus::Assigned)
    );
    assert_eq!(
        controls.started.lock().unwrap().len(),
        2,
        "queued member started after caller cancellation"
    );
}
struct PausedMessageProvider {
    requests: StdArc<StdMutex<Vec<ProviderRequest>>>,
    entered: StdArc<Notify>,
    release: StdArc<Semaphore>,
}

#[async_trait::async_trait]
impl Provider for PausedMessageProvider {
    async fn send(&self, request: ProviderRequest) -> Result<ProviderEventStream> {
        let first = {
            let mut requests = self.requests.lock().unwrap();
            let first = requests.is_empty();
            requests.push(request);
            first
        };
        if first {
            self.entered.notify_one();
            let permit = self.release.acquire().await.expect("test semaphore open");
            permit.forget();
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let _ = tx.send(Ok(ProviderEvent::MessageStart));
            for event in crate::testing::tool_calls(&[(
                "continue",
                "not_a_real_tool",
                serde_json::json!({}),
            )]) {
                let _ = tx.send(Ok(event));
            }
            return Ok(Box::pin(rb_providers::ChannelStream::new(rx)));
        }
        Ok(provider_stream("done"))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_team_message_reaches_next_child_request_without_owner_elevation() {
    use rb_ipc::{TeamMessageKindSpec, TeamMessageRecipient};

    let requests = StdArc::new(StdMutex::new(Vec::new()));
    let entered = StdArc::new(Notify::new());
    let release = StdArc::new(Semaphore::new(0));
    let provider: ProviderHandle = StdArc::new(PausedMessageProvider {
        requests: requests.clone(),
        entered: entered.clone(),
        release: release.clone(),
    });
    let template = team_template(
        "message-live",
        &[("worker", "agent-worker")],
        1,
        FailurePolicy::Collect,
    );
    let (app, parent) = team_engine(provider, template).await;
    let assignment = tokio::spawn(app.clone().create_team_from_template(
        parent.clone(),
        "message-live".into(),
        None,
        Some("wait for guidance".into()),
    ));
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .expect("child entered its first provider request");
    let team_id = app
        .team_runtime
        .teams
        .read()
        .await
        .list_for_session(&parent)[0]
        .id
        .clone();
    let events = app
        .send_team_message(
            team_id.clone(),
            TeamMessageRecipient::Member {
                name: "worker".into(),
            },
            TeamMessageKindSpec::Finding,
            "inspect the parser boundary".into(),
        )
        .await
        .expect("team message");
    assert!(events.iter().any(|event| matches!(event, ServerEvent::Info { message } if message.contains("receipt") && message.contains("Queued"))));
    let log = app
        .team_runtime
        .mailboxes
        .read()
        .await
        .log_for(&team_id)
        .unwrap()
        .to_vec();
    assert_eq!(log.len(), 1);
    assert_eq!(
        app.team_runtime
            .mailboxes
            .read()
            .await
            .unread_for(&team_id, "worker"),
        vec![log[0].id.clone()]
    );
    release.add_permits(1);
    tokio::time::timeout(std::time::Duration::from_secs(5), assignment)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    {
        let requests = requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            2,
            "steer must cause a next actual provider request"
        );
        let reminders = requests[1]
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .filter(|block| {
                matches!(block,
        ContentBlock::Reminder { kind, text, .. }
        if kind == "agent_message" && text.contains("inspect the parser boundary"))
            })
            .count();
        assert_eq!(reminders, 1, "receipt dedupe must deliver the message once");
        assert!(
            requests[1]
                .messages
                .iter()
                .flat_map(|message| &message.content)
                .any(|block| matches!(block,
        ContentBlock::Reminder { source, .. } if source == &format!("agent:{parent}")))
        );
    }
    assert!(
        app.get_session(&parent)
            .await
            .unwrap()
            .lock()
            .await
            .owner_inputs
            .is_empty(),
        "team message must not become owner input"
    );
}

/// A `TeamRecipient::Lead` message on a team that has no active lead
/// must be told instead of the message vanishing silently — assert the
/// returned events carry a `ServerEvent::Info` notice alongside the
/// recorded `TeamMessageAdded`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn team_message_to_absent_lead_surfaces_info_notice() {
    use rb_ipc::{TeamMessageKindSpec, TeamMessageRecipient};

    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    install_echo_provider(&app).await;

    let parent = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let parent_id = parent.id.clone();
    app.insert_session_for_test(parent).await;
    install_test_runtime(&app, &parent_id).await;
    register_test_agent(&app, &parent_id, "explore-test").await;

    {
        let runtime = app.get_runtime(&parent_id).await.expect("runtime");
        let reg = runtime.host.agents_registry();
        let mut locked = reg.lock().unwrap();
        locked
            .register_team_template(TeamTemplateDefinition {
                name: "noleadteam".to_string(),
                label: "noleadteam".to_string(),
                description: None,
                lead: None,
                members: vec![TeamTemplateMember {
                    name: None,
                    agent: "explore-test".to_string(),
                    count: 1,
                }],
                policy: TeamPolicy {
                    concurrency: 1,
                    failure: FailurePolicy::FailFast,
                    shared_context: true,
                },
                pipeline: None,
            })
            .unwrap();
    }

    app.sessions
        .insert_bus(parent_id.clone(), Arc::new(SessionBus::new(&parent_id)))
        .await;

    let events = app
        .clone()
        .create_team_from_template(parent_id.clone(), "noleadteam".into(), None, None)
        .await
        .expect("create_team_from_template");
    let team_id = events
        .iter()
        .find_map(|ev| match ev {
            ServerEvent::TeamCreated { team_id, .. } => Some(team_id.clone()),
            _ => None,
        })
        .expect("TeamCreated event present");

    // The team has no lead, so a Lead-targeted message reaches nobody.
    let out = app
        .send_team_message(
            team_id,
            TeamMessageRecipient::Lead,
            TeamMessageKindSpec::Status,
            "ping".into(),
        )
        .await
        .expect("send_team_message");

    assert!(
        out.iter()
            .any(|e| matches!(e, ServerEvent::TeamMessageAdded { .. })),
        "message should still be recorded"
    );
    let notice = out
        .iter()
        .find_map(|e| match e {
            ServerEvent::Info { message } => Some(message.clone()),
            _ => None,
        })
        .expect("expected an Info notice for the undelivered lead message");
    assert!(
        notice.contains("no active lead"),
        "notice should explain the lead is absent, got: {notice}"
    );
}
