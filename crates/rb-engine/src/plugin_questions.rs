//! The questions a session's plugin set raises (plugins 3.4, 6.2): trust in
//! the workspace whose project code waits, and the grants plugins declared
//! that the user has not decided.
//!
//! Neither blocks the session. It opens without the project code and with
//! the plugins short of the authority, and an answer reloads it. "Not now",
//! the default, records nothing: the next session asks again. A run with
//! nobody to ask takes the default.

use crate::config::grants::{GrantRecord, GrantStore, manifest_hash};
use crate::plugins::TrustState;
use crate::questions::{APPROVE, Ask, OnAnswer, REFUSE, SKIP, TRUST};
use crate::*;
use rb_schema::plugin::{GrantKind, GrantStatus, PluginOrigin};
use rb_schema::question::{Question, QuestionKind, QuestionOption};
use std::collections::BTreeMap;

/// The longest replacement text a grant question shows in full.
const SHOWN_TEXT_BYTES: usize = 4_000;

/// What a grant question asks for one plugin, so the answer can be recorded.
pub(crate) struct GrantAsk {
    pub root: String,
    pub name: String,
    pub version: String,
    pub manifest_hash: String,
    pub grants: Vec<(GrantKind, Option<String>)>,
    /// For `prompt_replace`: the hash and text of each replacement file now.
    pub files: BTreeMap<String, (String, String)>,
}

impl Engine {
    /// Raise the trust question and the grant questions `plugins` calls for
    /// in `session_id`. Returns the questions raised or joined, for the
    /// reply to a client that is not attached yet. A trust question the
    /// set no longer needs is withdrawn.
    pub(crate) fn raise_plugin_questions(
        &self,
        session_id: &str,
        plugins: &SessionPlugins,
    ) -> Vec<Question> {
        let mut raised = Vec::new();
        let trust = &plugins.trust;
        let trust_key = format!("trust:{}", trust.root().display());
        match trust.state() {
            TrustState::Untrusted | TrustState::Changed if !plugins.run.trust => {
                let changed = trust.state() == TrustState::Changed;
                let ask = Ask {
                    session_id: session_id.to_string(),
                    kind: QuestionKind::Trust,
                    title: format!("Trust the workspace {}?", trust.root().display()),
                    body: trust_body(trust.items(), changed),
                    options: vec![
                        QuestionOption::new(TRUST, "Trust and load it"),
                        QuestionOption::new(SKIP, "Not now"),
                    ],
                    default: SKIP.to_string(),
                    source: None,
                    fields: Vec::new(),
                    url: None,
                    items: Vec::new(),
                    key: Some(trust_key),
                    needs_client: false,
                    on_answer: OnAnswer::Trust,
                };
                raised.extend(self.raise_question(ask));
            }
            TrustState::Trusted | TrustState::ForThisRun | TrustState::NoProjectCode => {
                if let Some(taken) = self.questions.withdraw(&trust_key) {
                    self.questions.announce_withdrawn(&taken);
                }
            }
            _ => {}
        }
        let store = GrantStore::at(&self.paths.state_path);
        for plugin in plugins.set.loaded() {
            if plugin.info.origin == PluginOrigin::Bundled {
                continue;
            }
            let pending: Vec<(GrantKind, Option<String>)> = plugin
                .info
                .grants
                .iter()
                .filter(|g| g.state == GrantStatus::Pending)
                .map(|g| (g.grant, g.id.clone()))
                .collect();
            if pending.is_empty() {
                continue;
            }
            let files: BTreeMap<String, (String, String)> = if pending
                .iter()
                .any(|(grant, _)| *grant == GrantKind::PromptReplace)
            {
                replacement_files(&plugin.root)
            } else {
                BTreeMap::new()
            };
            let ask = GrantAsk {
                root: plugin.info.root.clone(),
                name: plugin.name().to_string(),
                version: plugin.info.version.clone(),
                manifest_hash: manifest_hash(plugin.dir.as_deref()),
                grants: pending,
                files,
            };
            let key = format!(
                "grant:{}:{}:{}",
                ask.root,
                ask.manifest_hash,
                ask.grants
                    .iter()
                    .map(|(g, id)| format!("{}={}", g.key(), id.as_deref().unwrap_or("")))
                    .collect::<Vec<_>>()
                    .join(",")
            );
            let body = grant_body(&ask, plugin.info.origin.word(), &store);
            let question = Ask {
                session_id: session_id.to_string(),
                kind: QuestionKind::Grant,
                title: format!("Give the plugin {} what it asks for?", ask.name),
                body,
                options: vec![
                    QuestionOption::new(APPROVE, "Approve"),
                    QuestionOption::new(REFUSE, "Refuse"),
                    QuestionOption::new(SKIP, "Not now"),
                ],
                default: SKIP.to_string(),
                source: Some(format!("plugin:{}", ask.name)),
                fields: Vec::new(),
                url: None,
                items: Vec::new(),
                key: Some(key),
                needs_client: false,
                on_answer: OnAnswer::Grant(ask),
            };
            raised.extend(self.raise_question(question));
        }
        raised
    }

