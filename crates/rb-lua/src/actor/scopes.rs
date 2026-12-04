//! Scopes (plugins 8.6): what a callback or a task lives inside, and what
//! cancels it.
//!
//! | Scope | Ends when |
//! |---|---|
//! | callback | the callback returns or times out |
//! | turn | the session's turn ends or is cancelled |
//! | session | the session closes, or the VM is replaced |
//! | plugin | the VM is replaced |
//!
//! A child session's scope sits inside its parent's: closing the parent
//! closes the child's. A turn of a child is the child's own: a background
//! child outlives its parent's turn.

use crate::shared::lock;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// Where a task belongs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Callback,
    Turn,
    Session,
    Plugin,
}

impl Scope {
    pub fn parse(name: &str) -> Option<Scope> {
        match name {
            "callback" => Some(Scope::Callback),
            "turn" => Some(Scope::Turn),
            "session" => Some(Scope::Session),
            "plugin" => Some(Scope::Plugin),
            _ => None,
        }
    }
}

struct SessionScope {
    token: CancellationToken,
    /// The turn running now. Its token hangs off the turn's own cancel token,
    /// so Ctrl-C ends it. The session's end ends it by hand.
    turn: Option<CancellationToken>,
}

impl SessionScope {
    fn end(self) {
        self.token.cancel();
        if let Some(turn) = self.turn {
            turn.cancel();
        }
    }
}

#[derive(Default)]
struct Sessions {
    open: HashMap<String, SessionScope>,
    /// Sessions that closed. Work that names one of them never starts.
    closed: HashSet<String>,
}

/// The scopes of one VM.
pub struct Scopes {
    vm: CancellationToken,
    sessions: Mutex<Sessions>,
}

impl Scopes {
    pub(crate) fn new() -> Self {
        Self {
            vm: CancellationToken::new(),
            sessions: Mutex::new(Sessions::default()),
        }
    }

    /// A session starts using the VM. `parent` is the session that spawned
    /// it. Opening one that is open keeps it.
    pub fn open_session(&self, session: &str, parent: Option<&str>) {
        let mut sessions = lock(&self.sessions);
        sessions.closed.remove(session);
        if sessions.open.contains_key(session) {
            return;
        }
        let token = match parent.and_then(|parent| sessions.open.get(parent)) {
            Some(parent) => parent.token.child_token(),
            None => self.vm.child_token(),
        };
        sessions
            .open
            .insert(session.to_string(), SessionScope { token, turn: None });
    }

    /// The session closed: everything it started ends, and so do its
    /// children's.
    pub fn close_session(&self, session: &str) {
        let mut sessions = lock(&self.sessions);
        if let Some(scope) = sessions.open.remove(session) {
            scope.end();
        }
        sessions.closed.insert(session.to_string());
        let ended: Vec<String> = sessions
            .open
            .iter()
            .filter(|(_, scope)| scope.token.is_cancelled())
            .map(|(name, _)| name.clone())
            .collect();
        for name in ended {
            if let Some(scope) = sessions.open.remove(&name) {
                scope.end();
            }
            sessions.closed.insert(name);
        }
    }

    /// A turn of `session` begins and lasts until [`end_turn`](Self::end_turn)
    /// or until `cancel`, the turn's own cancel token, fires. A turn still
    /// open ends here.
    pub fn begin_turn(&self, session: &str, cancel: &CancellationToken) {
        let mut sessions = lock(&self.sessions);
        sessions.closed.remove(session);
        let scope = sessions
            .open
            .entry(session.to_string())
            .or_insert_with(|| SessionScope {
                token: self.vm.child_token(),
                turn: None,
            });
        if let Some(old) = scope.turn.take() {
            old.cancel();
        }
        scope.turn = Some(cancel.child_token());
    }

    /// The turn of `session` ended.
    pub fn end_turn(&self, session: &str) {
        if let Some(turn) = lock(&self.sessions)
            .open
            .get_mut(session)
            .and_then(|scope| scope.turn.take())
        {
            turn.cancel();
        }
    }

    /// The turns running now, by session.
    pub fn turns(&self) -> Vec<(String, CancellationToken)> {
        lock(&self.sessions)
            .open
            .iter()
            .filter_map(|(name, scope)| Some((name.clone(), scope.turn.clone()?)))
            .collect()
    }

    /// The VM is going away: every scope ends.
    pub(crate) fn end_all(&self) {
        self.vm.cancel();
        let mut sessions = lock(&self.sessions);
        for (name, scope) in std::mem::take(&mut sessions.open) {
            scope.end();
            sessions.closed.insert(name);
        }
    }

