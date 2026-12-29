//! Questions for the user (plugins A8): workspace trust, plugin grants,
//! `rb.ask`, MCP elicitation, the model's `ask` tool.
//!
//! A question belongs to a top-level session, whose clients are shown it: a
//! child agent's question goes to the session at the top of its tree. The
//! daemon keeps it until a client answers or its session closes, and an
//! attach is answered with every question still waiting, so a client that
//! restarts shows them again. Two sessions that need the same answer (the
//! same workspace to trust, the same grant of the same plugin) share one
//! question.
//!
//! A session whose client set `on_ask` in `SetRunOptions` has nobody to
//! ask: its questions are answered with their default at once, and a policy
//! answer records nothing. A `rb.ask` also takes its default when no client
//! is attached.

use crate::bus::SessionBus;
use crate::*;
use rb_schema::question::{Answer, AskItem, Question, QuestionKind, QuestionOption};
use std::collections::{HashMap, HashSet};
use tokio::sync::oneshot;

/// The options of a trust question.
pub(crate) const TRUST: &str = "trust";
/// The options of a grant question.
pub(crate) const APPROVE: &str = "approve";
pub(crate) const REFUSE: &str = "refuse";
/// "Not now": the default of trust and grant questions. Nothing is
/// recorded, and the next session asks again.
pub(crate) const SKIP: &str = "skip";
/// The options of the model's `ask` question: send the answers, or decline
/// to answer. `decline` is the default, so a card the user dismisses declines.
pub(crate) const SUBMIT: &str = "submit";
pub(crate) const DECLINE: &str = "decline";

/// What happens with the answer.
pub(crate) enum OnAnswer {
    /// Someone waits for it: a `rb.ask`, an MCP server.
    Reply(oneshot::Sender<Answer>),
    /// The engine records the trust and reloads the sessions.
    Trust,
    /// The engine records the grants and reloads the sessions.
    Grant(crate::plugin_questions::GrantAsk),
}

/// A question to raise.
pub(crate) struct Ask {
    /// The session that asks: a top-level session or a child agent's.
    pub session_id: String,
    pub kind: QuestionKind,
    pub title: String,
    pub body: String,
    pub options: Vec<QuestionOption>,
    pub default: String,
    pub source: Option<String>,
    pub fields: Vec<rb_schema::question::QuestionField>,
    pub url: Option<String>,
    /// The structured questions of a question of kind `model`.
    pub items: Vec<AskItem>,
    /// Questions with the same key are one question.
    pub key: Option<String>,
    /// Take the default at once when no client is attached.
    pub needs_client: bool,
    pub on_answer: OnAnswer,
}

struct Route {
    /// The bus of the session at the top of the tree.
    bus: Arc<SessionBus>,
    top: String,
}

struct Pending {
    question: Question,
    /// The top-level sessions that wait for it.
    tops: Vec<String>,
    key: Option<String>,
    on_answer: OnAnswer,
}

#[derive(Default)]
struct Inner {
    next: u64,
    pending: Vec<Pending>,
    routes: HashMap<String, Route>,
    /// Top-level sessions with nobody to ask.
    headless: HashSet<String>,
}

/// Every question waiting, and where each session's go.
#[derive(Default)]
pub(crate) struct Questions {
    inner: std::sync::Mutex<Inner>,
}

/// A question taken out by its answer, for the engine to act on.
pub(crate) struct Taken {
    pub question: Question,
    pub tops: Vec<String>,
    pub on_answer: OnAnswer,
    pub answer: Answer,
}

impl Questions {
    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Questions of top-level session `session_id` go to `bus`.
    pub(crate) fn route(&self, session_id: &str, bus: Arc<SessionBus>) {
        self.inner().routes.insert(
            session_id.to_string(),
            Route {
                bus,
                top: session_id.to_string(),
            },
        );
    }

    /// Questions of child agent `child` go where `parent`'s go.
    pub(crate) fn route_child(&self, child: &str, parent: &str) {
        let mut inner = self.inner();
        if let Some(route) = inner.routes.get(parent) {
            let route = Route {
                bus: route.bus.clone(),
                top: route.top.clone(),
            };
            inner.routes.insert(child.to_string(), route);
        }
    }

