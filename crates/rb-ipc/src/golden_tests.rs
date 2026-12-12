//! Golden files for the wire: one literal JSON file per `ClientRequest`,
//! `ServerEvent` and `Event` variant in `tests/golden/`, and the protocol 2
//! messages. Each literal is parsed into its type, written back and compared
//! as JSON, so a change to a serde attribute, a field name or a default shows
//! up as a failure here before it reaches a client. The content block and
//! session goldens are `rb-schema`'s.
//!
//! Golden files alone catch changes to existing variants only. The three
//! `match` functions have no wildcard arm, so a variant added later does not
//! compile until it is named here, and the variant lists read back from serde
//! fail the test until its file exists.

use crate::stream::{Event, EventMapper, Mapped, Resolver, SessionEvent, StreamHeader};
use crate::{ClientMessage, ClientRequest, ImageInput, ServerEvent, ServerMessage};
use rb_schema::event::TurnEvent;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::path::PathBuf;

fn golden_path(dir: &str, name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(dir)
        .join(format!("{name}.json"))
}

fn read_golden(dir: &str, name: &str) -> String {
    let path = golden_path(dir, name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("golden file {}: {e}", path.display()))
}

/// File names, without the extension, in a golden directory. Sorted.
fn golden_names(dir: &str) -> Vec<String> {
    let path = golden_path(dir, "x");
    let mut names: Vec<String> = std::fs::read_dir(path.parent().unwrap())
        .unwrap_or_else(|e| panic!("golden directory {dir}: {e}"))
        .map(|entry| entry.unwrap().path())
        .map(|path| {
            assert_eq!(
                path.extension().and_then(|e| e.to_str()),
                Some("json"),
                "{} is not a .json file",
                path.display()
            );
            path.file_stem().unwrap().to_string_lossy().to_string()
        })
        .collect();
    names.sort();
    names
}

/// The serde tag of every variant of `T`, read from the error serde gives
/// for a tag it does not know. `probe` is an input with such a tag.
fn variant_tags<T: DeserializeOwned>(probe: Value) -> Vec<String> {
    let Err(error) = serde_json::from_value::<T>(probe) else {
        panic!("the probe tag was accepted");
    };
    let message = error.to_string();
    let mut tags: Vec<String> = message
        .split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect();
    // The first quoted word is the probe itself.
    tags.remove(0);
    assert!(!tags.is_empty(), "no variants in: {message}");
    tags.sort();
    tags
}

fn request_file(request: &ClientRequest) -> &'static str {
    match request {
        ClientRequest::DevelopmentSubmit { .. } => "DevelopmentSubmit",
        ClientRequest::DevelopmentStatus { .. } => "DevelopmentStatus",
        ClientRequest::DevelopmentCancel { .. } => "DevelopmentCancel",
        ClientRequest::WatchChild { .. } => "WatchChild",
        ClientRequest::UnwatchChild { .. } => "UnwatchChild",
        ClientRequest::OpenSession { .. } => "OpenSession",
        ClientRequest::LoadTranscript { .. } => "LoadTranscript",
        ClientRequest::CloseSession { .. } => "CloseSession",
        ClientRequest::ListSessions { .. } => "ListSessions",
        ClientRequest::RenameSession { .. } => "RenameSession",
        ClientRequest::DeleteSession { .. } => "DeleteSession",
        ClientRequest::ExportSession { .. } => "ExportSession",
        ClientRequest::SendMessage { .. } => "SendMessage",
        ClientRequest::ListProviderUsage { .. } => "ListProviderUsage",
        ClientRequest::ListProviders => "ListProviders",
        ClientRequest::SetProvider { .. } => "SetProvider",
        ClientRequest::VerifyProviders => "VerifyProviders",
        ClientRequest::ProviderLogin { .. } => "ProviderLogin",
        ClientRequest::RegisterProvider { .. } => "RegisterProvider",
        ClientRequest::ListModels { .. } => "ListModels",
        ClientRequest::SetModel { .. } => "SetModel",
        ClientRequest::SetReasoningEffort { .. } => "SetReasoningEffort",
        ClientRequest::BatchApprovalResponse { .. } => "BatchApprovalResponse",
        ClientRequest::AddDir { .. } => "AddDir",
        ClientRequest::ListDirs { .. } => "ListDirs",
        ClientRequest::CancelTurn { .. } => "CancelTurn",
        ClientRequest::ListPermissionModes { .. } => "ListPermissionModes",
        ClientRequest::SetPermissionMode { .. } => "SetPermissionMode",
        ClientRequest::ReloadPermissions { .. } => "ReloadPermissions",
        ClientRequest::GetSettings { .. } => "GetSettings",
        ClientRequest::SetSettings { .. } => "SetSettings",
        ClientRequest::TrustProject { .. } => "TrustProject",
        ClientRequest::SetRunOptions { .. } => "SetRunOptions",
        ClientRequest::SetSelfDev { .. } => "SetSelfDev",
        ClientRequest::ListAgents { .. } => "ListAgents",
        ClientRequest::GetPrompt { .. } => "GetPrompt",
        ClientRequest::ListPipelines { .. } => "ListPipelines",
        ClientRequest::ListRuns { .. } => "ListRuns",
        ClientRequest::CancelAgent { .. } => "CancelAgent",
        ClientRequest::CancelMonitor { .. } => "CancelMonitor",
        ClientRequest::CancelSwap { .. } => "CancelSwap",
        ClientRequest::AttachSession { .. } => "AttachSession",
        ClientRequest::Subscribe { .. } => "Subscribe",
        ClientRequest::DetachSession { .. } => "DetachSession",
        ClientRequest::ListLive { .. } => "ListLive",
        ClientRequest::ListClients { .. } => "ListClients",
        ClientRequest::DetachClient { .. } => "DetachClient",
        ClientRequest::ResolveSession { .. } => "ResolveSession",
        ClientRequest::GetSessionStatus { .. } => "GetSessionStatus",
        ClientRequest::RefreshGitStatus { .. } => "RefreshGitStatus",
        ClientRequest::Returning => "Returning",
        ClientRequest::CostReport { .. } => "CostReport",
        ClientRequest::ListTeams { .. } => "ListTeams",
        ClientRequest::CreateTeamFromTemplate { .. } => "CreateTeamFromTemplate",
        ClientRequest::AddTeamMember { .. } => "AddTeamMember",
        ClientRequest::DropTeamMember { .. } => "DropTeamMember",
        ClientRequest::AssignTeamMember { .. } => "AssignTeamMember",
        ClientRequest::SendTeamMessage { .. } => "SendTeamMessage",
        ClientRequest::ListJobs { .. } => "ListJobs",
        ClientRequest::KillJob { .. } => "KillJob",
        ClientRequest::GetVersion => "GetVersion",
        ClientRequest::RefineDictation { .. } => "RefineDictation",
        ClientRequest::Shutdown => "Shutdown",
        ClientRequest::ListTurns { .. } => "ListTurns",
        ClientRequest::RewindSession { .. } => "RewindSession",
        ClientRequest::RedoRestore { .. } => "RedoRestore",
        ClientRequest::ApplyChildChanges { .. } => "ApplyChildChanges",
        ClientRequest::ListChildChanges { .. } => "ListChildChanges",
        ClientRequest::ForkSession { .. } => "ForkSession",
        ClientRequest::McpStatus { .. } => "McpStatus",
        ClientRequest::McpServerAction { .. } => "McpServerAction",
        ClientRequest::ListMcpResources { .. } => "ListMcpResources",
        ClientRequest::McpAuthCallback { .. } => "McpAuthCallback",
        ClientRequest::Inject { .. } => "Inject",
        ClientRequest::ListPlugins { .. } => "ListPlugins",
        ClientRequest::ListServedTools { .. } => "ListServedTools",
        ClientRequest::CallServedTool { .. } => "CallServedTool",
        ClientRequest::CancelServedTool { .. } => "CancelServedTool",
        ClientRequest::WatchServedTools { .. } => "WatchServedTools",
        ClientRequest::CloseSessionOnDisconnect { .. } => "CloseSessionOnDisconnect",
        ClientRequest::ChildSteer { .. } => "ChildSteer",
        ClientRequest::ResumeChild { .. } => "ResumeChild",
        ClientRequest::SubmitInput { .. } => "SubmitInput",
        ClientRequest::ListQueue { .. } => "ListQueue",
        ClientRequest::EditQueued { .. } => "EditQueued",
        ClientRequest::RemoveQueued { .. } => "RemoveQueued",
        ClientRequest::RunQueue { .. } => "RunQueue",
        ClientRequest::InterruptForQueue { .. } => "InterruptForQueue",
        ClientRequest::Answer { .. } => "Answer",
        ClientRequest::ListCommands { .. } => "ListCommands",
        ClientRequest::RunCommand { .. } => "RunCommand",
        ClientRequest::PluginRequest { .. } => "PluginRequest",
        ClientRequest::ReloadDaemonScripts => "ReloadDaemonScripts",
    }
}

