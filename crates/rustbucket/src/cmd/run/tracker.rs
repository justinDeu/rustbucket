//! Follows the events of the run's own turn in the session's stream: which
//! turn is the run's, when it ends, how the daemon says it did, and what to
//! answer when a tool call asks for approval. It does no IO: it reads events
//! and says which requests to send back, so every rule is testable without a
//! daemon.

use crate::cli::OnAsk;
use rb_ipc::ClientRequest;
use rb_ipc::stream::{Denial, Event, SessionEvent, SessionState, TurnResult};
use rb_schema::approval::{ApprovalDecision, BatchApprovalItem, no_approver_message};
use std::collections::HashMap;

/// What the call that ended a run under `--on-ask fail` is told. The turn
/// stops here, so the next run that resumes the session reads it.
const NEEDS_INPUT_REASON: &str = "this call needs approval, and the run was started with --on-ask fail, which ends the run instead of asking. It did not run.";

/// Where the run's own turn stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// No turn of the run's own is under way. Every event is another turn's.
    Between,
    /// The run sent its message and the stream has not shown the turn it
    /// starts yet.
    Sent,
    /// The turn runs, or is paused for an approval.
    Running,
}

/// What one event of the session's stream calls for.
#[derive(Debug, Default)]
pub struct Reaction {
    /// The requests to send to the daemon, in order.
    pub requests: Vec<ClientRequest>,
    /// The event belongs to the run's own turn. Any other is a turn the run
    /// did not start: a wake for a background job, an inject from another
    /// client. Its events are the host's to read, and none of them answers
    /// the run's message.
    pub ours: bool,
}

/// Follows the run's own turn in a stream that other turns share. The
/// session runs one turn at a time, but not only the run's: a wake turn can
/// hold the session when the run's message goes out, or start right behind
/// the run's turn. Each event carries the id of its turn, so the tracker
/// takes the run's turn id from the echo of its message and tells the run's
/// events from the rest by it.
#[derive(Debug)]
pub struct TurnTracker {
    session_id: String,
    on_ask: OnAsk,
    phase: Phase,
    /// The daemon turn the run's turn is running as. It changes once per
    /// approval: answering one starts a new daemon turn that goes on with the
    /// same message.
    turn_id: Option<String>,
    /// An approval of the run's turn was answered: the next turn the stream
    /// shows is its continuation.
    resuming: bool,
    /// The approvals the host was last asked about belong to the run's turn.
    asked_in_turn: bool,
    /// The turn's result, once the daemon sent it.
    pub result: Option<TurnResult>,
    /// The turn is over: the session is idle again.
    pub ready: bool,
    /// The calls that needed an answer nobody gave, under `--on-ask fail`.
    pub needs_input: Vec<Denial>,
    /// The approvals the host was asked about and has not answered, with the
    /// answers so far, in the order they were asked.
    open: Vec<String>,
    answers: HashMap<String, ApprovalDecision>,
}

impl TurnTracker {
    pub fn new(session_id: &str, on_ask: OnAsk) -> Self {
        Self {
            session_id: session_id.to_string(),
            on_ask,
            phase: Phase::Between,
            turn_id: None,
            resuming: false,
            asked_in_turn: false,
            result: None,
            ready: false,
            needs_input: Vec::new(),
            open: Vec::new(),
            answers: HashMap::new(),
        }
    }

    /// The run sends its message: the next turn it shows is the run's own.
    /// What an earlier turn left is forgotten. An approval another turn left
    /// open is void: the message supersedes it, as typed text does.
    pub fn begin(&mut self) {
        self.phase = Phase::Sent;
        self.turn_id = None;
        self.resuming = false;
        self.asked_in_turn = false;
        self.result = None;
        self.ready = false;
        self.needs_input.clear();
        self.open.clear();
        self.answers.clear();
    }

    /// The run's message never started a turn and never will: the run
    /// dropped it.
    pub fn abandon(&mut self) {
        self.phase = Phase::Between;
    }

    /// The run's turn has begun or is about to, and has not ended.
    pub fn active(&self) -> bool {
        self.phase != Phase::Between
    }

    /// The message went out and its turn has not shown yet.
    pub fn sent(&self) -> bool {
        self.phase == Phase::Sent
    }

    /// An approval was answered and the turn it paused has not continued
    /// yet.
    pub fn resuming(&self) -> bool {
        self.resuming
    }

