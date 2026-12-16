//! What a client sends the daemon.

use crate::input::Delivery;
use crate::provider::RegisterAuthChoice;
use crate::team::{TeamMemberSpec, TeamMessageKindSpec, TeamMessageRecipient};
use rb_schema::approval::ApprovalDecision;
use rb_schema::hook::{Framing, NoteSpec};
use rb_schema::ipc::{CommandOrigin, McpAction, MentionPayload};
use rb_schema::model::ReasoningEffort;
use rb_schema::session::ExportFormat;
use rb_schema::transcript::ImageRef;
use serde::{Deserialize, Serialize};

/// What the daemon does with a tool call that would ask for approval in a
/// session whose client cannot answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskAction {
    /// Deny the call with a message the model reads, and go on.
    Deny,
    /// Run the call as if the policy had allowed it. A call the policy
    /// denies is still denied.
    Allow,
}

/// Selection flags supplied explicitly by a client resuming a session.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SelectionOverride {
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// What a rewind does with the workspace's files besides cutting the
/// transcript.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotRestore {
    /// Only the transcript is cut. Files and shell effects stay as they
    /// are.
    #[default]
    Conversation,
    /// The files of the snapshot taken before the turn are written back,
    /// and the transcript stays whole.
    Code,
    /// Both: the files are written back and the transcript is cut.
    Both,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ClientRequest {
    DevelopmentSubmit {
        session_id: String,
        request: Box<super::development::DevelopmentSubmit>,
    },
    DevelopmentStatus {
        session_id: String,
        operation_id: String,
    },
    DevelopmentCancel {
        session_id: String,
        operation_id: String,
    },
    /// The stream of a descendant of an attached parent, live or finished,
    /// for a client's view of it. The watch itself is read-only: a message
    /// to the child goes by `ChildSteer` or `ResumeChild`, and its approvals
    /// come to the top-level session.
    WatchChild {
        observer_id: String,
        parent_session_id: String,
        child_session_id: String,
    },
    UnwatchChild {
        observer_id: String,
    },
    OpenSession {
        resume: Option<String>,
        provider: String,
        model: String,
        cwd: String,
        /// Explicit CLI selection components on a resume; absent keeps the saved selection.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selection_override: Option<Box<SelectionOverride>>,
        /// Extra directories to add to the session's workspace, from the
        /// `--add-dir` flag, as absolute paths. Added to a resumed session
        /// too. Absent from clients that predate the field.
        #[serde(default)]
        add_dirs: Vec<String>,
        /// Plugin directories for this session alone, from `--plugin-dir`:
        /// each is one plugin, a root of the session origin. Absent from
        /// clients that predate the field.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        plugin_dirs: Vec<String>,
        /// Load the workspace's project code (its `.rustbucket/init.lua`, plugins,
        /// MCP servers, command hooks and prompt files) for this session
        /// though the user has not trusted it, and record nothing. A
        /// headless run's `--trust`. Absent from clients that predate the
        /// field.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        trust_workspace: bool,
        /// Grants this session's plugins hold though the user has not
        /// approved them, recorded nowhere: a headless run's `--grant`, each
        /// `<plugin>:<grant>` or `<plugin>:<grant>:<id>`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        grants: Vec<String>,
        /// The id a new session takes, a UUID the client chose, so it knows
        /// the id before any request is made. Refused when a session of that
        /// id exists, and when it comes with `resume`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        /// Give the session self-dev rights (`rustbucket --self-dev`). The
        /// daemon refuses it from a process it started itself.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        self_dev: bool,
        /// Start the session in the launch-only `dangerous` mode and unlock
        /// it for the session's life, reloads and child agents included
        /// (`rustbucket --dangerous`). On a resume it replaces the saved
        /// mode. The daemon refuses it from a process it started itself.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        dangerous: bool,
        /// Unlock the launch-only modes for the session without starting
        /// in one: a client that reopens a session its launch flag covered
        /// (a reconnect, the same session picked again) sends this, and the
        /// saved mode restores through the ordinary path. Refused from a
        /// process the daemon started itself, like `dangerous`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unlock: bool,
    },
    /// Give or take a session's self-dev rights: `/selfdev on|off` typed in
    /// the TUI. Only the session's input owner may, and never a process
    /// the daemon started. Replies `StatusChanged`.
    SetSelfDev {
        session_id: String,
        enabled: bool,
    },
    /// Runs in order with the session's `AttachSession`, `DetachSession`,
    /// `ListCommands` and `ReloadPermissions`, sent before or after it. It is
    /// not ordered against `OpenSession`: an `OpenSession { resume }` for the
    /// same id sent right behind it can run first and be torn down by it.
    CloseSession {
        session_id: String,
    },
    /// Close `session_id` when this connection ends, however it ends. For a
    /// client that opened a session for itself and may die without a
    /// `CloseSession`: nothing else would ever close it, because no client is
    /// attached to it any more. The session must be open. Replies with
    /// nothing. A `CloseSession` or `DeleteSession` of it from this
    /// connection settles it.
    CloseSessionOnDisconnect {
        session_id: String,
    },
    /// This client's process comes back on a new connection soon: it is
    /// about to exec itself (an update replaced its binary). When this
    /// connection ends, the sessions it holds wait for the process instead
    /// of ending with the connection: until a client attaches to them, or
    /// the process is gone. Replies with nothing.
    Returning,
    /// List the sessions the daemon can resume, newest first. Every field
    /// narrows the list. Replies `SessionList`.
    ListSessions {
        /// Only sessions that ran in this working directory.
        directory: Option<String>,
        /// Only sessions whose title or first prompt holds every word of
        /// this text, ignoring case.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// Only sessions updated at or after this unix time.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        updated_from: Option<u64>,
        /// Only sessions updated at or before this unix time.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        updated_to: Option<u64>,
    },
    /// Find saved conversation text, newest sessions first. The directory
    /// is the project's working directory, or `None` for every project.
    /// Replies `SessionSearchResults`.
    SearchSessions {
        request_id: u64,
        query: String,
        directory: Option<String>,
        #[serde(default)]
        include_tools: bool,
        cursor: Option<crate::SearchCursor>,
    },
    /// Name a session. Works on a session the daemon has open and on one
    /// that is only on disk. Replies `SessionRenamed`.
    RenameSession {
        session_id: String,
        title: String,
    },
    /// Delete a session from disk. A session that is open is closed first.
    /// Refused while a turn runs in it. Replies `SessionDeleted`.
    DeleteSession {
        session_id: String,
    },
    /// Export one stored diagram. The daemon reads the source from the session.
    ExportDiagram {
        session_id: String,
        message_id: String,
        index: usize,
        path: String,
    },
    /// Write the session as Markdown or JSON lines. `path` names a file or a
    /// directory; relative paths start at the session's working directory.
    /// `None` writes a default name in `exports/` under the data directory.
    /// Replies `SessionExported`.
    ExportSession {
        session_id: String,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        format: ExportFormat,
    },

    SendMessage {
        session_id: String,
        /// The RAW typed text (no longer the expanded `Attached files:` blob).
        content: String,
        /// `@file` mentions attached to this message, each carrying its
        /// (possibly truncated) content. Defaults to empty for back-compat:
        /// an empty list reproduces the old single-text-block behavior.
        #[serde(default)]
        mentions: Vec<MentionPayload>,
        /// Images the client attached: a paste, an `@path.png` mention, a
        /// `--image` file. The daemon downscales each, stores it in the
        /// session's blob store and puts an image block in front of the
        /// text. Positional chips (`[Image #1]`) in `content` refer to them
        /// by their `name`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageInput>,
    },

    ListProviders,
    /// Fetch account-wide limits for registered providers without switching.
    ListProviderUsage {
        session_id: String,
        request_id: String,
    },
    SetProvider {
        session_id: String,
        provider: String,
    },
    /// Probe endpoint verification for providers whose key is set but not yet
    /// verified (openai-compat `/v1/models`). Runs asynchronously; the daemon
    /// re-emits `ProviderList` with updated `KeyCheck`s and then
    /// `ProviderVerificationDone`. Does not block; used by the provider picker.
    VerifyProviders,
    /// Trigger an interactive OAuth login for the openai-chatgpt provider.
    /// Runs asynchronously in the daemon; the authorize URL and terminal
    /// result stream back via `ProviderLoginUrl` / `ProviderLoginResult`. On
    /// success the daemon also switches the session to the provider. With no
    /// session, before a client opens one, it only signs in.
    ProviderLogin {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    /// Register a catalog provider in-app (issue #82/#83). The daemon persists
    /// the registration (and any pasted key) to the data dir, re-resolves the
    /// provider list, activates the newly registered provider, and re-emits
    /// `ProviderList`. For `OAuth` the client follows up with `ProviderLogin`.
    RegisterProvider {
        session_id: String,
        provider: String,
        auth: RegisterAuthChoice,
    },
    ListModels {
        provider: Option<String>,
    },
    SetModel {
        session_id: String,
        model: String,
    },
    /// Set how hard the model reasons in this session. Persists with the
    /// session and wins over the config default and agent definitions.
    SetReasoningEffort {
        session_id: String,
        effort: ReasoningEffort,
    },
    BatchApprovalResponse {
        session_id: String,
        decisions: std::collections::HashMap<String, ApprovalDecision>,
    },

    /// `/add-dir <path>`: add a directory to the session's workspace with
    /// read and write access. Waits for a turn in flight, in the session's
    /// lane, and is answered with `WorkspaceRoots`.
    AddDir {
        session_id: String,
        path: String,
    },
    /// `/add-dir` with no argument: the session's workspace directories,
    /// answered with `WorkspaceRoots`.
    ListDirs {
        session_id: String,
    },

    CancelTurn {
        session_id: String,
    },
    ListPermissionModes {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        picker_id: Option<u64>,
    },
    SetPermissionMode {
        session_id: String,
        mode: String,
    },
    /// The values of `paths` (`rb.opt` paths) as the session's load left
    /// them, with where each comes from. Answered with `Settings`.
    GetSettings {
        session_id: String,
        paths: Vec<String>,
    },
    /// Save `changes` in the user's `settings.json` (in the config dir),
    /// whose values win over `init.lua`. Every session loads again when one
    /// reads a changed path. Answered with `Settings` for `paths`, which
    /// carries the reason when a change was refused and nothing was written.
    SetSettings {
        session_id: String,
        changes: Vec<crate::SettingChange>,
        paths: Vec<String>,
    },
    ReloadPermissions {
        session_id: String,
    },
    /// Trust the project `.rustbucket/init.lua` that applies to the session's
    /// working directory, as the file is now, and reload the session so it
    /// runs. Answered like `ReloadPermissions`.
    TrustProject {
        session_id: String,
    },
    /// Settings for a client with no person at the other end, such as
    /// `rustbucket run`. Sent after `OpenSession` and before the first
    /// `SendMessage`. Every field is optional and an absent one leaves the
    /// session as it is. The daemon answers with `RunOptionsSet`.
    SetRunOptions {
        session_id: String,
        /// Text added after the base system prompt, as an `APPEND_SYSTEM.md`
        /// would. Refused once the session has sent a request, because the
        /// prompt is replayed unchanged from then on.
        #[serde(default)]
        append_system_prompt: Option<String>,
        /// Stop each turn after this many model answers (at least 1). The
        /// daemon sends `TurnLimitReached` when it does.
        #[serde(default)]
        max_turns: Option<u32>,
        /// What the daemon answers a tool call that would ask for approval
        /// when no one can, instead of pausing for an answer. Also applies to
        /// the session's child agents. Absent: the session pauses and asks.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_ask: Option<AskAction>,
        /// Run the session as this agent definition: its prompt takes the
        /// place of the base system prompt, its tool list limits the tools
        /// the model sees, and its permission mode is the session's start.
        /// Refused when no agent has the name, and once the session has sent
        /// a request.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
        /// The permission mode the session starts in. Wins over the mode of
        /// `agent`. Refused when the mode is not defined.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permission_mode: Option<String>,
        /// Give the session a child agent's prompt: `agent`'s own prompt and
        /// the subagent contract, in place of the top-level prompt. For a
        /// runner that starts child agents as processes. Needs `agent`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        child: bool,
    },
    /// The report of the session's system prompt: each section with its
    /// band, owner, size and hash. With `agent`, the prompt a child of that
    /// agent would get. Answered by `PromptReport`.
    GetPrompt {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
    },

    ListAgents {
        session_id: String,
    },
    ListPipelines {
        session_id: String,
    },
    ListRuns {
        session_id: String,
    },
    /// Stop a child started by this parent. The id is scoped to the parent.
    CancelAgent {
        session_id: String,
        child_session_id: String,
    },
    /// Cancel an armed monitor of the session, as `monitor_cancel` does.
    /// Answered during a swap's drain too, which waits for armed monitors.
    CancelMonitor {
        session_id: String,
        monitor_id: String,
    },
    /// Stop waiting for the daemon swap that drains now (`/swap cancel`):
    /// the daemon keeps running, parked `selfdev_reload` calls are answered
    /// that the reload was cancelled. `generation` names the swap when the
    /// client knows it. Owner input only: refused for a process the daemon
    /// started and from `rb.ui.ipc`.
    CancelSwap {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        generation: Option<u64>,
    },

    /// Subscribe this connection to a session that is *currently in
    /// memory* on the daemon. Differs from `OpenSession { resume }` which
    /// loads a session record from disk into a fresh in-memory run.
    ///
    /// The daemon answers an attach once the session is free, which can be
    /// after a turn in flight ends, and keeps reading requests meanwhile.
    /// Requests that change a session's attachments (`AttachSession`,
    /// `DetachSession`, `CloseSession`) and `ListCommands` and
    /// `ReloadPermissions` for it run in the order sent. A request that needs
    /// the attachment, such as `SendMessage`, is not ordered behind it: wait
    /// for `AttachAccepted` first, or it is rejected as read-only.
    AttachSession {
        session_id: String,
    },
    /// Attach like `AttachSession`, and pick the session's stream up after
    /// `from_seq`, the last event this client saw. The daemon sends what
    /// came since when it still holds it, else the transcript. The answer
    /// is `Subscribed`, or `AttachRejected` when the session is not live.
    Subscribe {
        session_id: String,
        #[serde(default)]
        from_seq: Option<u64>,
    },
    DetachSession {
        session_id: String,
    },
    /// List the live top-level sessions, each with its child agents and its
    /// clients. `directory` keeps the ones that run in that working
    /// directory. Replies `LiveSessions`.
    ListLive {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        directory: Option<String>,
    },
    /// List the clients attached to a live top-level session, and the holds
    /// kept for clients coming back. Replies `ClientList`.
    ListClients {
        session_id: String,
    },
    /// Detach another client from a session, or let go of a hold kept for a
    /// client coming back. The client hears `Detached` and is detached as
    /// `DetachSession` would detach it: a session something else holds
    /// stays. Any client may detach any other of the same daemon. Naming the
    /// connection's own client is refused: that is `DetachSession`. Replies
    /// `ClientDetached`. Refused for a process the daemon started.
    DetachClient {
        session_id: String,
        client_id: u64,
    },
    /// The top-level session `session_id` belongs to, and the child agent
    /// it names, if it names one. Replies `SessionResolved`.
    ResolveSession {
        session_id: String,
    },
    /// Ask whether a client holds the input of a session. `rustbucket run`
    /// asks before it resumes a saved session, because opening a session
    /// another client has open rebuilds its runtime under that client. The
    /// daemon answers with `SessionStatus`.
    GetSessionStatus {
        session_id: String,
    },
    /// Read the git repository of the session's working directory again, now:
    /// a terminal asks when its window gets focus back, which is when a change
    /// made in another terminal is most likely to show. The new state comes
    /// as a `Status` event, and only if it changed. Replies with no events.
    RefreshGitStatus {
        session_id: String,
    },
    /// The session's spend: one row per model response, the totals per
    /// model, and what the session has cost. The daemon answers with a
    /// `CostReport` event.
    CostReport {
        session_id: String,
    },

    // ---- runtime team operations ----
    //
    // The daemon runs a connection's team requests in the order sent, one at
    // a time, off its read loop: a request that runs members to completion
    // (`CreateTeamFromTemplate` with a task, `AssignTeamMember`) delays the
    // replies to the team requests behind it, not to other requests.
    ListTeams {
        /// Optional session filter. None lists every runtime team.
        session_id: Option<String>,
    },
    /// Create a runtime team from a registered template, optionally
    /// assigning the same task to every member at creation time. The
    /// daemon spawns one child session per member (each child emits
    /// `ChildSpawned` on the parent's bus, so the TUI can split tmux
    /// panes the same way it does for ad-hoc spawns).
    CreateTeamFromTemplate {
        session_id: String,
        template: String,
        /// Optional team name. Defaults to the template name.
        name: Option<String>,
        /// Optional task to assign to every member at creation. None
        /// creates an idle team that you can `AssignTeamMember` later.
        task: Option<String>,
    },
    AddTeamMember {
        team_id: String,
        member: TeamMemberSpec,
    },
    DropTeamMember {
        team_id: String,
        member: String,
        /// Reserved for future use — preserve the member's shared-context
        /// entries when dropping. Currently a no-op (entries always
        /// persist for the team's lifetime); plumbed for API symmetry.
        #[serde(default)]
        preserve_context: bool,
    },
    AssignTeamMember {
        team_id: String,
        member: String,
        task: String,
    },
    SendTeamMessage {
        team_id: String,
        to: TeamMessageRecipient,
        kind: TeamMessageKindSpec,
        body: String,
    },

    /// List the session's background jobs. Answered with `JobList`.
    ListJobs {
        session_id: String,
    },
    /// Stop a background job: SIGTERM to its process group, SIGKILL after a
    /// short grace. The new state arrives as `JobUpdated`.
    KillJob {
        session_id: String,
        job_id: String,
    },

    /// Ask the daemon for its build version. The client compares the
    /// response against its own `CARGO_PKG_VERSION` and warns on mismatch.
    GetVersion,
    /// Clean up a raw dictation transcript through the daemon's existing
    /// provider interface. The daemon builds the named provider from the
    /// registry (resolving its API key the same way every turn does — no
    /// dictation-specific env vars or HTTP client) and runs a single
    /// completion. Replies with `DictationRefined` (or `Error`).
    RefineDictation {
        /// The raw transcript to clean up.
        text: String,
        /// Registry provider name, e.g. `"zai-coding"`.
        provider: String,
        /// Model to refine with, e.g. `"glm-4.6"`.
        model: String,
        /// System prompt that instructs the cleanup. Empty => a built-in
        /// default.
        #[serde(default)]
        prompt: String,
        /// Sampling temperature. `None` => `0.1`.
        #[serde(default)]
        temperature: Option<f32>,
    },

    Shutdown,

    /// The messages of a session's transcript just before `before`, the
    /// first message the client holds: an open, an attach and a rewind send
    /// only the newest messages, and say how many come before them
    /// (`earlier`). At most `max_bytes` of JSON, and never more than the
    /// daemon's cap of a page, but always one message. Replies
    /// `TranscriptPage`. Works on a session that is only on disk, and does not
    /// wait for a turn in flight.
    LoadTranscript {
        session_id: String,
        before: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_bytes: Option<u64>,
    },
    /// List the session's user turns, the places a rewind or fork can cut
    /// at. Replies `TurnList`. Works on a session that is only on disk.
    ListTurns {
        session_id: String,
    },
    /// Cut the session back to just before a user turn: that turn and
    /// everything after it leave the transcript, and the model, reasoning
    /// effort and permission mode go back to what the turns before it ran
    /// under. What `restore` says happens to the workspace's files on top of
    /// that: nothing, a restore from the file snapshot taken before the turn,
    /// or both. Only the client that owns the session's input may ask.
    /// Refused, with `HistoryRefused`, while a turn runs or an approval
    /// waits. Replies `SessionRewound` to every attached client.
    RewindSession {
        session_id: String,
        /// The user turn to cut before, from `TurnList`.
        message_id: String,
        /// `revision` of the `TurnList` the client chose from.
        expected_revision: u64,
        /// What the rewind does with the workspace's files. The default,
        /// `conversation`, leaves them as they are.
        #[serde(default)]
        restore: SnapshotRestore,
    },
    /// Put the workspace files back the way they were right before the
    /// last code restore, without touching the transcript (`/redo`).
    /// Refused like a rewind while a turn runs or work is live; replies
    /// `SessionRewound` to every attached client.
    RedoRestore {
        session_id: String,
    },
    /// Apply the changes an isolated child made in its copy of the
    /// workspace to the session's own workspace, or discard them: the
    /// `spawn_apply` tool for a client. `spawn_id` is the run's id or one
    /// of its aliases, resolved among the children the session itself
    /// started; `paths` names the changed paths to apply, and leaving it
    /// out means every one of them; `discard` takes the child's copy away
    /// without applying anything. Only the client that owns the session's
    /// input may ask; `action_id` makes a retried request report the apply
    /// the first one did instead of applying again. Replies
    /// `ChildChangesApplied`, or `Error` when there is nothing to apply
    /// from (a shared child, a copy already gone).
    ApplyChildChanges {
        session_id: String,
        /// The run's `spawn_id` or one of its aliases.
        spawn_id: String,
        /// Distinguishes a retry of this request from a new apply: the
        /// same id gets the first reply, not a second run.
        action_id: String,
        /// The changed paths to apply; absent means every changed path.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        paths: Option<Vec<String>>,
        /// Remove the child's copy and its changes without applying.
        #[serde(default)]
        discard: bool,
    },
    /// The changed files an isolated child's copy holds, on demand: the
    /// roster row carries only the counts (`RunInfo.changes`), because a
    /// `RunList` is broadcast and a changed-file list can hold thousands.
    /// Any attached client may ask, whatever it owns. Replies
    /// `ChildChangesListed`, or `Error` when there is nothing to list (a
    /// shared child, a copy already gone).
    ListChildChanges {
        session_id: String,
        /// The run's `spawn_id` or one of its aliases.
        spawn_id: String,
    },
    /// Copy the session's transcript into a new session that names it as its
    /// parent. The source stays as it is. Replies `SessionForked`, or
    /// `HistoryRefused`. The new session is on disk and not open: the client
    /// opens it with `OpenSession { resume }`.
    ForkSession {
        session_id: String,
        /// Copy only what comes before this user turn. `None` copies the
        /// whole conversation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
        /// `revision` of the `TurnList` the client chose from. `None` skips
        /// the check.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_revision: Option<u64>,
    },

    /// The session's MCP servers: state, tools, prompts, errors. Replies
    /// `McpServers`.
    McpStatus {
        session_id: String,
    },
    /// Reconnect, enable, disable, approve, sign in to or sign out of one of
    /// the session's MCP servers. Enabling, disabling and approving are
    /// remembered for the project. The new state arrives as
    /// `McpServerStatus`, and the reply is `McpServers`.
    McpServerAction {
        session_id: String,
        server: String,
        action: McpAction,
    },
    /// The resources of the session's MCP servers, for the `@` picker.
    /// Replies `McpResources`.
    ListMcpResources {
        session_id: String,
    },
    /// The redirect URL of an MCP sign-in, pasted by a user whose browser
    /// could not reach the daemon's loopback listener.
    McpAuthCallback {
        session_id: String,
        server: String,
        redirect_url: String,
    },
    /// Put a note in front of the session's model with its next request.
    /// The daemon names the client as its producer (`client:<name>` from
    /// `Hello`). With `wake`, an idle session starts a turn for it; that
    /// needs the session's owner or an entry in `inject.wake_clients`.
    /// `framing: user` sends the text as the user's own message and is for
    /// the owner only. Replies nothing on success, `Error` when refused.
    Inject {
        session_id: String,
        note: NoteSpec,
        #[serde(default)]
        wake: bool,
        #[serde(default)]
        framing: Framing,
    },
    /// The plugins the daemon found, enabled or not, with their origin,
    /// halves and diagnostics. With a session, the set that session runs
    /// with (its project and `--plugin-dir` plugins included). Without one,
    /// the set every client gets. Replies `PluginList`.
    ListPlugins {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    /// The tools the session serves to an MCP client: what `rustbucket mcp serve`
    /// lists. Replies `ServedTools`.
    ListServedTools {
        session_id: String,
    },
    /// Tell this connection with `ServedToolsChanged` each time the tools the
    /// session serves may have changed, so `rustbucket mcp serve` can tell its
    /// client. Replies with nothing. Lasts until the connection or the
    /// session closes.
    WatchServedTools {
        session_id: String,
    },
    /// Run one tool call an MCP client made, through the session's gate,
    /// hooks and output cap. The reply is `ServedToolResult` and comes when
    /// the call ends, which can be long: a call that needs approval waits
    /// for an attached client to answer it. `ServedToolProgress` is pushed
    /// meanwhile. The call is cancelled by `CancelServedTool` and when this
    /// connection closes.
    CallServedTool {
        session_id: String,
        /// Names the call on this connection, for `CancelServedTool` and
        /// the progress pushes.
        call_id: String,
        name: String,
        /// The call's arguments: a JSON object, or null for none.
        #[serde(default)]
        arguments: serde_json::Value,
        /// The id of the transcript's `tool_use` this call answers, when the
        /// MCP client knew it. The result is then recorded in the session
        /// under that id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_use_id: Option<String>,
    },
    /// Stop the call `call_id` of this connection. Answered with nothing:
    /// the call's own reply ends it.
    CancelServedTool {
        call_id: String,
    },
    /// Join an existing direct child's next request as nonowner context.
    /// Only the attached parent's current input owner may ask. Never starts a turn.
    ChildSteer {
        parent_id: String,
        child_id: String,
        action_id: String,
        message: String,
    },
    /// Resume a finished child of `parent_session_id` in the background:
    /// another turn of the child in its own session, with its history. The
    /// parent hears `ChildFinished` and gets a notice or a wake, as for a
    /// background child. Only the attached parent's current input owner may
    /// ask; `action_id` makes a retried request report the run it started.
    /// Replies `RunList`, or `Error` when refused.
    ResumeChild {
        parent_session_id: String,
        child_session_id: String,
        action_id: String,
        message: String,
    },
    /// Give the session a message from the user, whatever it is doing. An
    /// idle session starts a turn with it. While a turn runs, `delivery`
    /// says when the message reaches the model: with the next request
    /// (`steer`), when the turn ends (`queue`), or after the turn is
    /// stopped (`interrupt`). The message waits in the session's queue,
    /// which the daemon keeps with the session on disk. For the session's
    /// owner only. Replies `InputAdmitted`, or `Error` when refused.
    SubmitInput {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diagrams: Option<rb_schema::diagrams::Diagrams>,
        session_id: String,
        /// The typed text, as `SendMessage` takes it.
        content: String,
        #[serde(default)]
        mentions: Vec<MentionPayload>,
        #[serde(default)]
        delivery: Delivery,
        /// The pictures the message attaches, as `SendMessage` takes them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageInput>,
        /// Names the message. A message whose id was admitted before is not
        /// admitted again, so a client may send it twice after a lost
        /// reply. Empty: the daemon makes one up and cannot tell a repeat.
        #[serde(default)]
        client_msg_id: String,
    },
    /// The messages waiting in the session's queue. Replies `InputQueue`.
    ListQueue {
        session_id: String,
    },
    /// Replace the text of a waiting message, which keeps its place and
    /// its delivery. Owner only. Replies `InputQueue`, or `Error` when the
    /// message was delivered already.
    EditQueued {
        session_id: String,
        client_msg_id: String,
        content: String,
        #[serde(default)]
        mentions: Vec<MentionPayload>,
        /// The pictures the edited message attaches. The edit replaces the
        /// whole message, so a picture left out is dropped from it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageInput>,
    },
    /// Take a waiting message out of the queue. Owner only. Replies
    /// `InputRemoved`, or `Error` when the message was delivered already.
    RemoveQueued {
        session_id: String,
        client_msg_id: String,
    },
    /// Interrupt the current turn and run the oldest waiting input next.
    /// With no waiting input, only cancel the current turn. Owner only.
    /// `transition_id` identifies the Escape transition, not a queued item:
    /// retries before the next turn is observed must not cancel that turn.
    InterruptForQueue {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transition_id: Option<String>,
    },
    /// Start a turn with the oldest waiting message when the session is
    /// idle. A session reopened after a daemon restart keeps its queue and
    /// no turn runs for it until a client asks. Owner only.
    RunQueue {
        session_id: String,
    },
    /// Answer question `id` with option `choice`, and with the form's
    /// `values` when the option submits them. Replies with nothing, or
    /// `Error` when the question is not waiting or has no such option.
    Answer {
        id: String,
        choice: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        values: Option<serde_json::Map<String, serde_json::Value>>,
    },
    /// The commands the session offers: built-ins, skills, MCP prompts and
    /// the commands plugins and the user's files register. Replies
    /// `CommandList`.
    ListCommands {
        session_id: String,
    },
    /// Run a command of the session as the user. A command that starts a
    /// turn (a skill, an MCP prompt, a prompt file, `compact`, or a Lua
    /// command that calls `ctx.submit`) takes the session's turn slot, so the
    /// request is refused while a turn runs, and for a client that does not
    /// own the session's input. `CancelTurn` stops a command that waits. What
    /// a command says to the user arrives as `CommandReply` on the session's
    /// stream. The reply to this request is `CommandDone` once the command
    /// ended or its turn started, and `Error` when the command is unknown,
    /// refused or failed.
    RunCommand {
        session_id: String,
        /// The full name (`plugin:name`), or a short name or alias that is
        /// not ambiguous.
        name: String,
        /// The text after the command name, as typed.
        #[serde(default)]
        args: String,
        /// What the client is, for `ctx.origin` of a Lua command.
        #[serde(default)]
        origin: CommandOrigin,
    },
    /// Ask a plugin's daemon half a question: the handler it registered
    /// with `rb.rpc.register` runs and its return value comes back. A
    /// request with a session goes to that session's VM. Replies
    /// `PluginReply`, always, with the handler's error in it when it failed.
    /// The daemon never reads `params`.
    PluginRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        plugin: String,
        method: String,
        #[serde(default)]
        params: serde_json::Value,
        /// Names the request on this connection. `PluginReply` carries it
        /// back, so a client that has several in flight tells them apart.
        #[serde(default)]
        id: u64,
        /// How long the handler may run before it is cancelled. The daemon
        /// caps it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    /// Build the daemon's Lua VM again from the files on disk: the `service/`
    /// halves, the user's `init.lua`, and the providers they declare. The new
    /// VM replaces the old one only when it loads without an error, and open
    /// sessions are untouched. Replies `DaemonScriptsReloaded`, or `Error`
    /// with what failed while the old VM stays.
    ReloadDaemonScripts,
}

/// A picture a message attaches.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum ImageInput {
    /// Bytes the client read: a paste, a file, `--image`.
    Upload(ImagePayload),
    /// A picture the session stores already, sent again: the client put
    /// back a message it had sent (a rewind, a fork, a queued message taken
    /// back) and the bytes never left the daemon. The reference comes from
    /// the `TurnInfo` or `QueuedInput` that listed it.
    Stored(ImageRef),
}

/// An image a client uploads, as the bytes it read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePayload {
    /// What the message calls it: `Image #1`, or the path of a file.
    pub name: String,
    /// What the client believes it is. The daemon checks it against the
    /// bytes and goes by the bytes.
    pub media_type: String,
    /// The file's bytes, base64 (standard alphabet).
    pub data: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip_client(req: &ClientRequest) -> ClientRequest {
        let json = serde_json::to_string(req).expect("serialize");
        serde_json::from_str(&json).expect("deserialize")
    }

    #[test]
    fn open_session_without_add_dirs_still_deserializes() {
        // A client that predates `--add-dir` sends no `add_dirs`.
        let json = r#"{"OpenSession":{"resume":null,"provider":"p","model":"m","cwd":"/w"}}"#;
        match serde_json::from_str::<ClientRequest>(json).expect("old payload") {
            ClientRequest::OpenSession {
                add_dirs,
                selection_override,
                ..
            } => {
                assert!(add_dirs.is_empty());
                assert!(selection_override.is_none());
            }
            other => panic!("expected OpenSession, got {other:?}"),
        }
    }

    #[test]
    fn submit_input_needs_only_a_session_and_text() {
        // A script names no delivery, no mentions and no id: the message
        // steers, and the daemon makes an id up.
        let json = r#"{"SubmitInput":{"session_id":"s1","content":"hi"}}"#;
        let ClientRequest::SubmitInput {
            diagrams: None,
            session_id,
            content,
            mentions,
            images,
            delivery,
            client_msg_id,
        } = serde_json::from_str(json).unwrap()
        else {
            panic!("expected SubmitInput");
        };
        assert_eq!((session_id.as_str(), content.as_str()), ("s1", "hi"));
        assert!(mentions.is_empty());
        assert!(images.is_empty());
        assert_eq!(delivery, Delivery::Steer);
        assert!(client_msg_id.is_empty());
    }

    #[test]
    fn a_delivery_is_spelled_in_lower_case_and_nothing_else_parses() {
        for (delivery, name) in [
            (Delivery::Steer, "steer"),
            (Delivery::Queue, "queue"),
            (Delivery::Interrupt, "interrupt"),
        ] {
            assert_eq!(serde_json::to_value(delivery).unwrap(), name);
            let json = format!(
                r#"{{"SubmitInput":{{"session_id":"s","content":"x","delivery":"{name}"}}}}"#
            );
            assert!(serde_json::from_str::<ClientRequest>(&json).is_ok());
        }
        let json = r#"{"SubmitInput":{"session_id":"s","content":"x","delivery":"now"}}"#;
        assert!(serde_json::from_str::<ClientRequest>(json).is_err());
    }

    #[test]
    fn client_send_message_omits_mentions_back_compat() {
        // An old client that doesn't send `mentions` must still deserialize.
        let json = r#"{"SendMessage":{"session_id":"s1","content":"hi"}}"#;
        let req: ClientRequest = serde_json::from_str(json).unwrap();
        match req {
            ClientRequest::SendMessage {
                content, mentions, ..
            } => {
                assert_eq!(content, "hi");
                assert!(mentions.is_empty());
            }
            _ => panic!("expected SendMessage"),
        }
    }

    #[test]
    fn client_send_message_with_mentions_round_trip() {
        let req = ClientRequest::SendMessage {
            session_id: "s1".to_string(),
            content: "review @a.rs".to_string(),
            mentions: vec![MentionPayload {
                path: "a.rs".to_string(),
                content: "fn main() {}".to_string(),
                line_count: 1,
                truncated: false,
                original_bytes: 12,
                server: None,
            }],
            images: vec![],
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("a.rs"));
        assert!(json.contains("fn main"));
        let rt = round_trip_client(&req);
        assert_eq!(json, serde_json::to_string(&rt).unwrap());
    }

    #[test]
    fn client_set_run_options_round_trip_and_defaults() {
        let req = ClientRequest::SetRunOptions {
            session_id: "s1".to_string(),
            append_system_prompt: Some("be brief".to_string()),
            max_turns: Some(3),
            on_ask: Some(AskAction::Deny),
            agent: Some("review".to_string()),
            permission_mode: Some("plan".to_string()),
            child: true,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert_eq!(
            json,
            serde_json::to_string(&round_trip_client(&req)).unwrap()
        );

        // Every option but the session is optional on the wire.
        let bare: ClientRequest =
            serde_json::from_str(r#"{"SetRunOptions":{"session_id":"s1"}}"#).unwrap();
        match bare {
            ClientRequest::SetRunOptions {
                append_system_prompt,
                max_turns,
                on_ask,
                agent,
                permission_mode,
                ..
            } => {
                assert_eq!(append_system_prompt, None);
                assert_eq!(max_turns, None);
                assert_eq!(on_ask, None);
                assert_eq!(agent, None);
                assert_eq!(permission_mode, None);
            }
            other => panic!("expected SetRunOptions, got {other:?}"),
        }
    }

    #[test]
    fn client_set_reasoning_effort_round_trip() {
        let req = ClientRequest::SetReasoningEffort {
            session_id: "s1".to_string(),
            effort: ReasoningEffort::Xhigh,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert_eq!(
            json,
            r#"{"SetReasoningEffort":{"session_id":"s1","effort":"xhigh"}}"#
        );
        let rt = round_trip_client(&req);
        assert_eq!(json, serde_json::to_string(&rt).unwrap());
        assert!(
            serde_json::from_str::<ClientRequest>(
                r#"{"SetReasoningEffort":{"session_id":"s1","effort":"lots"}}"#
            )
            .is_err(),
            "an unknown level is refused at the boundary"
        );
    }

    #[test]
    fn client_session_management_requests_pin_their_wire_form() {
        let rename = ClientRequest::RenameSession {
            session_id: "s1".to_string(),
            title: "Release prep".to_string(),
        };
        assert_eq!(
            serde_json::to_string(&rename).unwrap(),
            r#"{"RenameSession":{"session_id":"s1","title":"Release prep"}}"#
        );
        let delete = ClientRequest::DeleteSession {
            session_id: "s1".to_string(),
        };
        assert_eq!(
            serde_json::to_string(&delete).unwrap(),
            r#"{"DeleteSession":{"session_id":"s1"}}"#
        );
        let export: ClientRequest =
            serde_json::from_str(r#"{"ExportSession":{"session_id":"s1"}}"#).unwrap();
        assert!(matches!(
            export,
            ClientRequest::ExportSession {
                path: None,
                format: ExportFormat::Markdown,
                ..
            }
        ));
        let list: ClientRequest =
            serde_json::from_str(r#"{"ListSessions":{"directory":null}}"#).unwrap();
        assert!(matches!(
            list,
            ClientRequest::ListSessions {
                text: None,
                updated_from: None,
                updated_to: None,
                ..
            }
        ));
        let export = ClientRequest::ExportSession {
            session_id: "s1".to_string(),
            path: Some("notes.md".to_string()),
            format: ExportFormat::Jsonl,
        };
        assert_eq!(
            serde_json::to_string(&export).unwrap(),
            r#"{"ExportSession":{"session_id":"s1","path":"notes.md","format":"jsonl"}}"#
        );
        let rt = round_trip_client(&export);
        assert_eq!(
            serde_json::to_string(&export).unwrap(),
            serde_json::to_string(&rt).unwrap()
        );
    }

    #[test]
    fn approval_decision_reason_round_trips() {
        let dec = ApprovalDecision::deny_with_reason("use the staging database instead");
        let json = serde_json::to_string(&dec).unwrap();
        assert!(json.contains(r#""reason":"use the staging database instead""#));
        let back: ApprovalDecision = serde_json::from_str(&json).unwrap();
        assert_eq!(back, dec);
        assert!(!back.approved);

        // Carried through the request that holds it.
        let req = ClientRequest::BatchApprovalResponse {
            session_id: "s1".to_string(),
            decisions: std::collections::HashMap::from([("ap-1".to_string(), dec.clone())]),
        };
        match round_trip_client(&req) {
            ClientRequest::BatchApprovalResponse { decisions, .. } => {
                assert_eq!(decisions.get("ap-1"), Some(&dec));
            }
            other => panic!("round-trip changed the request variant: {other:?}"),
        }
    }

    #[test]
    fn run_command_round_trips_and_defaults() {
        let req = ClientRequest::RunCommand {
            session_id: "s1".to_string(),
            name: "compact".to_string(),
            args: "keep the API notes".to_string(),
            origin: CommandOrigin::Headless,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert_eq!(
            json,
            r#"{"RunCommand":{"session_id":"s1","name":"compact","args":"keep the API notes","origin":"headless"}}"#
        );
        assert_eq!(
            json,
            serde_json::to_string(&round_trip_client(&req)).unwrap()
        );
        // A client that says neither the arguments nor what it is gets none
        // and the generic origin.
        let bare: ClientRequest =
            serde_json::from_str(r#"{"RunCommand":{"session_id":"s1","name":"compact"}}"#).unwrap();
        assert!(matches!(
            bare,
            ClientRequest::RunCommand { args, origin: CommandOrigin::Client, .. } if args.is_empty()
        ));
    }
}