fn event_file(event: &ServerEvent) -> &'static str {
    match event {
        ServerEvent::DevelopmentStatus { .. } => "DevelopmentStatus",
        ServerEvent::ChildObservation { .. } => "ChildObservation",
        ServerEvent::ChildObservationRejected { .. } => "ChildObservationRejected",
        ServerEvent::SessionOpened { .. } => "SessionOpened",
        ServerEvent::TranscriptPage { .. } => "TranscriptPage",
        ServerEvent::SessionClosed { .. } => "SessionClosed",
        ServerEvent::SessionList { .. } => "SessionList",
        ServerEvent::SessionRenamed { .. } => "SessionRenamed",
        ServerEvent::SessionDeleted { .. } => "SessionDeleted",
        ServerEvent::SessionExported { .. } => "SessionExported",
        ServerEvent::MessageAdded { .. } => "MessageAdded",
        ServerEvent::AssistantMessageStart => "AssistantMessageStart",
        ServerEvent::AssistantTextDelta { .. } => "AssistantTextDelta",
        ServerEvent::AssistantThinkingDelta { .. } => "AssistantThinkingDelta",
        ServerEvent::AssistantToolUseStart { .. } => "AssistantToolUseStart",
        ServerEvent::AssistantToolUseDelta { .. } => "AssistantToolUseDelta",
        ServerEvent::AssistantToolUseStop { .. } => "AssistantToolUseStop",
        ServerEvent::AssistantMessageFinished { .. } => "AssistantMessageFinished",
        ServerEvent::UsageUpdated { .. } => "UsageUpdated",
        ServerEvent::CostReport { .. } => "CostReport",
        ServerEvent::SubscriptionUsageUpdated { .. } => "SubscriptionUsageUpdated",
        ServerEvent::CompactionStarted { .. } => "CompactionStarted",
        ServerEvent::CompactionFinished { .. } => "CompactionFinished",
        ServerEvent::CompactionFailed { .. } => "CompactionFailed",
        ServerEvent::ProviderUsageList { .. } => "ProviderUsageList",
        ServerEvent::ProviderUsageInvalidated { .. } => "ProviderUsageInvalidated",
        ServerEvent::ProviderUsageFailed { .. } => "ProviderUsageFailed",
        ServerEvent::ProviderList { .. } => "ProviderList",
        ServerEvent::ProviderChanged { .. } => "ProviderChanged",
        ServerEvent::ProviderLoginUrl { .. } => "ProviderLoginUrl",
        ServerEvent::ProviderLoginResult { .. } => "ProviderLoginResult",
        ServerEvent::ProviderVerificationDone => "ProviderVerificationDone",
        ServerEvent::ModelList { .. } => "ModelList",
        ServerEvent::ModelChanged { .. } => "ModelChanged",
        ServerEvent::ReasoningEffortChanged { .. } => "ReasoningEffortChanged",
        ServerEvent::PermissionModeList { .. } => "PermissionModeList",
        ServerEvent::PermissionModeChanged { .. } => "PermissionModeChanged",
        ServerEvent::ModeUnavailable { .. } => "ModeUnavailable",
        ServerEvent::Settings { .. } => "Settings",
        ServerEvent::PermissionsReloaded { .. } => "PermissionsReloaded",
        ServerEvent::RunOptionsSet { .. } => "RunOptionsSet",
        ServerEvent::WorkspaceRoots { .. } => "WorkspaceRoots",
        ServerEvent::AgentList { .. } => "AgentList",
        ServerEvent::PromptReport { .. } => "PromptReport",
        ServerEvent::PipelineList { .. } => "PipelineList",
        ServerEvent::RunList { .. } => "RunList",
        ServerEvent::ToolExecuted { .. } => "ToolExecuted",
        ServerEvent::ToolError { .. } => "ToolError",
        ServerEvent::ToolDenied { .. } => "ToolDenied",
        ServerEvent::ToolReviewStarted { .. } => "ToolReviewStarted",
        ServerEvent::AutoReviewCircuit { .. } => "AutoReviewCircuit",
        ServerEvent::AutoReviewNotice { .. } => "AutoReviewNotice",
        ServerEvent::ProviderRetry { .. } => "ProviderRetry",
        ServerEvent::ToolOutputDelta { .. } => "ToolOutputDelta",
        ServerEvent::JobUpdated { .. } => "JobUpdated",
        ServerEvent::JobList { .. } => "JobList",
        ServerEvent::BatchApprovalRequested { .. } => "BatchApprovalRequested",
        ServerEvent::BatchApprovalResolved { .. } => "BatchApprovalResolved",
        ServerEvent::TurnCancelled { .. } => "TurnCancelled",
        ServerEvent::TurnLimitReached { .. } => "TurnLimitReached",
        ServerEvent::TeamList { .. } => "TeamList",
        ServerEvent::TeamCreated { .. } => "TeamCreated",
        ServerEvent::TeamMemberAdded { .. } => "TeamMemberAdded",
        ServerEvent::TeamMemberDropped { .. } => "TeamMemberDropped",
        ServerEvent::TeamMemberAssigned { .. } => "TeamMemberAssigned",
        ServerEvent::TeamMessageAdded { .. } => "TeamMessageAdded",
        ServerEvent::ChildSpawned { .. } => "ChildSpawned",
        ServerEvent::ChildFinished { .. } => "ChildFinished",
        ServerEvent::AttachAccepted { .. } => "AttachAccepted",
        ServerEvent::AttachRejected { .. } => "AttachRejected",
        ServerEvent::Subscribed { .. } => "Subscribed",
        ServerEvent::SessionStatus { .. } => "SessionStatus",
        ServerEvent::DetachAcknowledged { .. } => "DetachAcknowledged",
        ServerEvent::LiveSessions { .. } => "LiveSessions",
        ServerEvent::ClientList { .. } => "ClientList",
        ServerEvent::SessionResolved { .. } => "SessionResolved",
        ServerEvent::ClientAttached { .. } => "ClientAttached",
        ServerEvent::ClientDetached { .. } => "ClientDetached",
        ServerEvent::ClientFocused { .. } => "ClientFocused",
        ServerEvent::Detached { .. } => "Detached",
        ServerEvent::InputOwnerChanged { .. } => "InputOwnerChanged",
        ServerEvent::SessionLive { .. } => "SessionLive",
        ServerEvent::SessionEnded { .. } => "SessionEnded",
        ServerEvent::TurnReady { .. } => "TurnReady",
        ServerEvent::VersionInfo { .. } => "VersionInfo",
        ServerEvent::Info { .. } => "Info",
        ServerEvent::Error { .. } => "Error",
        ServerEvent::DictationRefined { .. } => "DictationRefined",
        ServerEvent::TurnList { .. } => "TurnList",
        ServerEvent::SessionRewound { .. } => "SessionRewound",
        ServerEvent::SessionForked { .. } => "SessionForked",
        ServerEvent::HistoryRefused { .. } => "HistoryRefused",
        ServerEvent::ChildChangesApplied { .. } => "ChildChangesApplied",
        ServerEvent::ChildChangesListed { .. } => "ChildChangesListed",
        ServerEvent::PlanHandoff { .. } => "PlanHandoff",
        ServerEvent::McpServers { .. } => "McpServers",
        ServerEvent::McpServerStatus { .. } => "McpServerStatus",
        ServerEvent::McpResources { .. } => "McpResources",
        ServerEvent::McpAuthUrl { .. } => "McpAuthUrl",
        ServerEvent::MessageInjected { .. } => "MessageInjected",
        ServerEvent::HookPatched { .. } => "HookPatched",
        ServerEvent::StatusChanged { .. } => "StatusChanged",
        ServerEvent::PluginList { .. } => "PluginList",
        ServerEvent::ServedTools { .. } => "ServedTools",
        ServerEvent::ServedToolsChanged { .. } => "ServedToolsChanged",
        ServerEvent::ServedToolResult { .. } => "ServedToolResult",
        ServerEvent::ServedToolProgress { .. } => "ServedToolProgress",
        ServerEvent::ChildSteerReceipt { .. } => "ChildSteerReceipt",
        ServerEvent::InputAdmitted { .. } => "InputAdmitted",
        ServerEvent::DaemonSwap { .. } => "DaemonSwap",
        ServerEvent::Update { .. } => "Update",
        ServerEvent::Restarting { .. } => "Restarting",
        ServerEvent::InputRejected { .. } => "InputRejected",
        ServerEvent::InputAdmissionUncertain { .. } => "InputAdmissionUncertain",
        ServerEvent::InputQueue { .. } => "InputQueue",
        ServerEvent::InputDelivered { .. } => "InputDelivered",
        ServerEvent::InputRemoved { .. } => "InputRemoved",
        ServerEvent::Question { .. } => "Question",
        ServerEvent::QuestionClosed { .. } => "QuestionClosed",
        ServerEvent::CommandList { .. } => "CommandList",
        ServerEvent::CommandReply { .. } => "CommandReply",
        ServerEvent::CommandDone { .. } => "CommandDone",
        ServerEvent::Plugin { .. } => "Plugin",
        ServerEvent::PluginReply { .. } => "PluginReply",
        ServerEvent::DaemonScriptsReloaded { .. } => "DaemonScriptsReloaded",
        ServerEvent::PluginNotice { .. } => "PluginNotice",
    }
}