    /// Whether `event` belongs to the run's own turn. The first user message
    /// after the run sent its own is its echo: the daemon refuses a message
    /// while another turn runs, so a turn that starts with a user message
    /// there is the one the run asked for. A turn that never reaches the
    /// message, because a hook refused the prompt or the session could not
    /// run it, starts with its error instead. A `/compact` turn has no
    /// message: it starts with the compaction. A turn that was running before
    /// the message went out can only show the end it has left: its result and
    /// its idle state, which never start the run's turn.
    fn claim(&mut self, event: &SessionEvent) -> bool {
        match self.phase {
            Phase::Between => false,
            Phase::Sent => match (&event.event, &event.turn_id) {
                (
                    Event::UserMessage { .. } | Event::Error { .. } | Event::Compaction { .. },
                    Some(id),
                ) => {
                    self.turn_id = Some(id.clone());
                    self.phase = Phase::Running;
                    true
                }
                _ => false,
            },
            Phase::Running => match &event.turn_id {
                // Not in a turn: the session's own state, a cancel.
                None => true,
                Some(id) if self.turn_id.as_ref() == Some(id) => true,
                Some(id) if self.resuming => {
                    self.turn_id = Some(id.clone());
                    self.resuming = false;
                    true
                }
                Some(_) => false,
            },
        }
    }

    /// Take one event of the session's stream.
    pub fn on_event(&mut self, event: &SessionEvent) -> Reaction {
        let ours = self.claim(event);
        let mut requests = Vec::new();
        match &event.event {
            Event::Result(result) if ours => self.result = Some(result.clone()),
            Event::State {
                state: SessionState::Idle,
            } if ours => {
                self.ready = true;
                self.phase = Phase::Between;
            }
            // Whoever's turn asked, someone has to answer, or the session
            // stays paused.
            Event::ApprovalRequested {
                requests: items, ..
            } => {
                requests = self.asked(items, ours);
            }
            _ => {}
        }
        Reaction { requests, ours }
    }

    fn asked(&mut self, requests: &[BatchApprovalItem], ours: bool) -> Vec<ClientRequest> {
        self.asked_in_turn = ours;
        let decision = match self.on_ask {
            OnAsk::Ask => {
                self.open = requests.iter().map(|r| r.approval_id.clone()).collect();
                self.answers.clear();
                return Vec::new();
            }
            OnAsk::Fail => {
                // What another turn asks is no reason to fail the run's own.
                if ours {
                    self.needs_input.extend(requests.iter().map(|item| Denial {
                        tool: item.tool_name.clone(),
                        args: item.args.clone(),
                        reason: item.reason.clone(),
                    }));
                }
                ApprovalDecision::deny_with_reason(NEEDS_INPUT_REASON)
            }
            OnAsk::Deny => {
                // The daemon denies calls that would ask when `SetRunOptions`
                // says so, so this only covers a daemon that asks anyway. It
                // words the denial as it would have.
                let decisions = requests
                    .iter()
                    .map(|item| {
                        let reason = no_approver_message(Some(&item.reason));
                        (
                            item.approval_id.clone(),
                            ApprovalDecision::deny_with_reason(reason),
                        )
                    })
                    .collect();
                return vec![self.respond(decisions)];
            }
            OnAsk::Allow => ApprovalDecision::approve_once(),
        };
        let decisions = requests
            .iter()
            .map(|item| (item.approval_id.clone(), decision.clone()))
            .collect();
        vec![self.respond(decisions)]
    }

    /// The batch answer for the daemon. It starts a new daemon turn, which
    /// goes on with the turn that paused: when that was the run's, so is the
    /// continuation.
    fn respond(&mut self, decisions: HashMap<String, ApprovalDecision>) -> ClientRequest {
        if self.asked_in_turn && self.phase == Phase::Running {
            self.resuming = true;
        }
        ClientRequest::BatchApprovalResponse {
            session_id: self.session_id.clone(),
            decisions,
        }
    }

    /// The host's answer to `approval_id`, or to every open approval when it
    /// names none. The daemon takes the whole batch at once, so the request
    /// goes when the last open approval has its answer.
    pub fn answer(
        &mut self,
        approval_id: Option<&str>,
        decision: ApprovalDecision,
    ) -> Result<Option<ClientRequest>, String> {
        if self.open.is_empty() {
            return Err("no approval is open".to_string());
        }
        match approval_id {
            Some(id) if self.open.iter().any(|open| open == id) => {
                self.answers.insert(id.to_string(), decision);
            }
            Some(id) => return Err(format!("approval {id} is not open")),
            None => {
                for id in &self.open {
                    self.answers.insert(id.clone(), decision.clone());
                }
            }
        }
        if self.open.iter().any(|id| !self.answers.contains_key(id)) {
            return Ok(None);
        }
        let decisions = std::mem::take(&mut self.answers);
        self.open.clear();
        Ok(Some(self.respond(decisions)))
    }

