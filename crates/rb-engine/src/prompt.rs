//! The engine's side of the system prompt (plugins 16.7, 16.8): the report
//! `GetPrompt` answers with, the change notice against the last session of
//! the same config, and the notice a resumed session gives when the plugins
//! that spoke in its kept prompt are not those it would load now.

use crate::Engine;
use crate::bus::SessionBus;
use anyhow::{Result, anyhow};
use rb_agent::prompt::{AssemblyInputs, PromptObserver, SessionPrompt};
use rb_ipc::ServerEvent;
use rb_schema::prompt::{
    InitSection, PromptChange, PromptInit, PromptReport, PromptSnapshot, Shape, SnapshotFrom,
    owner_word,
};
use rb_schema::transcript::TranscriptMessage;
use rb_store::JsonFile;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The file the baseline lives in, under the data dir.
pub(crate) const BASELINE_FILE: &str = "prompt-baseline.json";

/// Sections whose text the machine or the session fills in: the instruction
/// files, the environment, the agent's own prompt, the client's addition.
/// They change without anyone touching the prompt's makeup, so the notice
/// does not follow them.
const UNWATCHED: [&str; 4] = [
    "core.instructions",
    "core.env",
    "core.agent",
    "session.append",
];

/// What the last session of one config had.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Baseline {
    sections: Vec<BaselineSection>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct BaselineSection {
    id: String,
    owner: String,
    sha256: String,
    /// The text of a core section that is not the built-in text, for the
    /// next diff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
}

/// By config identity.
type Baselines = BTreeMap<String, Baseline>;

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The baseline of `snapshot`: its watched sections, in the prompt.
fn baseline_of(snapshot: &PromptSnapshot) -> Baseline {
    let text_of = |id: &str| {
        snapshot
            .texts
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.text.clone())
    };
    Baseline {
        sections: snapshot
            .sections
            .iter()
            .filter(|s| s.omitted.is_none() && !UNWATCHED.contains(&s.id.as_str()))
            .map(|s| {
                let builtin = rb_agent::prompt::builtin_text(&s.id);
                let text = match builtin {
                    Some(builtin) if sha256_hex(&builtin) != s.sha256 => text_of(&s.id),
                    _ => None,
                };
                BaselineSection {
                    id: s.id.clone(),
                    owner: owner_word(&s.owner),
                    sha256: s.sha256.clone(),
                    text,
                }
            })
            .collect(),
    }
}

/// What changed from `before` to `now`.
fn changes(before: &Baseline, now: &Baseline) -> Vec<PromptChange> {
    let mut out = Vec::new();
    for section in &now.sections {
        let Some(old) = before.sections.iter().find(|s| s.id == section.id) else {
            out.push(PromptChange::Added {
                section: section.id.clone(),
                owner: section.owner.clone(),
            });
            continue;
        };
        if old.owner != section.owner {
            out.push(PromptChange::OwnerChanged {
                section: section.id.clone(),
                from: old.owner.clone(),
                to: section.owner.clone(),
            });
        }
        let builtin = rb_agent::prompt::builtin_text(&section.id);
        let is_builtin = builtin
            .as_deref()
            .is_some_and(|text| sha256_hex(text) == section.sha256);
        if builtin.is_some() && !is_builtin && old.sha256 != section.sha256 {
            let from = old.text.clone().or(builtin).unwrap_or_default();
            let to = section.text.clone().unwrap_or_default();
            out.push(PromptChange::CoreChanged {
                section: section.id.clone(),
                owner: section.owner.clone(),
                diff: similar::TextDiff::from_lines(&from, &to)
                    .unified_diff()
                    .header("before", "now")
                    .to_string(),
            });
        }
    }
    for old in &before.sections {
        if now.sections.iter().any(|s| s.id == old.id) {
            continue;
        }
        out.push(if rb_agent::prompt::sections::is_core(&old.id) {
            PromptChange::CoreRemoved {
                section: old.id.clone(),
            }
        } else {
            PromptChange::Gone {
                section: old.id.clone(),
                owner: old.owner.clone(),
            }
        });
    }
    out
}