fn stream_file(event: &Event) -> &'static str {
    match event {
        Event::UserMessage { .. } => "user_message",
        Event::SystemMessage { .. } => "system_message",
        Event::AssistantStart => "assistant_start",
        Event::TextDelta { .. } => "text_delta",
        Event::ThinkingDelta { .. } => "thinking_delta",
        Event::ToolUseStart { .. } => "tool_use_start",
        Event::ToolUseDelta { .. } => "tool_use_delta",
        Event::ToolUseStop { .. } => "tool_use_stop",
        Event::AssistantMessage { .. } => "assistant_message",
        Event::ToolResult { .. } => "tool_result",
        Event::ToolProgress { .. } => "tool_progress",
        Event::ApprovalRequested { .. } => "approval_requested",
        Event::ApprovalResolved { .. } => "approval_resolved",
        Event::Subagent { .. } => "subagent",
        Event::Usage { .. } => "usage",
        Event::RateLimit { .. } => "rate_limit",
        Event::Compaction { .. } => "compaction",
        Event::State { .. } => "state",
        Event::Notice { .. } => "notice",
        Event::Retry { .. } => "retry",
        Event::Error { .. } => "error",
        Event::Result(_) => "result",
        Event::Rewound { .. } => "rewound",
        Event::NoteMessage { .. } => "note_message",
        Event::MessageInjected { .. } => "message_injected",
        Event::HookPatched { .. } => "hook_patched",
        Event::Status { .. } => "status",
        Event::Init(_) => "init",
    }
}

/// Every variant of `T` has a file in `dir`, the file parses as that
/// variant, writes back to the same JSON, and no file is left over.
fn check_enum<T: Serialize + DeserializeOwned>(
    dir: &str,
    probe: Value,
    file_of: fn(&T) -> &'static str,
) {
    let tags = variant_tags::<T>(probe);
    for tag in &tags {
        let text = read_golden(dir, tag);
        let literal: Value = serde_json::from_str(&text).unwrap();
        let parsed: T = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("{dir}/{tag}.json does not parse: {e}"));
        assert_eq!(
            file_of(&parsed),
            tag,
            "{dir}/{tag}.json parses as another variant"
        );
        let written = serde_json::to_value(&parsed).unwrap();
        assert_eq!(written, literal, "{dir}/{tag}.json changed on a round trip");
    }
    assert_eq!(
        golden_names(dir),
        tags,
        "files in {dir} and variants differ"
    );
}