    /// Whether `session_id`'s tree has nobody to ask. When it has none, the
    /// questions waiting for it are answered with their default.
    pub(crate) fn set_headless(&self, session_id: &str, headless: bool) -> Vec<Taken> {
        let mut inner = self.inner();
        let Some(top) = inner.routes.get(session_id).map(|r| r.top.clone()) else {
            return Vec::new();
        };
        if !headless {
            inner.headless.remove(&top);
            return Vec::new();
        }
        inner.headless.insert(top.clone());
        let waiting: Vec<String> = inner
            .pending
            .iter()
            .filter(|p| p.tops.contains(&top))
            .map(|p| p.question.id.clone())
            .collect();
        drop(inner);
        waiting
            .into_iter()
            .filter_map(|id| self.settle_default(&id, &top))
            .collect()
    }

    /// `session_id` closed. A question only it waited for goes, answered
    /// with its default; one other sessions wait for stays.
    pub(crate) fn forget(&self, session_id: &str) -> Vec<Taken> {
        let mut inner = self.inner();
        let Some(route) = inner.routes.remove(session_id) else {
            return Vec::new();
        };
        if route.top != session_id {
            return Vec::new();
        }
        inner.routes.retain(|_, r| r.top != session_id);
        inner.headless.remove(session_id);
        let waiting: Vec<String> = inner
            .pending
            .iter()
            .filter(|p| p.tops.iter().any(|t| t == session_id))
            .map(|p| p.question.id.clone())
            .collect();
        drop(inner);
        waiting
            .into_iter()
            .filter_map(|id| self.settle_default(&id, session_id))
            .collect()
    }

    /// Take `top` off question `id`, and the question out with its default
    /// when no other session waits for it.
    fn settle_default(&self, id: &str, top: &str) -> Option<Taken> {
        let mut inner = self.inner();
        let index = inner.pending.iter().position(|p| p.question.id == id)?;
        let pending = &mut inner.pending[index];
        pending.tops.retain(|t| t != top);
        if !pending.tops.is_empty() {
            return None;
        }
        let pending = inner.pending.remove(index);
        let answer = Answer {
            choice: pending.question.default.clone(),
            values: None,
        };
        Some(Taken {
            question: pending.question,
            tops: vec![top.to_string()],
            on_answer: pending.on_answer,
            answer,
        })
    }

    /// Raise `ask`. Returns the question the session's clients are shown,
    /// or `None` when it was answered with its default at once. A question
    /// with the key of one that waits joins it.
    pub(crate) fn ask(&self, ask: Ask) -> Result<Question, Box<Taken>> {
        let mut inner = self.inner();
        let route = inner
            .routes
            .get(&ask.session_id)
            .map(|r| (r.top.clone(), r.bus.clone()));
        let (top, bus) = match route {
            Some(route) => route,
            None => {
                drop(inner);
                return Err(Box::new(policy_answer(ask, None)));
            }
        };
        let nobody = inner.headless.contains(&top) || (ask.needs_client && bus.writer_count() == 0);
        if nobody {
            drop(inner);
            return Err(Box::new(policy_answer(ask, Some(top))));
        }
        if let Some(key) = &ask.key
            && let Some(pending) = inner
                .pending
                .iter_mut()
                .find(|p| p.key.as_deref() == Some(key.as_str()))
        {
            if !pending.tops.contains(&top) {
                pending.tops.push(top.clone());
            }
            let mut question = pending.question.clone();
            question.session_id = Some(top);
            drop(inner);
            bus.send(ServerEvent::Question {
                question: question.clone(),
            });
            return Ok(question);
        }
        inner.next += 1;
        let question = Question {
            id: format!("q-{}", inner.next),
            session_id: Some(top.clone()),
            kind: ask.kind,
            title: ask.title,
            body: ask.body,
            options: ask.options,
            default: ask.default,
            source: ask.source,
            fields: ask.fields,
            url: ask.url,
            items: ask.items,
        };
        inner.pending.push(Pending {
            question: question.clone(),
            tops: vec![top],
            key: ask.key,
            on_answer: ask.on_answer,
        });
        drop(inner);
        bus.send(ServerEvent::Question {
            question: question.clone(),
        });
        Ok(question)
    }