    /// Deny every open approval, with `reason`: the turn that waits on them
    /// ends. `None` when none is open.
    pub fn deny_open(&mut self, reason: &str) -> Option<ClientRequest> {
        if self.open.is_empty() {
            return None;
        }
        let decisions = self
            .open
            .drain(..)
            .map(|id| (id, ApprovalDecision::deny_with_reason(reason)))
            .collect();
        self.answers.clear();
        Some(self.respond(decisions))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_ipc::stream::FailureKind;
    use rb_schema::transcript::TranscriptMessage;
    use serde_json::json;

    fn item(id: &str) -> BatchApprovalItem {
        BatchApprovalItem {
            tool_use_id: None,
            grants: None,
            cwd: None,
            approval_id: id.to_string(),
            tool_name: "shell".into(),
            args: json!({"command": "ls"}),
            reason: "ask".into(),
            mode: "regular".into(),
            matched_rules: Vec::new(),
            has_preview: false,
            preview: None,
            choices: Vec::new(),
            editable: None,
            served: false,
            auto_review: None,
        }
    }

    /// An event of the stream, in turn `turn`.
    fn ev(turn: Option<&str>, event: Event) -> SessionEvent {
        SessionEvent {
            v: rb_ipc::EVENT_VERSION,
            seq: 1,
            ts: None,
            session_id: "s".into(),
            turn_id: turn.map(str::to_string),
            parent_tool_use_id: None,
            event,
            wire: Default::default(),
        }
    }

    fn user_message(turn: &str) -> SessionEvent {
        ev(
            Some(turn),
            Event::UserMessage {
                message: TranscriptMessage::user_text("hi"),
            },
        )
    }

    fn note(turn: &str) -> SessionEvent {
        ev(
            Some(turn),
            Event::NoteMessage {
                message: TranscriptMessage::user_text("a job ended"),
            },
        )
    }

    fn idle(turn: &str) -> SessionEvent {
        ev(
            Some(turn),
            Event::State {
                state: SessionState::Idle,
            },
        )
    }

    fn result(turn: &str, text: &str) -> SessionEvent {
        let mut result = TurnResult::failed(FailureKind::Internal, "x");
        result.result = text.to_string();
        ev(Some(turn), Event::Result(result))
    }

    fn asked(turn: &str, ids: &[&str]) -> SessionEvent {
        ev(
            Some(turn),
            Event::ApprovalRequested {
                requests: ids.iter().map(|id| item(id)).collect(),
                held: Vec::new(),
            },
        )
    }

    /// A tracker whose message went out and whose turn `t1` has started.
    fn started(on_ask: OnAsk) -> TurnTracker {
        let mut t = TurnTracker::new("s", on_ask);
        t.begin();
        assert!(t.on_event(&user_message("t1")).ours);
        t
    }

    fn decisions(request: &ClientRequest) -> &HashMap<String, ApprovalDecision> {
        let ClientRequest::BatchApprovalResponse {
            session_id,
            decisions,
        } = request
        else {
            panic!("expected an approval response, got {request:?}");
        };
        assert_eq!(session_id, "s");
        decisions
    }

    #[test]
    fn the_turn_ends_when_the_session_goes_idle_and_keeps_its_result() {
        let mut t = started(OnAsk::Deny);
        t.on_event(&ev(
            None,
            Event::State {
                state: SessionState::Cancelling,
            },
        ));
        assert!(!t.ready);
        let done = result("t1", "boom");
        assert!(t.on_event(&done).ours);
        assert_eq!(t.result.as_ref().unwrap().result, "boom");
        assert!(!t.ready, "the result comes before the idle state");
        assert!(t.on_event(&idle("t1")).ours);
        assert!(t.ready);
        assert!(!t.active());
    }

    #[test]
    fn a_compact_turn_starts_with_the_compaction_and_not_with_a_message() {
        use rb_ipc::stream::CompactionPhase;
        use rb_schema::transcript::CompactionTrigger;
        let mut t = TurnTracker::new("s", OnAsk::Deny);
        t.begin();
        let started = ev(
            Some("t1"),
            Event::Compaction {
                phase: CompactionPhase::Started,
                trigger: CompactionTrigger::Manual,
                message: None,
                tokens_after: None,
                error: None,
            },
        );
        assert!(t.on_event(&started).ours);
        assert!(!t.sent(), "the compaction is the run's turn");
        assert!(t.on_event(&result("t1", "")).ours);
        assert!(t.on_event(&idle("t1")).ours);
        assert!(t.ready);
    }

    #[test]
    fn a_turn_that_holds_the_session_when_the_message_goes_out_is_not_the_answer() {
        let mut t = TurnTracker::new("s", OnAsk::Deny);
        t.begin();
        // A wake turn runs and ends while the message waits to be taken.
        for event in [note("wake"), result("wake", "noted"), idle("wake")] {
            assert!(!t.on_event(&event).ours, "{event:?}");
        }
        assert!(t.result.is_none(), "the wake's result answers nothing");
        assert!(!t.ready, "the wake's idle is not the end of the run's turn");
        assert!(t.sent(), "the message still has no turn");
        // Its own turn starts with the echo of the message.
        assert!(t.on_event(&user_message("t1")).ours);
        assert!(!t.sent() && t.active());
        assert!(t.on_event(&result("t1", "mine")).ours);
        assert!(t.on_event(&idle("t1")).ours);
        assert_eq!(t.result.as_ref().unwrap().result, "mine");
        assert!(t.ready);
    }

    #[test]
    fn a_turn_a_hook_refused_ends_without_ever_echoing_the_message() {
        let mut t = TurnTracker::new("s", OnAsk::Deny);
        t.begin();
        let blocked = ev(
            Some("t1"),
            Event::Error {
                code: "error".into(),
                message: "The prompt was blocked by a hook: no".into(),
                retryable: false,
            },
        );
        assert!(t.on_event(&blocked).ours);
        assert!(t.on_event(&result("t1", "")).ours);
        assert!(t.on_event(&idle("t1")).ours);
        assert!(t.ready);
        assert!(t.result.is_some());
    }

    #[test]
    fn a_wake_turn_that_starts_behind_the_result_is_not_the_run() {
        let mut t = started(OnAsk::Deny);
        assert!(t.on_event(&result("t1", "mine")).ours);
        // The wake claims the session before the run has read its idle.
        assert!(!t.on_event(&note("wake")).ours);
        assert!(!t.on_event(&result("wake", "noted")).ours);
        assert!(!t.ready);
        assert_eq!(t.result.as_ref().unwrap().result, "mine");
        assert!(!t.on_event(&idle("wake")).ours);
        assert!(!t.ready, "only the run's own idle ends its turn");
        assert!(t.on_event(&idle("t1")).ours);
        assert!(t.ready);
    }

    #[test]
    fn events_between_turns_are_nobodys() {
        let mut t = TurnTracker::new("s", OnAsk::Deny);
        assert!(!t.on_event(&note("wake")).ours);
        assert!(!t.on_event(&result("wake", "noted")).ours);
        assert!(t.result.is_none() && !t.ready);
    }

    #[test]
    fn deny_and_allow_answer_every_item_themselves() {
        let mut t = started(OnAsk::Deny);
        let requests = t.on_event(&asked("t1", &["a1", "a2"])).requests;
        assert_eq!(requests.len(), 1);
        let sent = decisions(&requests[0]);
        assert_eq!(sent.len(), 2);
        for decision in sent.values() {
            assert!(!decision.approved);
            assert_eq!(
                decision.reason.as_deref(),
                Some(no_approver_message(Some("ask")).as_str())
            );
        }
        assert!(t.needs_input.is_empty());

        let mut t = started(OnAsk::Allow);
        let requests = t.on_event(&asked("t1", &["a1"])).requests;
        assert!(decisions(&requests[0])["a1"].approved);
    }

    #[test]
    fn fail_denies_the_batch_and_remembers_what_asked() {
        let mut t = started(OnAsk::Fail);
        let requests = t.on_event(&asked("t1", &["a1", "a2"])).requests;
        let sent = decisions(&requests[0]);
        assert!(sent.values().all(|d| !d.approved));
        assert!(
            sent["a1"]
                .reason
                .as_deref()
                .unwrap()
                .contains("--on-ask fail")
        );
        assert_eq!(t.needs_input.len(), 2);
        assert_eq!(t.needs_input[0].tool, "shell");
        assert_eq!(t.needs_input[0].args, json!({"command": "ls"}));
    }

    #[test]
    fn what_another_turn_asks_is_answered_but_is_not_the_runs_needs_input() {
        let mut t = TurnTracker::new("s", OnAsk::Fail);
        let requests = t.on_event(&asked("wake", &["w1"])).requests;
        assert_eq!(requests.len(), 1, "the session must not stay paused");
        assert!(t.needs_input.is_empty());
    }

    #[test]
    fn ask_waits_for_the_host_and_answers_the_whole_batch_at_once() {
        let mut t = started(OnAsk::Ask);
        assert!(t.on_event(&asked("t1", &["a1", "a2"])).requests.is_empty());
        let first = t.answer(Some("a1"), ApprovalDecision::approve_once());
        assert!(matches!(first, Ok(None)), "one answer is not the batch");
        let last = t
            .answer(Some("a2"), ApprovalDecision::deny_with_reason("no"))
            .unwrap()
            .expect("the batch is complete");
        let sent = decisions(&last);
        assert!(sent["a1"].approved);
        assert!(!sent["a2"].approved);
        assert!(t.answer(None, ApprovalDecision::deny()).is_err());
    }

    #[test]
    fn an_answer_without_an_id_answers_everything_open() {
        let mut t = started(OnAsk::Ask);
        t.on_event(&asked("t1", &["a1", "a2"]));
        let request = t
            .answer(None, ApprovalDecision::approve_once())
            .unwrap()
            .expect("everything answered");
        assert_eq!(decisions(&request).len(), 2);
    }

    #[test]
    fn an_answer_for_nothing_open_is_refused() {
        let mut t = started(OnAsk::Ask);
        assert!(t.answer(None, ApprovalDecision::deny()).is_err());
        t.on_event(&asked("t1", &["a1"]));
        let err = t
            .answer(Some("zz"), ApprovalDecision::deny())
            .expect_err("no such approval");
        assert!(err.contains("zz"), "{err}");
        assert!(
            t.answer(Some("a1"), ApprovalDecision::deny()).is_ok(),
            "a bad answer changes nothing"
        );
    }

    #[test]
    fn an_interrupt_denies_what_waits() {
        let mut t = started(OnAsk::Ask);
        assert!(t.deny_open("interrupted").is_none());
        t.on_event(&asked("t1", &["a1"]));
        let request = t.deny_open("interrupted").expect("one open");
        let sent = decisions(&request);
        assert_eq!(sent["a1"].reason.as_deref(), Some("interrupted"));
        assert!(t.deny_open("again").is_none(), "nothing is left open");
    }

    #[test]
    fn the_continuation_of_an_answered_approval_is_the_runs_turn() {
        let mut t = started(OnAsk::Ask);
        t.on_event(&asked("t1", &["a1"]));
        assert!(!t.resuming());
        t.answer(Some("a1"), ApprovalDecision::approve_once())
            .unwrap()
            .expect("answered");
        assert!(t.resuming(), "the daemon goes on in a turn of its own");
        assert!(t.on_event(&note("t2")).ours, "the continuation");
        assert!(!t.resuming());
        assert!(t.on_event(&result("t2", "made it")).ours);
        assert!(t.on_event(&idle("t2")).ours);
        assert!(t.ready);
        assert_eq!(t.result.as_ref().unwrap().result, "made it");
    }

    #[test]
    fn a_denial_by_policy_continues_in_a_new_turn_too() {
        let mut t = started(OnAsk::Fail);
        t.on_event(&asked("t1", &["a1"]));
        assert!(t.resuming());
        assert!(t.on_event(&result("t2", "stopped")).ours);
        assert!(t.on_event(&idle("t2")).ours);
        assert!(t.ready);
    }

    #[test]
    fn answering_another_turns_approval_adopts_nothing() {
        let mut t = TurnTracker::new("s", OnAsk::Ask);
        t.on_event(&asked("wake", &["w1"]));
        t.answer(Some("w1"), ApprovalDecision::approve_once())
            .unwrap()
            .expect("answered");
        assert!(!t.resuming());
        t.begin();
        assert!(
            !t.on_event(&note("wake2")).ours,
            "the wake's continuation is not the message's turn"
        );
    }

    #[test]
    fn a_message_supersedes_an_approval_another_turn_left_open() {
        let mut t = TurnTracker::new("s", OnAsk::Ask);
        t.on_event(&asked("wake", &["w1"]));
        t.begin();
        assert!(t.answer(None, ApprovalDecision::deny()).is_err());
    }
}