#[test]
fn every_client_request_variant_has_a_golden_file() {
    check_enum::<ClientRequest>("client_request", json!({ "__probe__": null }), request_file);
}

#[test]
fn every_server_event_variant_has_a_golden_file() {
    check_enum::<ServerEvent>("server_event", json!({ "__probe__": null }), event_file);
}

/// A send request that uploads images, one that sends a stored picture back
/// by reference, and a turn listing that carries the references. The older
/// goldens have none and still round trip unchanged.
#[test]
fn image_uploads_round_trip() {
    let literal =
        |dir: &str, name: &str| -> Value { serde_json::from_str(&read_golden(dir, name)).unwrap() };

    let text = read_golden("client_request_more", "SendMessage_with_images");
    let request: ClientRequest = serde_json::from_str(&text).unwrap();
    assert!(matches!(
        &request,
        ClientRequest::SendMessage { images, .. }
            if matches!(images.as_slice(), [ImageInput::Upload(payload)] if payload.name == "Image #1")
    ));
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        literal("client_request_more", "SendMessage_with_images")
    );
    // A picture the session stores goes back by reference, and the queue and
    // turn listings carry the references to send.
    let text = read_golden("client_request_more", "SubmitInput_with_stored_image");
    let request: ClientRequest = serde_json::from_str(&text).unwrap();
    assert!(matches!(
        &request,
        ClientRequest::SubmitInput { images, .. }
            if matches!(images.as_slice(), [ImageInput::Stored(image)] if image.hash.len() == 64)
    ));
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        literal("client_request_more", "SubmitInput_with_stored_image")
    );
    let listed: ServerEvent =
        serde_json::from_str(&read_golden("server_event_more", "TurnList_with_images")).unwrap();
    assert!(matches!(
        &listed,
        ServerEvent::TurnList { turns, .. } if turns[0].images.len() == 1
    ));
    assert_eq!(
        serde_json::to_value(&listed).unwrap(),
        literal("server_event_more", "TurnList_with_images")
    );
    // A rewind that restores code says what it did to the files, and a turn
    // list says how many files changed after each turn.
    let restored: ServerEvent = serde_json::from_str(&read_golden(
        "server_event_more",
        "SessionRewound_with_code",
    ))
    .unwrap();
    assert!(matches!(
        &restored,
        ServerEvent::SessionRewound {
            code: Some(restore),
            ..
        } if restore.restored.len() == 2
            && restore.removed == ["src/new.rs"]
            && restore.skipped.len() == 1
    ));
    assert_eq!(
        serde_json::to_value(&restored).unwrap(),
        literal("server_event_more", "SessionRewound_with_code")
    );
    let listed: ServerEvent =
        serde_json::from_str(&read_golden("server_event", "TurnList")).unwrap();
    assert!(matches!(
        &listed,
        ServerEvent::TurnList { turns, .. } if turns[0].files_changed == 3
    ));
    // The restore field of a rewind defaults to conversation-only, and an
    // older client that sends none gets that.
    let rewound: ClientRequest =
        serde_json::from_str(&read_golden("client_request", "RewindSession")).unwrap();
    assert!(matches!(
        rewound,
        ClientRequest::RewindSession {
            restore: crate::SnapshotRestore::Conversation,
            ..
        }
    ));
    let older: ClientRequest =
        serde_json::from_str(&read_golden("client_request", "SendMessage")).unwrap();
    assert!(matches!(
        older,
        ClientRequest::SendMessage { images, .. } if images.is_empty()
    ));
}

/// A roster with descendants and an isolated child: the run fields this
/// view is built on round trip, and an older daemon's roster (none of the
/// fields) still parses.
#[test]
fn run_list_round_trips_the_descendant_fields() {
    let literal =
        |dir: &str, name: &str| -> Value { serde_json::from_str(&read_golden(dir, name)).unwrap() };
    let listed: ServerEvent = serde_json::from_str(&read_golden(
        "server_event_more",
        "RunList_with_descendants",
    ))
    .unwrap();
    let ServerEvent::RunList { runs } = &listed else {
        panic!("not a RunList");
    };
    assert_eq!(runs[0].depth, 0);
    assert_eq!(runs[0].isolation.as_deref(), Some("worktree"));
    assert!(!runs[0].fork);
    assert!(runs[0].schema);
    assert_eq!(
        runs[0].changes,
        Some(crate::RunChanges {
            files: 2,
            added: 12,
            removed: 3,
            applied: false
        })
    );
    assert_eq!(runs[1].depth, 1);
    assert_eq!(runs[1].isolation, None);
    assert!(runs[1].fork);
    assert!(!runs[1].schema);
    assert_eq!(runs[1].changes, None);
    assert_eq!(
        serde_json::to_value(&listed).unwrap(),
        literal("server_event_more", "RunList_with_descendants")
    );
    // The plain golden, from before the fields, still parses with them
    // defaulted.
    let older: ServerEvent = serde_json::from_str(&read_golden("server_event", "RunList")).unwrap();
    let ServerEvent::RunList { runs } = older else {
        panic!("not a RunList");
    };
    assert_eq!(runs[0].depth, 0);
    assert_eq!(runs[0].isolation, None);
    assert!(!runs[0].fork && !runs[0].schema);
    assert_eq!(runs[0].changes, None);
}

/// Every `Event` variant has a file in `event/`, as a whole `SessionEvent`
/// line, so the envelope is pinned with each. Only the deltas go without a
/// time.
#[test]
fn every_stream_event_variant_has_a_golden_file() {
    let tags = variant_tags::<Event>(json!({ "type": "__probe__" }));
    for tag in &tags {
        let text = read_golden("event", tag);
        let literal: Value = serde_json::from_str(&text).unwrap();
        let parsed: SessionEvent = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("event/{tag}.json does not parse: {e}"));
        assert_eq!(parsed.v, crate::EVENT_VERSION);
        assert_eq!(stream_file(&parsed.event), tag, "event/{tag}.json");
        assert_eq!(parsed.ts.is_none(), parsed.event.is_delta(), "{tag}: ts");
        assert_eq!(serde_json::to_value(&parsed).unwrap(), literal, "{tag}");
    }
    assert_eq!(golden_names("event"), tags);
}