    /// The user decided a grant question: record the decision, call `closed`
    /// and, for an approval, reload the sessions that asked so the plugin has
    /// the authority.
    pub(crate) async fn answered_grant(
        &self,
        question: &Question,
        ask: &GrantAsk,
        choice: &str,
        tops: &[String],
        closed: impl FnOnce(),
    ) {
        let approved = match choice {
            APPROVE => true,
            REFUSE => false,
            _ => return closed(),
        };
        let now = rb_ipc::stream::rfc3339_now();
        let records = ask
            .grants
            .iter()
            .map(|(grant, id)| {
                let file = (*grant == GrantKind::PromptReplace)
                    .then(|| id.as_ref().and_then(|id| ask.files.get(id)))
                    .flatten();
                GrantRecord {
                    grant: *grant,
                    id: id.clone(),
                    approved,
                    manifest_hash: ask.manifest_hash.clone(),
                    version: ask.version.clone(),
                    file_hash: file.map(|(hash, _)| hash.clone()),
                    text: file.map(|(_, text)| text.clone()),
                    at: now.clone(),
                }
            })
            .collect();
        let store = GrantStore::at(&self.paths.state_path);
        let recorded = store.record(&ask.root, &ask.name, records);
        closed();
        if let Err(error) = recorded {
            tracing::warn!(question = %question.id, %error, "could not record the grants");
            for top in tops {
                self.tell_session(
                    top,
                    vec![ServerEvent::Error {
                        message: format!("could not record the grants of {}: {error}", ask.name),
                        code: None,
                    }],
                )
                .await;
            }
            return;
        }
        tracing::info!(plugin = %ask.name, approved, "grants decided");
        if !approved {
            return;
        }
        for top in tops {
            let reloaded = match self.vm_watch.engine() {
                Some(engine) => engine
                    .reload_session_serialized(top, false)
                    .await
                    .map(Option::unwrap_or_default),
                None => self.reload_session(top, false).await,
            };
            match reloaded {
                Ok(events) => self.tell_session(top, events).await,
                Err(error) => {
                    tracing::warn!(session_id = %top, %error, "reload after a grant failed")
                }
            }
        }
    }
}

/// The text of a trust question: what would load, and why it waits.
fn trust_body(items: &[String], changed: bool) -> String {
    let mut body = if changed {
        "Project code changed since you trusted this workspace. It did not load:\n".to_string()
    } else {
        "This workspace has project code. It did not load:\n".to_string()
    };
    for item in items {
        body.push_str(&format!("  {item}\n"));
    }
    body.push_str(
        "\nIt runs with your rights, so read it first, and the Lua files beside it. \
         Trusting records the files as they are now: a change asks again.",
    );
    body
}

/// The text of a grant question: the plugin, each grant with what it lets
/// the plugin do, and the text of each section it would replace.
fn grant_body(ask: &GrantAsk, origin: &str, store: &GrantStore) -> String {
    let mut body = format!(
        "{} {} ({origin}, {}) asks for:\n",
        ask.name, ask.version, ask.root
    );
    let mut by_kind: BTreeMap<GrantKind, Vec<&str>> = BTreeMap::new();
    for (grant, id) in &ask.grants {
        let ids = by_kind.entry(*grant).or_default();
        if let Some(id) = id {
            ids.push(id);
        }
    }
    for (grant, ids) in &by_kind {
        if ids.is_empty() {
            body.push_str(&format!("  {}: {}\n", grant.key(), grant.describe()));
        } else {
            body.push_str(&format!(
                "  {} {}: {}\n",
                grant.key(),
                ids.join(", "),
                grant.describe()
            ));
        }
    }
    for (id, (hash, text)) in &ask.files {
        if !ask
            .grants
            .iter()
            .any(|(g, i)| *g == GrantKind::PromptReplace && i.as_deref() == Some(id))
        {
            continue;
        }
        let before = store
            .get(&ask.root, GrantKind::PromptReplace, Some(id))
            .and_then(|record| {
                record
                    .text
                    .filter(|_| record.file_hash.as_ref() != Some(hash))
            });
        match before {
            Some(before) => {
                let diff = similar::TextDiff::from_lines(&before, text)
                    .unified_diff()
                    .context_radius(2)
                    .header("approved", "now")
                    .to_string();
                body.push_str(&format!(
                    "\nThe text for {id} changed since you approved it:\n{}",
                    clip(&diff)
                ));
            }
            None => body.push_str(&format!("\nThe text for {id}:\n{}", clip(text))),
        }
    }
    body.push_str(
        "\nApproving records it for this plugin here: a version that asks for more asks again.",
    );
    body
}

fn clip(text: &str) -> String {
    if text.len() <= SHOWN_TEXT_BYTES {
        return text.to_string();
    }
    let mut end = SHOWN_TEXT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[{} more bytes]\n", &text[..end], text.len() - end)
}

/// The replacement texts of a plugin's `prompts/*.md`, by the section they
/// replace, with the hash resolution compares.
fn replacement_files(root: &rb_lua::PluginRoot) -> BTreeMap<String, (String, String)> {
    use crate::plugins::prompt_files;
    prompt_files::replacement_files(root)
        .into_iter()
        .map(|(id, files)| {
            let hash = prompt_files::combined_hash(&files);
            (id, (hash, files.into_iter().map(|f| f.raw).collect()))
        })
        .collect()
}