    /// The questions top-level session `session_id`'s clients are shown, as
    /// the events that show them, oldest first.
    pub(crate) fn pending_events(&self, session_id: &str) -> Vec<ServerEvent> {
        self.inner()
            .pending
            .iter()
            .filter(|p| p.tops.iter().any(|t| t == session_id))
            .map(|p| {
                let mut question = p.question.clone();
                question.session_id = Some(session_id.to_string());
                ServerEvent::Question { question }
            })
            .collect()
    }

    /// The top-level sessions question `id` waits for.
    pub(crate) fn sessions_of(&self, id: &str) -> Vec<String> {
        self.inner()
            .pending
            .iter()
            .find(|p| p.question.id == id)
            .map(|p| p.tops.clone())
            .unwrap_or_default()
    }

    /// The question `id`, while it waits.
    pub(crate) fn get(&self, id: &str) -> Option<Question> {
        self.inner()
            .pending
            .iter()
            .find(|p| p.question.id == id)
            .map(|p| p.question.clone())
    }

    /// Take question `id` out with `answer`, after checking the answer
    /// fits it.
    pub(crate) fn take(&self, id: &str, answer: Answer) -> Result<Taken> {
        let mut inner = self.inner();
        let index = inner
            .pending
            .iter()
            .position(|p| p.question.id == id)
            .ok_or_else(|| anyhow!("question {id} is not waiting: it was answered or withdrawn"))?;
        let question = &inner.pending[index].question;
        let option = question.option(&answer.choice).ok_or_else(|| {
            anyhow!(
                "question {id} has no option {:?}: it has {}",
                answer.choice,
                question
                    .options
                    .iter()
                    .map(|o| o.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
        let answer = Answer {
            values: if option.submits {
                Some(answer.values.unwrap_or_default())
            } else {
                None
            },
            choice: answer.choice,
        };
        if option.submits {
            if question.kind == QuestionKind::Model {
                check_model_answers(&question.items, answer.values.as_ref())?;
            } else {
                check_values(question, answer.values.as_ref())?;
            }
        }
        let pending = inner.pending.remove(index);
        Ok(Taken {
            question: pending.question,
            tops: pending.tops,
            on_answer: pending.on_answer,
            answer,
        })
    }

    /// Take out the question with key `key`, which no longer needs an
    /// answer: what it asked was settled another way.
    pub(crate) fn withdraw(&self, key: &str) -> Option<Taken> {
        self.withdraw_where(|p| p.key.as_deref() == Some(key))
    }

    /// Take out question `id`: its asker stopped waiting.
    pub(crate) fn withdraw_id(&self, id: &str) -> Option<Taken> {
        self.withdraw_where(|p| p.question.id == id)
    }

    fn withdraw_where(&self, matches: impl Fn(&Pending) -> bool) -> Option<Taken> {
        let mut inner = self.inner();
        let index = inner.pending.iter().position(matches)?;
        let pending = inner.pending.remove(index);
        let answer = Answer {
            choice: pending.question.default.clone(),
            values: None,
        };
        Some(Taken {
            question: pending.question,
            tops: pending.tops,
            on_answer: pending.on_answer,
            answer,
        })
    }

    /// Tell the clients of `taken`'s sessions that it went unanswered.
    pub(crate) fn announce_withdrawn(&self, taken: &Taken) {
        for (bus, top) in self.buses(&taken.tops).iter().zip(&taken.tops) {
            bus.send(ServerEvent::QuestionClosed {
                id: taken.question.id.clone(),
                session_id: Some(top.clone()),
                choice: None,
            });
        }
    }

    /// The buses of `tops`, to tell their clients a question closed.
    fn buses(&self, tops: &[String]) -> Vec<Arc<SessionBus>> {
        let inner = self.inner();
        tops.iter()
            .filter_map(|top| inner.routes.get(top).map(|r| r.bus.clone()))
            .collect()
    }

    /// Tell the clients of `taken`'s sessions that it closed.
    pub(crate) fn announce_closed(&self, taken: &Taken) {
        self.announce_closed_as(&taken.question.id, &taken.tops, &taken.answer.choice);
    }

    /// Tell the clients of the sessions `tops` that question `id` closed with
    /// `choice`.
    pub(crate) fn announce_closed_as(&self, id: &str, tops: &[String], choice: &str) {
        for (bus, top) in self.buses(tops).iter().zip(tops) {
            bus.send(ServerEvent::QuestionClosed {
                id: id.to_string(),
                session_id: Some(top.clone()),
                choice: Some(choice.to_string()),
            });
        }
    }
}

/// Check the values of a form against its fields: every required field
/// set, every value of its field's type and range, no value for a field the
/// form does not have.
fn check_values(
    question: &Question,
    values: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Result<()> {
    use rb_schema::question::FieldKind;
    use serde_json::Value;
    let empty = serde_json::Map::new();
    let values = values.unwrap_or(&empty);
    for name in values.keys() {
        if !question.fields.iter().any(|f| &f.name == name) {
            return Err(anyhow!("the form has no field {name:?}"));
        }
    }
    for field in &question.fields {
        let Some(value) = values.get(&field.name).filter(|v| !v.is_null()) else {
            if field.required {
                return Err(anyhow!("{} is required", field.name));
            }
            continue;
        };
        let fits = match (&field.kind, value) {
            (
                FieldKind::String {
                    min_length,
                    max_length,
                    ..
                },
                Value::String(text),
            ) => {
                let len = text.chars().count() as u64;
                min_length.is_none_or(|min| len >= min) && max_length.is_none_or(|max| len <= max)
            }
            (FieldKind::Number { minimum, maximum }, Value::Number(n)) => {
                n.as_f64().is_some_and(|n| {
                    minimum.is_none_or(|min| n >= min) && maximum.is_none_or(|max| n <= max)
                })
            }
            (FieldKind::Integer { minimum, maximum }, Value::Number(n)) => {
                n.as_i64().is_some_and(|n| {
                    minimum.is_none_or(|min| n >= min) && maximum.is_none_or(|max| n <= max)
                })
            }
            (FieldKind::Boolean, Value::Bool(_)) => true,
            (FieldKind::Choice { values, .. }, Value::String(text)) => values.contains(text),
            _ => false,
        };
        if !fits {
            return Err(anyhow!("{} does not take {value}", field.name));
        }
    }
    Ok(())
}

/// Check the `answers` of a question of kind `model` against its items: one
/// entry per item, in order, each of its item's type. A label must be one
/// the item offers, or the Other choice (`answer` `"Other"`, its text in
/// `other`) when the item takes one. A `note` may go with any answer.
fn check_model_answers(
    items: &[AskItem],
    values: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Result<()> {
    use rb_schema::question::{AskType, OTHER};
    use serde_json::Value;
    let Some(values) = values else {
        return Err(anyhow!("the answer needs values with an `answers` list"));
    };
    let invalid = "`answers` must be a list with one entry per question";
    let Some(Value::Array(answers)) = values.get("answers") else {
        return Err(anyhow!(invalid));
    };
    if answers.len() != items.len() {
        return Err(anyhow!(
            "`answers` must hold one entry per question: {} for {}",
            answers.len(),
            items.len()
        ));
    }
    for (at, (item, entry)) in items.iter().zip(answers).enumerate() {
        let header = &item.header;
        let entry = entry
            .as_object()
            .ok_or_else(|| anyhow!("answer {at} ({header}) must be an object with an `answer`"))?;
        let text = |name: &str| -> Result<Option<&str>> {
            match entry.get(name) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(text)) => Ok(Some(text.as_str())),
                Some(_) => Err(anyhow!("answer {at} ({header}): `{name}` must be text")),
            }
        };
        let other = text("other")?;
        text("note")?;
        let answer = entry
            .get("answer")
            .filter(|v| !v.is_null())
            .ok_or_else(|| anyhow!("answer {at} ({header}) has no `answer`"))?;
        let labels = || {
            item.options
                .iter()
                .map(|o| o.label.as_str())
                .collect::<Vec<_>>()
        };
        let takes = || {
            if item.allow_other {
                format!("{}, {OTHER}", labels().join(", "))
            } else {
                labels().join(", ")
            }
        };
        // The Other choice is one answer among the options' labels, with its
        // text beside it.
        let other_text = || -> Result<()> {
            if other.is_some_and(|text| !text.trim().is_empty()) {
                Ok(())
            } else {
                Err(anyhow!(
                    "answer {at} ({header}): the Other choice needs its text in `other`"
                ))
            }
        };
        let check_label = |label: &str| -> Result<()> {
            if item.options.iter().any(|option| option.label == label) {
                Ok(())
            } else if item.allow_other && label == OTHER {
                other_text()
            } else {
                Err(anyhow!(
                    "answer {at} ({header}): {label:?} is not one of: {}",
                    takes()
                ))
            }
        };
        match item.kind {
            AskType::Select => match answer {
                Value::String(label) => check_label(label)?,
                _ => {
                    return Err(anyhow!(
                        "answer {at} ({header}) must be one of: {}",
                        takes()
                    ));
                }
            },
            AskType::Multi => {
                let Value::Array(chosen) = answer else {
                    return Err(anyhow!(
                        "answer {at} ({header}) must be a list of: {}",
                        takes()
                    ));
                };
                if chosen.is_empty() {
                    return Err(anyhow!("answer {at} ({header}) must pick at least one"));
                }
                let mut seen = HashSet::new();
                for value in chosen {
                    let Value::String(label) = value else {
                        return Err(anyhow!(
                            "answer {at} ({header}) must be a list of: {}",
                            takes()
                        ));
                    };
                    if !seen.insert(label.clone()) {
                        return Err(anyhow!("answer {at} ({header}): {label:?} is picked twice"));
                    }
                    check_label(label)?;
                }
            }
            AskType::Confirm => {
                if !matches!(answer, Value::Bool(_)) {
                    return Err(anyhow!("answer {at} ({header}) must be true or false"));
                }
            }
            AskType::Text => match answer {
                Value::String(text) if !text.trim().is_empty() => {}
                Value::String(_) => return Err(anyhow!("answer {at} ({header}) is empty")),
                _ => return Err(anyhow!("answer {at} ({header}) must be text")),
            },
        }
    }
    Ok(())
}

/// The answer a question gets when nobody can give one: its default. A
/// waiting asker is told at once.
fn policy_answer(ask: Ask, top: Option<String>) -> Taken {
    let answer = Answer {
        choice: ask.default.clone(),
        values: None,
    };
    let question = Question {
        id: String::new(),
        session_id: top.clone(),
        kind: ask.kind,
        title: ask.title,
        body: ask.body,
        options: ask.options,
        default: ask.default,
        source: ask.source,
        fields: ask.fields,
        url: ask.url,
        items: ask.items,
    };
    Taken {
        question,
        tops: top.into_iter().collect(),
        on_answer: ask.on_answer,
        answer,
    }
}

impl Engine {
    /// Raise a question. A question answered at once by policy is settled
    /// here.
    pub(crate) fn raise_question(&self, ask: Ask) -> Option<Question> {
        match self.questions.ask(ask) {
            Ok(question) => Some(question),
            Err(taken) => {
                self.settle_by_policy(*taken);
                None
            }
        }
    }

    /// Answer `ClientRequest::Answer`: take the question out, act on it and
    /// tell every client it closed. What the answer decides is on disk by
    /// the time they hear: a client that leaves on `QuestionClosed`, as a
    /// headless run does, finds the grant or the trust recorded.
    pub async fn answer_question(
        &self,
        id: &str,
        choice: String,
        values: Option<serde_json::Map<String, serde_json::Value>>,
    ) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        let taken = self.questions.take(id, Answer { choice, values })?;
        self.settle_by_user(taken).await;
        Ok(Vec::new())
    }

    /// The questions waiting for `session_id`'s clients, for an attach.
    pub fn question_events(&self, session_id: &str) -> Vec<ServerEvent> {
        self.questions.pending_events(session_id)
    }

    /// Question `id`, while it waits.
    pub fn question(&self, id: &str) -> Option<Question> {
        self.questions.get(id)
    }

    /// The sessions whose clients question `id` waits for: one, or several
    /// that need the same answer.
    pub fn question_sessions(&self, id: &str) -> Vec<String> {
        self.questions.sessions_of(id)
    }

    /// Mark `session_id`'s tree as having nobody to ask, or somebody again,
    /// and answer what waits for it with the defaults.
    pub(crate) fn set_questions_headless(&self, session_id: &str, headless: bool) {
        for taken in self.questions.set_headless(session_id, headless) {
            self.questions.announce_closed(&taken);
            self.settle_by_policy(taken);
        }
    }

    /// `session_id` closed: what only it waited for is answered with the
    /// defaults.
    pub(crate) fn forget_questions(&self, session_id: &str) {
        for taken in self.questions.forget(session_id) {
            self.settle_by_policy(taken);
        }
    }

    /// Settle a question nobody could answer: a waiting asker gets the
    /// default, and nothing is recorded.
    fn settle_by_policy(&self, taken: Taken) {
        if let OnAnswer::Reply(tx) = taken.on_answer {
            let _ = tx.send(taken.answer);
        }
    }

    /// Settle a question the user answered, and announce that it closed once
    /// the decision is recorded. The reload a decision causes comes after the
    /// announcement: it can take a while and nothing waits on it.
    async fn settle_by_user(&self, taken: Taken) {
        let Taken {
            question,
            tops,
            on_answer,
            answer,
        } = taken;
        // Once, however many sessions share the question.
        let announced = std::sync::atomic::AtomicBool::new(false);
        let closed = || {
            if !announced.swap(true, std::sync::atomic::Ordering::SeqCst) {
                self.questions
                    .announce_closed_as(&question.id, &tops, &answer.choice)
            }
        };
        match on_answer {
            OnAnswer::Reply(tx) => {
                closed();
                let _ = tx.send(answer);
            }
            OnAnswer::Trust => {
                if answer.choice == TRUST {
                    for top in &tops {
                        self.answered_trust(top, &closed).await;
                    }
                }
                closed();
            }
            OnAnswer::Grant(ask) => {
                self.answered_grant(&question, &ask, &answer.choice, &tops, &closed)
                    .await;
            }
        }
    }

    /// The user trusted the workspace of `session_id`: record it and reload
    /// the session, telling its clients.
    async fn answered_trust(&self, session_id: &str, closed: &impl Fn()) {
        let trusted = self.trust_project(session_id).await;
        closed();
        match trusted {
            Ok(events) => self.tell_session(session_id, events).await,
            Err(error) => {
                self.tell_session(
                    session_id,
                    vec![ServerEvent::Error {
                        message: format!("trust: {error}"),
                        code: None,
                    }],
                )
                .await
            }
        }
    }

    /// Send `events` to every client of `session_id`.
    pub(crate) async fn tell_session(&self, session_id: &str, events: Vec<ServerEvent>) {
        if let Some(bus) = self.get_bus(session_id).await {
            for event in events {
                bus.send(event);
            }
        }
    }
}

/// `rb.ask` reaches the engine's questions through the scripting layer's
/// seam: a plugin question is one of kind `plugin` that needs a client.
impl rb_script::script::api::ask::PluginQuestions for Questions {
    fn raise(
        &self,
        question: rb_script::script::api::ask::PluginQuestion,
    ) -> std::result::Result<(String, oneshot::Receiver<Answer>), String> {
        let (tx, rx) = oneshot::channel();
        match Questions::ask(
            self,
            Ask {
                session_id: question.session_id,
                kind: QuestionKind::Plugin,
                title: question.title,
                body: question.body,
                options: question.options,
                default: question.default,
                source: question.source,
                fields: question.fields,
                url: None,
                items: Vec::new(),
                key: None,
                needs_client: true,
                on_answer: OnAnswer::Reply(tx),
            },
        ) {
            Ok(raised) => Ok((raised.id, rx)),
            Err(taken) => Err(taken.answer.choice),
        }
    }

    fn withdraw(&self, id: &str) {
        if let Some(taken) = self.withdraw_id(id) {
            self.announce_withdrawn(&taken);
        }
    }
}

/// How a session's MCP servers ask its user: a question of kind
/// `elicitation` for the session's clients.
pub(crate) struct SessionElicitor {
    pub questions: Arc<Questions>,
    pub session_id: String,
}

/// Takes a question off the clients' screens when its asker stops waiting
/// without an answer.
pub(crate) struct WithdrawOnDrop {
    pub questions: Arc<Questions>,
    pub id: Option<String>,
}

impl Drop for WithdrawOnDrop {
    fn drop(&mut self) {
        if let Some(id) = self.id.take()
            && let Some(taken) = self.questions.withdraw_id(&id)
        {
            self.questions.announce_withdrawn(&taken);
        }
    }
}

#[async_trait::async_trait]
impl rb_mcp::Elicitor for SessionElicitor {
    async fn elicit(&self, request: rb_mcp::ElicitationRequest) -> rb_mcp::ElicitationAnswer {
        use rb_mcp::ElicitationAnswer;
        let (tx, rx) = oneshot::channel();
        let accept = match &request.url {
            // The terminal shows the address and opens nothing.
            Some(_) => QuestionOption::new("accept", "Open the page myself"),
            None => QuestionOption {
                submits: true,
                ..QuestionOption::new("accept", "Submit")
            },
        };
        let mut body = request.message.clone();
        if let Some(url) = &request.url {
            body.push_str(&format!("\n\nIt asks you to open {url}"));
        }
        let raised = self.questions.ask(Ask {
            session_id: self.session_id.clone(),
            kind: QuestionKind::Elicitation,
            title: format!("The MCP server {} asks for input", request.server),
            body,
            options: vec![
                accept,
                QuestionOption::new("decline", "Decline"),
                QuestionOption::new("cancel", "Cancel"),
            ],
            // What the MCP spec calls a dismissal: Esc, or nobody answered.
            default: "cancel".to_string(),
            source: Some(format!("mcp:{}", request.server)),
            fields: request.fields,
            url: request.url,
            items: Vec::new(),
            key: None,
            needs_client: true,
            on_answer: OnAnswer::Reply(tx),
        });
        let answer = match raised {
            Err(_) => return ElicitationAnswer::Unasked,
            Ok(question) => {
                let mut guard = WithdrawOnDrop {
                    questions: self.questions.clone(),
                    id: Some(question.id),
                };
                let answer = rx.await;
                guard.id = None;
                match answer {
                    Ok(answer) => answer,
                    Err(_) => return ElicitationAnswer::Cancel,
                }
            }
        };
        match answer.choice.as_str() {
            "accept" => ElicitationAnswer::Accept(answer.values.unwrap_or_default()),
            "cancel" => ElicitationAnswer::Cancel,
            _ => ElicitationAnswer::Decline,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_mcp::{ElicitationAnswer, ElicitationRequest, Elicitor};
    use rb_schema::question::{FieldKind, QuestionField};
    use serde_json::json;

    /// Questions routed to a session whose bus has one client.
    fn routed() -> (
        Arc<Questions>,
        tokio::sync::mpsc::UnboundedReceiver<Arc<rb_ipc::ServerMessage>>,
    ) {
        let questions = Arc::new(Questions::default());
        let bus = Arc::new(SessionBus::new("s1"));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        bus.attach(tx);
        questions.route("s1", bus);
        (questions, rx)
    }

    fn form() -> ElicitationRequest {
        ElicitationRequest {
            server: "github".to_string(),
            message: "Which repository?".to_string(),
            url: None,
            fields: vec![QuestionField {
                name: "name".to_string(),
                title: None,
                description: None,
                kind: FieldKind::String {
                    format: None,
                    min_length: Some(1),
                    max_length: None,
                },
                required: true,
                default: None,
            }],
        }
    }

    async fn waiting(questions: &Questions) -> Question {
        for _ in 0..200 {
            if let Some(ServerEvent::Question { question }) = questions.pending_events("s1").pop() {
                return question;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("nothing asked");
    }

    fn reply(taken: Taken) {
        match taken.on_answer {
            OnAnswer::Reply(tx) => tx.send(taken.answer).unwrap(),
            _ => panic!("an elicitation waits for its reply"),
        }
    }

    #[tokio::test]
    async fn a_servers_form_is_a_question_and_its_values_the_answer() {
        let (questions, _client) = routed();
        let elicitor = SessionElicitor {
            questions: questions.clone(),
            session_id: "s1".to_string(),
        };
        let asking = tokio::spawn(async move { elicitor.elicit(form()).await });
        let question = waiting(&questions).await;
        assert_eq!(question.kind, QuestionKind::Elicitation);
        assert_eq!(question.source.as_deref(), Some("mcp:github"));
        assert!(question.option("accept").unwrap().submits);
        assert_eq!(question.default, "cancel", "Esc cancels");

        let empty = serde_json::Map::new();
        let missing = questions
            .take(
                &question.id,
                Answer {
                    choice: "accept".to_string(),
                    values: Some(empty),
                },
            )
            .err()
            .expect("a required field is missing");
        assert!(
            missing.to_string().contains("name is required"),
            "{missing}"
        );
        let wrong = questions
            .take(
                &question.id,
                Answer {
                    choice: "accept".to_string(),
                    values: Some(json!({ "name": 7 }).as_object().unwrap().clone()),
                },
            )
            .err()
            .expect("a number where text goes");
        assert!(wrong.to_string().contains("does not take"), "{wrong}");

        let values = json!({ "name": "rustbucket" }).as_object().unwrap().clone();
        reply(
            questions
                .take(
                    &question.id,
                    Answer {
                        choice: "accept".to_string(),
                        values: Some(values.clone()),
                    },
                )
                .expect("fits"),
        );
        assert_eq!(asking.await.unwrap(), ElicitationAnswer::Accept(values));
    }

    #[tokio::test]
    async fn declining_or_cancelling_reaches_the_server_as_such() {
        for (choice, expected) in [
            ("decline", ElicitationAnswer::Decline),
            ("cancel", ElicitationAnswer::Cancel),
        ] {
            let (questions, _client) = routed();
            let elicitor = SessionElicitor {
                questions: questions.clone(),
                session_id: "s1".to_string(),
            };
            let asking = tokio::spawn(async move { elicitor.elicit(form()).await });
            let question = waiting(&questions).await;
            reply(
                questions
                    .take(
                        &question.id,
                        Answer {
                            choice: choice.to_string(),
                            values: None,
                        },
                    )
                    .unwrap(),
            );
            assert_eq!(asking.await.unwrap(), expected);
        }
    }

    /// Regression: Esc answered `decline`, and the URL card offered to open
    /// a page the terminal never opens.
    #[tokio::test]
    async fn the_default_cancels_and_a_url_card_says_the_user_opens_it() {
        let (questions, _client) = routed();
        let elicitor = SessionElicitor {
            questions: questions.clone(),
            session_id: "s1".to_string(),
        };
        let request = ElicitationRequest {
            url: Some("https://example.org/sign-in".to_string()),
            fields: Vec::new(),
            ..form()
        };
        let asking = tokio::spawn(async move { elicitor.elicit(request).await });
        let question = waiting(&questions).await;
        assert_eq!(
            question.option("accept").unwrap().label,
            "Open the page myself"
        );
        assert_eq!(question.url.as_deref(), Some("https://example.org/sign-in"));
        let taken = questions
            .take(
                &question.id,
                Answer {
                    choice: question.default.clone(),
                    values: None,
                },
            )
            .unwrap();
        reply(taken);
        assert_eq!(asking.await.unwrap(), ElicitationAnswer::Cancel);
    }

    #[tokio::test]
    async fn with_no_client_the_server_is_declined_at_once() {
        let questions = Arc::new(Questions::default());
        questions.route("s1", Arc::new(SessionBus::new("s1")));
        let elicitor = SessionElicitor {
            questions: questions.clone(),
            session_id: "s1".to_string(),
        };
        assert_eq!(elicitor.elicit(form()).await, ElicitationAnswer::Unasked);
        assert!(questions.pending_events("s1").is_empty());
    }

    #[tokio::test]
    async fn a_server_that_stops_waiting_takes_its_question_off_the_screen() {
        let (questions, mut client) = routed();
        let elicitor = SessionElicitor {
            questions: questions.clone(),
            session_id: "s1".to_string(),
        };
        let asking = tokio::spawn(async move { elicitor.elicit(form()).await });
        let question = waiting(&questions).await;
        asking.abort();
        let _ = asking.await;
        assert!(questions.pending_events("s1").is_empty());
        let mut closed = false;
        while let Ok(message) = client.try_recv() {
            closed |= message.to_server_events().iter().any(|event| {
                matches!(event, ServerEvent::QuestionClosed { id, choice: None, .. } if *id == question.id)
            });
        }
        assert!(closed, "the client was told");
    }
}