/// Every stream event also reads as the protocol 2 message that carries it,
/// in its short form, and a resolver fed the stream's header gives back the
/// whole event. The message's own tag is `kind`, so no event may have a
/// field of that name.
#[test]
fn every_stream_event_reads_inside_a_message() {
    for tag in variant_tags::<Event>(json!({ "type": "__probe__" })) {
        let whole: Value = serde_json::from_str(&read_golden("event", &tag)).unwrap();
        assert!(whole.get("kind").is_none(), "event/{tag}.json has a `kind`");
        let mut line = whole.clone();
        let fields = line.as_object_mut().unwrap();
        fields.remove("v");
        let session_id = fields.remove("session_id").unwrap();
        let parent = fields.remove("parent_tool_use_id");
        // The header names no turn, so the event says its own, or `null`.
        let turn = fields.remove("turn_id").unwrap_or(Value::Null);
        fields.insert("turn_id".into(), turn);
        fields.insert("sid".into(), json!(5));
        fields.insert("kind".into(), json!("event"));
        let parsed: ServerMessage = serde_json::from_value(line.clone())
            .unwrap_or_else(|e| panic!("event/{tag}.json in a message: {e}"));
        assert_eq!(serde_json::to_value(&parsed).unwrap(), line, "{tag}");

        let ServerMessage::Event(mut event) = parsed else {
            panic!("{tag}: not an event");
        };
        let mut resolver = Resolver::default();
        assert!(!resolver.resolve(&mut event.clone()), "no header yet");
        resolver.header(StreamHeader {
            sid: 5,
            v: crate::EVENT_VERSION,
            session_id: session_id.as_str().unwrap().to_string(),
            parent_tool_use_id: parent.map(|p| p.as_str().unwrap().to_string()),
            turn_id: None,
        });
        assert!(resolver.resolve(&mut event));
        assert_eq!(serde_json::to_value(&event).unwrap(), whole, "{tag}");
    }
}

/// An event that leaves its turn out has the turn of the event before it,
/// or of the header for the first; `null` says it has none.
#[test]
fn a_left_out_turn_is_the_one_before() {
    let read = |dir: &str, name: &str| -> SessionEvent {
        match serde_json::from_str(&read_golden(dir, name)).unwrap() {
            ServerMessage::Event(event) => event,
            other => panic!("{name}: {other:?}"),
        }
    };
    let ServerMessage::Stream(header) =
        serde_json::from_str(&read_golden("wire", "stream")).unwrap()
    else {
        panic!("wire/stream.json is not a header");
    };
    let mut resolver = Resolver::default();
    resolver.header(header);
    let mut turns = Vec::new();
    for (dir, name) in [
        ("wire", "event"),
        ("wire_more", "event_new_turn"),
        ("wire", "event"),
        ("wire_more", "event_no_turn"),
        ("wire", "event"),
    ] {
        let mut event = read(dir, name);
        assert!(resolver.resolve(&mut event));
        assert_eq!(event.session_id, "sess-1");
        assert_eq!(event.parent_tool_use_id.as_deref(), Some("call-2"));
        assert_eq!(event.v, crate::EVENT_VERSION);
        turns.push(event.turn_id);
    }
    let some = |id: &str| Some(id.to_string());
    assert_eq!(
        turns,
        [some("turn-7"), some("turn-8"), some("turn-8"), None, None]
    );
    for name in ["event_new_turn", "event_no_turn"] {
        let literal: Value = serde_json::from_str(&read_golden("wire_more", name)).unwrap();
        let parsed: ServerMessage = serde_json::from_value(literal.clone()).unwrap();
        assert_eq!(serde_json::to_value(&parsed).unwrap(), literal, "{name}");
    }
}

/// Each protocol 2 message form reads and writes back the same JSON.
#[test]
fn protocol_messages_round_trip() {
    for name in ["hello", "request"] {
        let text = read_golden("wire", name);
        let literal: Value = serde_json::from_str(&text).unwrap();
        let parsed: ClientMessage = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("wire/{name}.json does not parse: {e}"));
        assert_eq!(serde_json::to_value(&parsed).unwrap(), literal, "{name}");
    }
    for name in ["welcome", "reply", "push", "event", "stream"] {
        let text = read_golden("wire", name);
        let literal: Value = serde_json::from_str(&text).unwrap();
        let parsed: ServerMessage = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("wire/{name}.json does not parse: {e}"));
        assert_eq!(serde_json::to_value(&parsed).unwrap(), literal, "{name}");
    }
    assert_eq!(
        golden_names("wire"),
        [
            "event", "hello", "push", "reply", "request", "stream", "welcome"
        ]
    );
}

/// A line of an event type this build does not know does not parse, and
/// neither does a message kind it does not know: a client skips the line.
#[test]
fn an_unknown_event_type_or_message_kind_does_not_parse() {
    let mut event: Value = serde_json::from_str(&read_golden("wire", "event")).unwrap();
    event["type"] = json!("hologram");
    assert!(serde_json::from_value::<ServerMessage>(event).is_err());
    assert!(serde_json::from_value::<ServerMessage>(json!({ "kind": "telepathy" })).is_err());
}

/// Every server event a session's stream carries comes back unchanged from
/// the stream event it maps to, so a client that reads protocol 2 through
/// `to_server_events` sees what a protocol 1 daemon sent.
#[test]
fn every_streamed_server_event_maps_back_to_itself() {
    let mut streamed = Vec::new();
    for tag in variant_tags::<ServerEvent>(json!({ "__probe__": null })) {
        let text = read_golden("server_event", &tag);
        let literal: Value = serde_json::from_str(&text).unwrap();
        let event: ServerEvent = serde_json::from_str(&text).unwrap();
        match EventMapper::default().map("sess-1", event) {
            Mapped::Event(event) => {
                let back = SessionEvent {
                    v: crate::EVENT_VERSION,
                    seq: 1,
                    ts: None,
                    session_id: "sess-1".to_string(),
                    turn_id: None,
                    parent_tool_use_id: None,
                    event,
                    wire: Default::default(),
                }
                .to_server_events();
                let back: Vec<Value> = back
                    .iter()
                    .map(|e| serde_json::to_value(e).unwrap())
                    .collect();
                assert_eq!(
                    back,
                    std::slice::from_ref(&literal),
                    "{tag} did not come back"
                );
                streamed.push(tag);
            }
            Mapped::Push(event) => {
                assert_eq!(serde_json::to_value(&event).unwrap(), literal, "{tag}");
            }
            Mapped::Folded => {
                assert!(
                    [
                        "ToolDenied",
                        "ToolError",
                        "ToolExecuted",
                        "TurnLimitReached"
                    ]
                    .contains(&tag.as_str()),
                    "{tag} was folded"
                );
            }
        }
    }
    assert_eq!(streamed.len(), 28, "{streamed:?}");
}