    /// The token of `scope` for `session`. A turn that is not running falls
    /// back to the session, and so does one that was cancelled: the hooks
    /// that wrap a cancelled turn up (the `tool.result` of the call it cut,
    /// `turn.complete`) still run, and only those in flight hear the cancel.
    /// A session the VM never heard of falls back to the VM. A session that
    /// closed gets a token that has ended. `Callback` has no token of its
    /// own here: a callback's is made from this one.
    pub fn token(&self, scope: Scope, session: Option<&str>) -> CancellationToken {
        let sessions = lock(&self.sessions);
        if scope != Scope::Plugin && session.is_some_and(|name| sessions.closed.contains(name)) {
            let ended = CancellationToken::new();
            ended.cancel();
            return ended;
        }
        let known = session.and_then(|session| sessions.open.get(session));
        match (scope, known) {
            (Scope::Plugin, _) | (_, None) => self.vm.clone(),
            (Scope::Session, Some(known)) => known.token.clone(),
            (Scope::Turn | Scope::Callback, Some(known)) => known
                .turn
                .as_ref()
                .filter(|turn| !turn.is_cancelled())
                .cloned()
                .unwrap_or_else(|| known.token.clone()),
        }
    }

    /// A token for one callback of `session`. One that the turn waits for
    /// (an active hook) ends with the turn; one that runs off the turn path
    /// ends with the session.
    pub fn callback_token(&self, session: Option<&str>, in_turn: bool) -> CancellationToken {
        let scope = if in_turn { Scope::Turn } else { Scope::Session };
        self.token(scope, session).child_token()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turn_ends_its_callbacks_and_leaves_the_session() {
        let scopes = Scopes::new();
        scopes.open_session("s", None);
        scopes.begin_turn("s", &CancellationToken::new());
        let active = scopes.callback_token(Some("s"), true);
        let passive = scopes.callback_token(Some("s"), false);
        scopes.end_turn("s");
        assert!(active.is_cancelled());
        assert!(!passive.is_cancelled());
        scopes.close_session("s");
        assert!(passive.is_cancelled());
    }

    /// Ctrl-C cancels the turn's token, and with it the turn scope: the
    /// hooks in flight hear of it before the turn ends (plugins 8.6).
    #[test]
    fn cancelling_the_turn_ends_its_scope() {
        let scopes = Scopes::new();
        scopes.open_session("s", None);
        let cancel = CancellationToken::new();
        scopes.begin_turn("s", &cancel);
        let active = scopes.callback_token(Some("s"), true);
        let passive = scopes.callback_token(Some("s"), false);
        cancel.cancel();
        assert!(active.is_cancelled());
        assert!(!passive.is_cancelled());
        // The hooks that wrap the cancelled turn up still run.
        assert!(!scopes.callback_token(Some("s"), true).is_cancelled());
    }

    #[test]
    fn closing_a_parent_ends_its_children_and_a_parents_turn_does_not() {
        let scopes = Scopes::new();
        scopes.open_session("parent", None);
        scopes.open_session("child", Some("parent"));
        scopes.begin_turn("parent", &CancellationToken::new());
        scopes.begin_turn("child", &CancellationToken::new());
        let child_turn = scopes.token(Scope::Turn, Some("child"));
        scopes.end_turn("parent");
        assert!(!child_turn.is_cancelled());
        let child_session = scopes.token(Scope::Session, Some("child"));
        scopes.close_session("parent");
        assert!(child_turn.is_cancelled() && child_session.is_cancelled());
        // A session the VM never heard of hangs off the VM.
        let stray = scopes.token(Scope::Session, Some("stray"));
        assert!(!stray.is_cancelled());
        scopes.end_all();
        assert!(stray.is_cancelled());
    }

    /// Regression: a session that closed fell back to the VM's scope, so a
    /// late event of a finished child ran handlers nothing would cancel.
    #[test]
    fn work_for_a_closed_session_never_starts() {
        let scopes = Scopes::new();
        scopes.open_session("parent", None);
        scopes.open_session("child", Some("parent"));
        scopes.close_session("child");
        assert!(scopes.callback_token(Some("child"), false).is_cancelled());
        assert!(scopes.callback_token(Some("child"), true).is_cancelled());
        assert!(!scopes.callback_token(Some("parent"), false).is_cancelled());
        // Its children went with it.
        scopes.open_session("grandchild", Some("parent"));
        scopes.close_session("parent");
        assert!(
            scopes
                .callback_token(Some("grandchild"), false)
                .is_cancelled()
        );
        // A session that opens again is live again.
        scopes.open_session("child", None);
        assert!(!scopes.callback_token(Some("child"), false).is_cancelled());
    }

    #[test]
    fn a_new_turn_ends_one_left_open() {
        let scopes = Scopes::new();
        scopes.begin_turn("s", &CancellationToken::new());
        let first = scopes.token(Scope::Turn, Some("s"));
        scopes.begin_turn("s", &CancellationToken::new());
        assert!(first.is_cancelled());
        assert!(!scopes.token(Scope::Turn, Some("s")).is_cancelled());
    }
}