/// The notice for `changes`, one line.
pub(crate) fn change_notice(changes: &[PromptChange]) -> Option<String> {
    if changes.is_empty() {
        return None;
    }
    let lines: Vec<String> = changes.iter().map(PromptChange::line).collect();
    Some(format!(
        "The system prompt differs from the last session of this config: {}. /prompt shows \
         what changed.",
        lines.join("; ")
    ))
}

/// The error notice of a core section whose built-in copy stood in.
pub(crate) fn fallback_notice(session_id: &str, fallback: &str) -> ServerEvent {
    ServerEvent::PluginNotice {
        session_id: Some(session_id.to_string()),
        source: "plugin:prompt".to_string(),
        title: Some("System prompt".to_string()),
        text: format!("The prompt component's {fallback}."),
        level: rb_schema::ipc::NoticeLevel::Error,
        desktop: false,
    }
}

/// Compares each fresh assembly of one session's prompt with the baseline
/// and tells the session's clients what changed (plugins 16.8).
pub(crate) struct BaselineObserver {
    session_id: String,
    file: PathBuf,
    config_dir: PathBuf,
    root: String,
    bus: Option<Arc<SessionBus>>,
}

impl BaselineObserver {
    /// The key of a config: the user's config dir, the workspace, the shape
    /// and the agent.
    fn key(&self, snapshot: &PromptSnapshot) -> String {
        format!(
            "{}|{}|{}|{}",
            self.config_dir.display(),
            self.root,
            match snapshot.shape {
                Shape::TopLevel => "top",
                Shape::Child => "child",
            },
            snapshot.agent.as_deref().unwrap_or("")
        )
    }
}

impl PromptObserver for BaselineObserver {
    fn assembled(&self, snapshot: &PromptSnapshot) -> Vec<PromptChange> {
        let now = baseline_of(snapshot);
        let key = self.key(snapshot);
        let mut found = Vec::new();
        let written = JsonFile::at(&self.file, "prompt baseline").change_at(
            &["configs"],
            |all: &mut Baselines| {
                // The first session of a config writes it and says nothing.
                if let Some(before) = all.get(&key) {
                    found = changes(before, &now);
                }
                all.insert(key.clone(), now.clone());
            },
        );
        if let Err(e) = written {
            tracing::warn!(error = %e, "the prompt baseline was not written");
        }
        if let (Some(bus), Some(notice)) = (&self.bus, change_notice(&found)) {
            bus.send(ServerEvent::MessageAdded {
                message: TranscriptMessage::system_text(notice),
            });
        }
        // Once per assembly, so once per prompt epoch: the prompt
        // component's builder failed and the built-in copy stood in.
        if let Some(bus) = &self.bus {
            for fallback in &snapshot.fallbacks {
                bus.send(fallback_notice(&self.session_id, fallback));
            }
        }
        found
    }
}

/// The workspace a session's config identity names: the git root, or the
/// working directory.
fn workspace_of(cwd: &Path) -> String {
    crate::hooks::project_root(cwd).unwrap_or_else(|| cwd.display().to_string())
}

impl Engine {
    /// Have `runtime`'s prompt tell the session's clients when it differs
    /// from the last session of the same config. Child agents share no
    /// clients, so only a session's own prompt is watched.
    pub(crate) async fn watch_prompt(&self, session_id: &str, prompt: &SessionPrompt, cwd: &str) {
        prompt.set_observer(Arc::new(BaselineObserver {
            session_id: session_id.to_string(),
            file: self.paths.data_dir.join(BASELINE_FILE),
            config_dir: self.paths.config_dir.clone(),
            root: workspace_of(Path::new(cwd)),
            bus: self.get_bus(session_id).await,
        }));
    }