/// A served call that never reached a tool names why, and a plain result
/// leaves the status out.
#[test]
fn a_served_call_that_reached_no_tool_names_why() {
    let text = read_golden("server_event_more", "ServedToolResult_unknown_tool");
    let literal: Value = serde_json::from_str(&text).unwrap();
    let event: ServerEvent = serde_json::from_str(&text).unwrap();
    let ServerEvent::ServedToolResult { status, .. } = &event else {
        panic!("not a ServedToolResult");
    };
    assert_eq!(*status, crate::ServedToolStatus::UnknownTool);
    assert_eq!(serde_json::to_value(&event).unwrap(), literal);

    let plain: Value =
        serde_json::from_str(&read_golden("server_event", "ServedToolResult")).unwrap();
    assert!(plain["ServedToolResult"].get("status").is_none());
}

/// An approval for a call an MCP client waits on says so, and an ordinary
/// one leaves the flag out.
#[test]
fn an_approval_for_a_served_call_says_so() {
    let text = read_golden("server_event_more", "BatchApprovalRequested_served");
    let literal: Value = serde_json::from_str(&text).unwrap();
    let event: ServerEvent = serde_json::from_str(&text).unwrap();
    let ServerEvent::BatchApprovalRequested { items, .. } = &event else {
        panic!("not a BatchApprovalRequested");
    };
    assert!(items[0].served);
    assert_eq!(serde_json::to_value(&event).unwrap(), literal);

    let plain: Value =
        serde_json::from_str(&read_golden("server_event", "BatchApprovalRequested")).unwrap();
    assert!(
        plain["BatchApprovalRequested"]["items"][0]
            .get("served")
            .is_none()
    );
}

/// A `ProviderLogin` sent before any session exists carries no session id,
/// and writes back without one. The one in `client_request` carries an id
/// and still parses, so older clients keep working.
#[test]
fn provider_login_without_a_session_round_trips() {
    let text = read_golden("client_request_more", "ProviderLogin_without_session");
    let literal: Value = serde_json::from_str(&text).unwrap();
    let request: ClientRequest = serde_json::from_str(&text).unwrap();
    assert!(matches!(
        request,
        ClientRequest::ProviderLogin { session_id: None }
    ));
    assert_eq!(serde_json::to_value(&request).unwrap(), literal);

    let with_id: ClientRequest =
        serde_json::from_str(&read_golden("client_request", "ProviderLogin")).unwrap();
    assert!(matches!(
        with_id,
        ClientRequest::ProviderLogin { session_id: Some(id) } if id == "sess-1"
    ));
}

/// An approval of a plan answers with a choice and the plan as the user
/// edited it, and the card that asks lists the options and the editable
/// argument. Both write back as they were read, and the ordinary
/// approvals above carry none of these fields on the wire.
#[test]
fn plan_approval_choices_round_trip() {
    let text = read_golden("client_request_more", "BatchApprovalResponse_plan_choice");
    let literal: Value = serde_json::from_str(&text).unwrap();
    let request: ClientRequest = serde_json::from_str(&text).unwrap();
    let ClientRequest::BatchApprovalResponse { decisions, .. } = &request else {
        panic!("not a BatchApprovalResponse");
    };
    assert_eq!(
        decisions["appr-1"].choice,
        Some(rb_schema::approval::ApprovalChoice::PlanFresh)
    );
    assert_eq!(
        decisions["appr-1"].input.as_ref().unwrap()["plan"],
        "1. Add the flag.\n2. Test it."
    );
    assert_eq!(serde_json::to_value(&request).unwrap(), literal);

    let text = read_golden("server_event_more", "BatchApprovalRequested_plan_card");
    let literal: Value = serde_json::from_str(&text).unwrap();
    let event: ServerEvent = serde_json::from_str(&text).unwrap();
    let ServerEvent::BatchApprovalRequested { items, .. } = &event else {
        panic!("not a BatchApprovalRequested");
    };
    assert_eq!(items[0].choices.len(), 2);
    assert_eq!(items[0].editable.as_deref(), Some("plan"));
    assert_eq!(serde_json::to_value(&event).unwrap(), literal);
}

/// A standing answer names how broad its allow is (`grant`), and the card
/// that asks shows the pattern an answer without a breadth makes
/// (`command_prefix`) beside the exact line the arity table cannot vouch
/// for. Both write back as they were read, and the ordinary approvals
/// carry neither field on the wire.
#[test]
fn command_grant_breadths_round_trip() {
    use rb_schema::approval::{ApprovalToolGrant, GrantBreadth};

    let text = read_golden("client_request_more", "BatchApprovalResponse_command_grant");
    let literal: Value = serde_json::from_str(&text).unwrap();
    let request: ClientRequest = serde_json::from_str(&text).unwrap();
    let ClientRequest::BatchApprovalResponse { decisions, .. } = &request else {
        panic!("not a BatchApprovalResponse");
    };
    assert_eq!(decisions["appr-1"].grant, Some(GrantBreadth::Prefix));
    assert_eq!(decisions["appr-2"].grant, Some(GrantBreadth::Program));
    assert_eq!(decisions["appr-3"].grant, Some(GrantBreadth::Exact));
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        literal,
        "a breadth writes back as it was read"
    );

    let text = read_golden("server_event_more", "BatchApprovalRequested_command_grant");
    let literal: Value = serde_json::from_str(&text).unwrap();
    let event: ServerEvent = serde_json::from_str(&text).unwrap();
    let ServerEvent::BatchApprovalRequested { items, .. } = &event else {
        panic!("not a BatchApprovalRequested");
    };
    assert_eq!(
        items[0].grants.as_ref().unwrap().tool,
        Some(ApprovalToolGrant::CommandPrefix {
            tool: "shell".into(),
            program: "cargo".into(),
            args: vec!["nextest".into()],
        })
    );
    assert_eq!(
        items[1].grants.as_ref().unwrap().tool,
        Some(ApprovalToolGrant::ExactCommand {
            tool: "shell".into(),
            command: "cargo test && cargo clippy".into(),
        })
    );
    assert_eq!(serde_json::to_value(&event).unwrap(), literal);

    // An answer that predates pattern grants sends no breadth, and the
    // plain golden still round trips unchanged.
    let plain: ClientRequest =
        serde_json::from_str(&read_golden("client_request", "BatchApprovalResponse")).unwrap();
    let ClientRequest::BatchApprovalResponse { decisions, .. } = &plain else {
        panic!("not a BatchApprovalResponse");
    };
    assert!(decisions.values().all(|decision| decision.grant.is_none()));
}

/// Every turn event reads the golden file of the server event with its
/// name, and converts into a server event that writes back the same JSON:
/// a turn event forwarded to a client leaves the wire as it was.
#[test]
fn every_turn_event_converts_to_its_server_event_golden() {
    for tag in variant_tags::<TurnEvent>(json!({ "__probe__": null })) {
        let text = read_golden("server_event", &tag);
        let literal: Value = serde_json::from_str(&text).unwrap();
        let event: TurnEvent = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("server_event/{tag}.json is not a turn event: {e}"));
        let forwarded = ServerEvent::from(event);
        assert_eq!(
            event_file(&forwarded),
            tag,
            "{tag} converts to another variant"
        );
        assert_eq!(
            serde_json::to_value(&forwarded).unwrap(),
            literal,
            "{tag} changed on the way to the wire"
        );
    }
}

/// A `ForkSession` with no turn named copies the whole conversation, and
/// writes back without the optional fields.
#[test]
fn fork_of_the_whole_conversation_round_trips() {
    let text = read_golden("client_request_more", "ForkSession_whole_conversation");
    let literal: Value = serde_json::from_str(&text).unwrap();
    let request: ClientRequest = serde_json::from_str(&text).unwrap();
    assert!(matches!(
        request,
        ClientRequest::ForkSession {
            message_id: None,
            expected_revision: None,
            ..
        }
    ));
    assert_eq!(serde_json::to_value(&request).unwrap(), literal);
}

/// `dangerous` is absent from every older golden and written only when set.
#[test]
fn the_dangerous_launch_flag_is_optional_and_round_trips() {
    let text = read_golden("client_request_more", "OpenSession_with_dangerous");
    let request: ClientRequest = serde_json::from_str(&text).unwrap();
    assert!(matches!(
        &request,
        ClientRequest::OpenSession {
            dangerous: true,
            resume: Some(_),
            ..
        }
    ));
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        serde_json::from_str::<Value>(&text).unwrap()
    );
    let older: ClientRequest =
        serde_json::from_str(&read_golden("client_request", "OpenSession")).unwrap();
    assert!(matches!(
        older,
        ClientRequest::OpenSession {
            dangerous: false,
            unlock: false,
            ..
        }
    ));
    // `unlock` unlocks without starting in the mode.
    let text = read_golden("client_request_more", "OpenSession_with_unlock");
    let request: ClientRequest = serde_json::from_str(&text).unwrap();
    assert!(matches!(
        &request,
        ClientRequest::OpenSession {
            unlock: true,
            dangerous: false,
            ..
        }
    ));
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        serde_json::from_str::<Value>(&text).unwrap()
    );
}

/// The trust fields are optional and absent when they say nothing: a client
/// that predates `trust_workspace` and a stream that skipped no project code
/// read and write the older goldens unchanged.
#[test]
fn the_trust_fields_are_optional_and_round_trip() {
    let literal =
        |dir: &str, name: &str| -> Value { serde_json::from_str(&read_golden(dir, name)).unwrap() };

    let text = read_golden("client_request_more", "OpenSession_with_trust_workspace");
    let request: ClientRequest = serde_json::from_str(&text).unwrap();
    assert!(matches!(
        &request,
        ClientRequest::OpenSession {
            trust_workspace: true,
            ..
        }
    ));
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        literal("client_request_more", "OpenSession_with_trust_workspace")
    );
    let text = read_golden("client_request_more", "OpenSession_with_grants");
    let request: ClientRequest = serde_json::from_str(&text).unwrap();
    assert!(matches!(
        &request,
        ClientRequest::OpenSession { grants, .. }
            if grants == &["safe-shell:permission_allow", "my-fetch:tool_replace:web_fetch"]
    ));
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        literal("client_request_more", "OpenSession_with_grants")
    );
    let older: ClientRequest =
        serde_json::from_str(&read_golden("client_request", "OpenSession")).unwrap();
    assert!(matches!(
        older,
        ClientRequest::OpenSession {
            trust_workspace: false,
            ref grants,
            ..
        } if grants.is_empty()
    ));

    let text = read_golden("event_more", "init_skipped_project_code");
    let parsed: SessionEvent = serde_json::from_str(&text).unwrap();
    let Event::Init(init) = &parsed.event else {
        panic!("parsed as {:?}", parsed.event);
    };
    assert_eq!(
        init.skipped_project_code,
        [
            ".rustbucket/init.lua",
            ".rustbucket/plugins/linter",
            ".mcp.json"
        ]
    );
    assert_eq!(
        serde_json::to_value(&parsed).unwrap(),
        literal("event_more", "init_skipped_project_code")
    );
    let older: SessionEvent = serde_json::from_str(&read_golden("event", "init")).unwrap();
    let Event::Init(older) = &older.event else {
        panic!("init parsed as {:?}", older.event);
    };
    assert!(older.skipped_project_code.is_empty());
}

/// The plugin fields are optional on every message that carries them: a
/// build that predates them reads and writes the older goldens unchanged,
/// and the newer ones keep the whole `PluginInfo` through a round trip.
#[test]
fn the_plugin_fields_are_optional_and_round_trip() {
    let literal =
        |dir: &str, name: &str| -> Value { serde_json::from_str(&read_golden(dir, name)).unwrap() };

    let text = read_golden("client_request_more", "OpenSession_with_plugin_dirs");
    let request: ClientRequest = serde_json::from_str(&text).unwrap();
    assert!(matches!(
        &request,
        ClientRequest::OpenSession { plugin_dirs, .. } if plugin_dirs == &["/home/dev/dev/notes"]
    ));
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        literal("client_request_more", "OpenSession_with_plugin_dirs")
    );
    let older: ClientRequest =
        serde_json::from_str(&read_golden("client_request", "OpenSession")).unwrap();
    assert!(matches!(
        older,
        ClientRequest::OpenSession { plugin_dirs, .. } if plugin_dirs.is_empty()
    ));

    let text = read_golden("client_request_more", "ListPlugins_without_session");
    let request: ClientRequest = serde_json::from_str(&text).unwrap();
    assert!(matches!(
        request,
        ClientRequest::ListPlugins { session_id: None }
    ));

    for name in ["SessionOpened_with_plugins", "AttachAccepted_with_plugins"] {
        let text = read_golden("server_event_more", name);
        let event: ServerEvent = serde_json::from_str(&text).unwrap();
        let plugins = match &event {
            ServerEvent::SessionOpened { plugins, .. }
            | ServerEvent::AttachAccepted { plugins, .. } => plugins.as_ref().expect("plugins"),
            other => panic!("{name} parsed as {other:?}"),
        };
        assert_eq!(plugins.len(), 1);
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            literal("server_event_more", name),
            "{name}"
        );
    }
    for name in ["SessionOpened", "AttachAccepted"] {
        let event: ServerEvent = serde_json::from_str(&read_golden("server_event", name)).unwrap();
        assert!(matches!(
            event,
            ServerEvent::SessionOpened { plugins: None, .. }
                | ServerEvent::AttachAccepted { plugins: None, .. }
        ));
    }
    let text = read_golden("server_event_more", "PluginList_without_session");
    let event: ServerEvent = serde_json::from_str(&text).unwrap();
    assert!(matches!(
        event,
        ServerEvent::PluginList {
            session_id: None,
            ..
        }
    ));

    // A hello that names its kind reads and writes back the same, and one
    // that does not is a plain client.
    let text = read_golden("wire_more", "hello_headless");
    let message: ClientMessage = serde_json::from_str(&text).unwrap();
    let ClientMessage::Hello(hello) = &message else {
        panic!("not a hello");
    };
    assert_eq!(hello.client_kind, crate::ClientKind::Headless);
    assert!(!hello.client_kind.is_interactive());
    assert_eq!(
        serde_json::to_value(&message).unwrap(),
        literal("wire_more", "hello_headless")
    );
    let ClientMessage::Hello(plain) = serde_json::from_str(&read_golden("wire", "hello")).unwrap()
    else {
        panic!("not a hello");
    };
    assert_eq!(plain.client_kind, crate::ClientKind::Client);
    assert!(plain.client_kind.is_interactive());
    // A client that predates the instance id has none, and does not write
    // one back.
    assert_eq!(plain.instance, None);
    assert!(
        serde_json::to_value(ClientMessage::Hello(plain))
            .unwrap()
            .get("instance")
            .is_none()
    );

    // The instance id a client keeps across reconnects reads and writes
    // back the same.
    let text = read_golden("wire_more", "hello_instance");
    let message: ClientMessage = serde_json::from_str(&text).unwrap();
    let ClientMessage::Hello(hello) = &message else {
        panic!("not a hello");
    };
    assert_eq!(
        hello.instance.as_deref(),
        Some("6f1c2c4e-3f3e-4c57-9d0c-7a1d6f0f6a11")
    );
    assert_eq!(
        serde_json::to_value(&message).unwrap(),
        literal("wire_more", "hello_instance")
    );

    let text = read_golden("wire_more", "welcome_with_plugins");
    let message: ServerMessage = serde_json::from_str(&text).unwrap();
    let ServerMessage::Welcome(welcome) = &message else {
        panic!("not a welcome");
    };
    let plugins = welcome.plugins.as_ref().expect("plugins");
    assert_eq!(plugins[0].name, "web-search");
    assert_eq!(
        serde_json::to_value(&message).unwrap(),
        literal("wire_more", "welcome_with_plugins")
    );
}