    /// The inputs of an assembly for `session_id`: its working directory,
    /// provider and model, and `agent` when it runs as one.
    pub(crate) async fn prompt_inputs(
        &self,
        session_id: &str,
        agent: Option<&rb_agent::agents::AgentDefinition>,
    ) -> Result<AssemblyInputs> {
        let session = self
            .get_session(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        let cwd = session
            .lock()
            .await
            .working_dir
            .clone()
            .unwrap_or_else(|| ".".to_string());
        let slot = self.providers.selection(session_id).await;
        Ok(AssemblyInputs {
            cwd: PathBuf::from(cwd),
            agent: agent.map(rb_agent::prompt::agent_input),
            provider: slot.name,
            model: slot.model,
        })
    }

    /// Assemble `session_id`'s prompt now, when nothing did yet, and keep it
    /// in the session. A headless run does this once its options are set, so
    /// its `init` event can say what the prompt holds.
    pub(crate) async fn ensure_prompt(&self, session_id: &str) -> Result<()> {
        let runtime = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        let lead = runtime.lead_agent();
        let inputs = self.prompt_inputs(session_id, lead.as_ref()).await?;
        runtime.system_prompt.ensure(&inputs).await;
        if let Some(session) = self.get_session(session_id).await {
            let mut record = session.lock().await;
            let before = record.prompt.clone();
            rb_agent::prompt::record_fresh(&runtime.system_prompt, &mut record);
            if record.prompt != before {
                self.log.save(&record).await?;
            }
        }
        Ok(())
    }

    /// The report of `session_id`'s prompt (plugins 16.7): the prompt it
    /// sends, or, before it sent one, the prompt it would. With `agent`, the
    /// prompt a child of that agent would get.
    pub async fn prompt_report(
        &self,
        session_id: &str,
        agent: Option<String>,
    ) -> Result<PromptReport> {
        let runtime = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        let prompt = &runtime.system_prompt;
        let patches = prompt.get_plan().agent_patches.clone();
        if let Some(name) = agent {
            let definition = {
                let registry = runtime.host.agents_registry();
                let registry = registry.lock().unwrap_or_else(|e| e.into_inner());
                registry.get_agent(&name).cloned().ok_or_else(|| {
                    anyhow!(
                        "unknown agent {name}. Known: {}",
                        registry.agent_names().join(", ")
                    )
                })?
            };
            let inputs = self.prompt_inputs(session_id, Some(&definition)).await?;
            let snapshot = prompt.preview(Shape::Child, &inputs).await;
            return Ok(rb_agent::prompt::report(
                &snapshot,
                SnapshotFrom::AssembledNow,
                Vec::new(),
                &patches,
            ));
        }
        if let Some((snapshot, from, changes)) = prompt.current() {
            return Ok(rb_agent::prompt::report(&snapshot, from, changes, &patches));
        }
        let lead = runtime.lead_agent();
        let inputs = self.prompt_inputs(session_id, lead.as_ref()).await?;
        let snapshot = prompt.preview(prompt.get_shape(), &inputs).await;
        Ok(rb_agent::prompt::report(
            &snapshot,
            SnapshotFrom::AssembledNow,
            Vec::new(),
            &patches,
        ))
    }

    /// `GetPrompt`.
    pub async fn get_prompt(
        &self,
        session_id: &str,
        agent: Option<String>,
    ) -> Result<Vec<ServerEvent>> {
        let report = self.prompt_report(session_id, agent).await?;
        Ok(vec![ServerEvent::PromptReport {
            session_id: session_id.to_string(),
            report,
        }])
    }

    /// What the `init` event says of the session's prompt, once it is
    /// assembled or replayed.
    pub(crate) fn prompt_init(prompt: &SessionPrompt) -> Option<PromptInit> {
        let (snapshot, _, changes) = prompt.current()?;
        let report = rb_agent::prompt::report(&snapshot, SnapshotFrom::SessionStart, changes, &[]);
        Some(PromptInit {
            bands: report.bands,
            sections: snapshot
                .sections
                .iter()
                .filter(|s| s.omitted.is_none())
                .map(|s| InitSection {
                    id: s.id.clone(),
                    owner: owner_word(&s.owner),
                    sha256: s.sha256.clone(),
                })
                .collect(),
            changes: report.changes,
        })
    }
}

/// The notice of a resumed session whose kept prompt names other plugins
/// than those that have a say now (plugins 16.7).
pub(crate) fn resume_notice(snapshot: &PromptSnapshot, now: &[String]) -> Option<String> {
    let gone: Vec<&str> = snapshot
        .plugins
        .iter()
        .filter(|p| !now.contains(p))
        .map(String::as_str)
        .collect();
    let new: Vec<&str> = now
        .iter()
        .filter(|p| !snapshot.plugins.contains(p))
        .map(String::as_str)
        .collect();
    if gone.is_empty() && new.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    if !gone.is_empty() {
        parts.push(format!(
            "{} no longer enabled but still in it",
            gone.join(", ")
        ));
    }
    if !new.is_empty() {
        parts.push(format!("{} enabled but not in it", new.join(", ")));
    }
    Some(format!(
        "This session replays the system prompt it started with, so the provider's cache holds. \
         Plugins changed since: {}. /reload assembles the prompt again.",
        parts.join("; ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::prompt::{Band, PromptSectionInfo, SectionText};
    use rb_schema::registry::{Layer, Origin};

    fn section(id: &str, owner: Origin, text: &str) -> (PromptSectionInfo, SectionText) {
        (
            PromptSectionInfo {
                id: id.to_string(),
                band: Band::Role,
                owner,
                replaced: None,
                shadowed: Vec::new(),
                offered: Vec::new(),
                bytes: text.len() as u64,
                sha256: sha256_hex(text),
                omitted: None,
            },
            SectionText {
                id: id.to_string(),
                text: text.to_string(),
            },
        )
    }

    fn snapshot(parts: Vec<(PromptSectionInfo, SectionText)>) -> PromptSnapshot {
        let (sections, texts) = parts.into_iter().unzip();
        PromptSnapshot {
            shape: Shape::TopLevel,
            agent: None,
            blocks: Vec::new(),
            sections,
            conflicts: Vec::new(),
            dropped: Vec::new(),
            plugins: Vec::new(),
            texts,
            fallbacks: Vec::new(),
        }
    }

    fn plugin(name: &str) -> Origin {
        Origin {
            layer: Layer::Plugin,
            plugin: Some(name.to_string()),
            source: None,
        }
    }

    #[test]
    fn the_notice_names_what_changed_against_the_baseline() {
        let builtin = rb_agent::prompt::builtin_text("core.base.communicating").unwrap();
        let before = baseline_of(&snapshot(vec![
            section(
                "core.base.communicating",
                Origin::new(Layer::Builtin),
                &builtin,
            ),
            section("old.rules", plugin("old"), "old"),
            section("core.env", Origin::new(Layer::Builtin), "date 1"),
        ]));
        let now = baseline_of(&snapshot(vec![
            section(
                "core.base.communicating",
                plugin("house"),
                "Talk like a pirate.",
            ),
            section("git.rules", plugin("git"), "rules"),
            section("core.env", Origin::new(Layer::Builtin), "date 2"),
        ]));
        let found = changes(&before, &now);
        assert_eq!(found.len(), 4, "{found:?}");
        assert!(matches!(
            &found[0],
            PromptChange::OwnerChanged { section, from, to }
                if section == "core.base.communicating" && from == "builtin" && to == "plugin:house"
        ));
        let PromptChange::CoreChanged { diff, owner, .. } = &found[1] else {
            panic!("{:?}", found[1]);
        };
        assert_eq!(owner, "plugin:house");
        assert!(diff.contains("+Talk like a pirate."));
        assert!(diff.contains("-# Communicating"));
        assert_eq!(
            found[2],
            PromptChange::Added {
                section: "git.rules".to_string(),
                owner: "plugin:git".to_string()
            }
        );
        assert_eq!(
            found[3],
            PromptChange::Gone {
                section: "old.rules".to_string(),
                owner: "plugin:old".to_string()
            }
        );
        let notice = change_notice(&found).unwrap();
        assert!(notice.contains("git.rules added by plugin:git"));
        // The environment's date is no change of the prompt's makeup.
        assert!(!notice.contains("core.env"));
        // The same prompt again: nothing to say.
        assert!(changes(&now, &now).is_empty());
    }

    #[test]
    fn a_resume_notice_names_plugins_that_left_or_joined() {
        let mut kept = snapshot(Vec::new());
        kept.plugins = vec!["git".to_string(), "style".to_string()];
        assert_eq!(resume_notice(&kept, &kept.plugins.clone()), None);
        let notice = resume_notice(&kept, &["git".to_string(), "todo".to_string()]).unwrap();
        assert!(notice.contains("style no longer enabled"));
        assert!(notice.contains("todo enabled but not in it"));
        assert!(notice.contains("/reload"));
    }
}