#[test]
fn the_plugin_channel_forms_without_a_session_round_trip() {
    let literal =
        |dir: &str, name: &str| -> Value { serde_json::from_str(&read_golden(dir, name)).unwrap() };

    let request: ClientRequest = serde_json::from_str(&read_golden(
        "client_request_more",
        "PluginRequest_daemon_defaults",
    ))
    .unwrap();
    assert!(matches!(
        &request,
        ClientRequest::PluginRequest {
            session_id: None,
            id: 0,
            timeout_ms: None,
            ..
        }
    ));
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        literal("client_request_more", "PluginRequest_daemon_defaults")
    );
    let lean: ClientRequest =
        serde_json::from_value(json!({ "PluginRequest": { "plugin": "git", "method": "status" } }))
            .unwrap();
    assert_eq!(
        serde_json::to_value(&lean).unwrap(),
        serde_json::to_value(&request).unwrap(),
        "a client may leave out what has a default"
    );

    let event: ServerEvent = serde_json::from_str(&read_golden(
        "server_event_more",
        "Plugin_from_the_daemon_vm",
    ))
    .unwrap();
    assert!(matches!(
        &event,
        ServerEvent::Plugin {
            session_id: None,
            ..
        }
    ));
    assert_eq!(
        serde_json::to_value(&event).unwrap(),
        literal("server_event_more", "Plugin_from_the_daemon_vm")
    );

    let reply: ServerEvent =
        serde_json::from_str(&read_golden("server_event_more", "PluginReply_error")).unwrap();
    assert!(matches!(
        &reply,
        ServerEvent::PluginReply { error: Some(_), .. }
    ));
    assert_eq!(
        serde_json::to_value(&reply).unwrap(),
        literal("server_event_more", "PluginReply_error")
    );

    // A notice leaves out its level and its desktop flag: info, off.
    let notice: ServerEvent =
        serde_json::from_value(json!({ "PluginNotice": { "source": "user", "text": "reloaded" } }))
            .unwrap();
    assert!(matches!(
        &notice,
        ServerEvent::PluginNotice {
            session_id: None,
            title: None,
            level: crate::NoticeLevel::Info,
            desktop: false,
            ..
        }
    ));
}

/// `rustbucket run --child` on the wire, and the prompt in a headless run's `init`.
#[test]
fn a_child_run_and_the_prompt_in_init_read_and_write_back() {
    let literal =
        |dir: &str, name: &str| -> Value { serde_json::from_str(&read_golden(dir, name)).unwrap() };
    let text = read_golden("client_request_more", "SetRunOptions_child");
    let parsed: ClientRequest = serde_json::from_str(&text).unwrap();
    assert!(matches!(
        parsed,
        ClientRequest::SetRunOptions { child: true, ref agent, .. } if agent.as_deref() == Some("explore")
    ));
    assert_eq!(
        serde_json::to_value(&parsed).unwrap(),
        literal("client_request_more", "SetRunOptions_child")
    );

    let text = read_golden("event_more", "init_with_prompt");
    let parsed: SessionEvent = serde_json::from_str(&text).unwrap();
    let Event::Init(init) = &parsed.event else {
        panic!("parsed as {:?}", parsed.event);
    };
    let prompt = init.prompt.as_ref().expect("the prompt");
    assert_eq!(prompt.sections[1].owner, "plugin:git");
    assert_eq!(prompt.changes.len(), 1);
    assert_eq!(
        serde_json::to_value(&parsed).unwrap(),
        literal("event_more", "init_with_prompt")
    );
}

/// An `Error`'s code is optional on the wire both ways: one without a code
/// reads and writes as before, and a code this build does not know reads as
/// `Other` instead of failing the whole event.
#[test]
fn error_codes_are_optional_and_tolerate_unknown_ones() {
    use crate::ErrorCode;
    let plain: ServerEvent = serde_json::from_value(json!({"Error": {"message": "x"}})).unwrap();
    assert!(matches!(plain, ServerEvent::Error { code: None, .. }));
    assert_eq!(
        serde_json::to_value(&plain).unwrap(),
        json!({"Error": {"message": "x"}})
    );
    let coded = ServerEvent::Error {
        message: "x".into(),
        code: Some(ErrorCode::NotOwner),
    };
    let wire = serde_json::to_value(&coded).unwrap();
    assert_eq!(
        wire,
        json!({"Error": {"message": "x", "code": "not_owner"}})
    );
    let newer: ServerEvent =
        serde_json::from_value(json!({"Error": {"message": "x", "code": "from_the_future"}}))
            .unwrap();
    assert!(matches!(
        newer,
        ServerEvent::Error {
            code: Some(ErrorCode::Other),
            ..
        }
    ));
}
