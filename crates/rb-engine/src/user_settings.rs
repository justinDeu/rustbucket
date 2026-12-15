//! `/settings`: what a session's load left at the `rb.opt` paths the UI
//! shows, where each value comes from, and saving changes to the user's
//! `settings.json` (`rb_schema::settings`), after which the sessions load
//! again. Nothing here writes the user's Lua.

mod plugins;

use crate::session_runtime::SHIPPED_DEFAULT_MODE;
use crate::{Engine, SessionRuntime};
use anyhow::{Result, anyhow};
use rb_ipc::{ServerEvent, SettingChange, SettingChoice, SettingField, SettingSource};
use rb_schema::settings::{self as file, OPT};
use rb_schema::transcript::{CommandRow, CommandStatus, ContentBlock, Role, TranscriptMessage};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

/// Whether only the UI reads `path`: a change to it loads no session again.
fn ui_only(path: &str) -> bool {
    path == "themes" || path.starts_with("themes.") || path.starts_with("ui.")
}

/// Dotted option paths. Model routes also address named agents and aliases.
fn well_formed(path: &str) -> bool {
    !path.is_empty()
        && path.split('.').all(|part| {
            !part.is_empty()
                && part.bytes().all(|b| {
                    b.is_ascii_alphanumeric()
                        || b == b'_'
                        || ((path.starts_with("models.aliases.")
                            || path.starts_with("models.agents."))
                            && matches!(b, b'-' | b':'))
                })
        })
}

/// `permissions.modes.<mode>.reviewer.<key>` as `(mode, key)`.
fn reviewer_key(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("permissions.modes.")?;
    let (mode, key) = rest.split_once(".reviewer.")?;
    (!mode.contains('.') && !key.contains('.')).then_some((mode, key))
}

/// The reasoning levels a reviewer takes.
const EFFORTS: [&str; 4] = ["off", "low", "medium", "high"];

impl Engine {
    /// The values `/settings` shows of `paths`, as `session_id`'s load left
    /// them.
    pub async fn get_settings(
        &self,
        session_id: &str,
        paths: Vec<String>,
    ) -> Result<Vec<ServerEvent>> {
        let runtime = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        Ok(vec![
            self.settings_event(session_id, &runtime, &paths, None, None),
        ])
    }

    /// Save `changes` in the user's `settings.json`, load every session
    /// again when one reads them, and answer with `paths` as they are then.
    /// A change the session's options refuse writes nothing, and the answer
    /// says why.
    pub async fn set_settings(
        self: &Arc<Self>,
        session_id: &str,
        changes: Vec<SettingChange>,
        paths: Vec<String>,
    ) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        let runtime = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        if let Err(error) = check_changes(&runtime, &changes) {
            return Ok(vec![self.settings_event(
                session_id,
                &runtime,
                &paths,
                None,
                Some(error),
            )]);
        }
        // The sessions whose other files changed since they loaded: the save
        // would pick those edits up too, so they reload in full.
        let plugin_edit = changes.iter().any(|c| c.path.starts_with("plugins."));
        let section = if plugin_edit { file::PLUGINS } else { OPT };
        let reloads = changes.iter().any(|change| !ui_only(&change.path));
        let stale = if reloads && !plugin_edit {
            self.stale_sessions().await
        } else {
            HashSet::new()
        };
        // A file the user broke by hand keeps its typo for them to fix: the
        // write refuses it instead of setting it aside with every value.
        let written = rb_store::JsonFile::at(self.paths.settings_path(), file::FILE)
            .change_sound_at(&[section], |tree: &mut Value| {
                for change in &changes {
                    let path = change.path.strip_prefix("plugins.").unwrap_or(&change.path);
                    match &change.value {
                        Some(value) => file::set_at(tree, path, value.clone()),
                        None => {
                            file::remove_at(tree, path);
                        }
                    }
                }
            });
        if let Err(error) = written {
            let error = format!("nothing was saved: {error}");
            return Ok(vec![self.settings_event(
                session_id,
                &runtime,
                &paths,
                None,
                Some(error),
            )]);
        }
        if plugin_edit || changes.iter().any(|c| c.path == "models.reasoning_effort") {
            // Model defaults also live in the daemon's provider settings.
            // A plugin can change tools, UI modules and MCP servers. Take
            // the full reload path, still deferring sessions in a turn.
            let _serial = self.config_reload.lock().await;
            self.reload_daemon_scripts().await?;
        }
        if reloads {
            self.reload_for_settings(&stale, plugin_edit).await;
        }
        let runtime = self.get_runtime(session_id).await.unwrap_or(runtime);
        Ok(vec![self.settings_event(
            session_id,
            &runtime,
            &paths,
            changes.first(),
            None,
        )])
    }

    /// Build every top-level session's runtime again from the files, so a
    /// saved value takes effect, and tell its clients the mode it runs in.
    /// A session in a turn reloads when the turn ends. The MCP servers keep
    /// running: nothing saved here changes them.
    /// The top-level sessions whose files changed since their VM was built.
    async fn stale_sessions(&self) -> HashSet<String> {
        let ids: Vec<String> = self
            .sessions
            .runtimes()
            .await
            .iter()
            .filter(|(_, runtime)| runtime.depth == 0)
            .map(|(id, _)| id.clone())
            .collect();
        let mut stale = HashSet::new();
        for id in ids {
            if self.stale_since(&id).await.is_some() {
                stale.insert(id);
            }
        }
        stale
    }

    /// Load every top-level session again for a saved setting: quietly, but
    /// in full (`/reload`'s answer, its lists, its MCP servers) for one in
    /// `stale`, whose other files changed too.
    async fn reload_for_settings(self: &Arc<Self>, stale: &HashSet<String>, full: bool) {
        let ids: Vec<(String, Option<String>)> = self
            .sessions
            .runtimes()
            .await
            .iter()
            .filter(|(_, runtime)| runtime.depth == 0)
            .map(|(id, runtime)| (id.clone(), runtime.working_dir.clone()))
            .collect();
        for (id, cwd) in ids {
            let quiet = !full && !stale.contains(&id);
            // A turn paused for an approval is still a turn: its slot is
            // free while it waits, but its runtime is not ours to replace.
            if self.session_awaiting_approval(&id).await {
                self.mark_pending(&id, quiet).await;
                continue;
            }
            let runner = crate::TurnRunner::new(self.clone());
            let Ok(Some(slot)) = runner.claim_checked(&id).await else {
                self.mark_pending(&id, quiet).await;
                continue;
            };
            let reloaded = {
                let _serial = self.config_reload.lock().await;
                if quiet {
                    self.rebuild_runtime(&id, cwd.as_deref(), true)
                        .await
                        .map(|rebuilt| rebuilt.quiet_events(&id))
                } else {
                    self.reload_session(&id, true).await
                }
            };
            slot.release();
            match reloaded {
                Ok(events) => {
                    if let Some(bus) = self.sessions.bus(&id).await {
                        for event in events {
                            bus.send(event);
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(session_id = %id, %error, "a session could not take the saved settings");
                }
            }
        }
    }

    fn settings_event(
        &self,
        session_id: &str,
        runtime: &SessionRuntime,
        paths: &[String],
        changed: Option<&SettingChange>,
        error: Option<String>,
    ) -> ServerEvent {
        let (saved, read_error) = match rb_lua::settings::read(&self.paths.config_dir) {
            Ok(saved) => (saved, None),
            Err(error) => (Value::Null, Some(error)),
        };
        let opt = saved.get(OPT).cloned().unwrap_or(Value::Null);
        let config_dir = self.paths.config_dir.to_string_lossy().into_owned();
        let history = runtime
            .options
            .as_ref()
            .map(rb_lua::config::LiveOptions::history)
            .unwrap_or_default();
        let fields = paths
            .iter()
            .map(|path| {
                if path == file::PLUGINS {
                    return plugins::catalog(runtime, &saved, changed);
                }
                let mut sources: Vec<SettingSource> = history
                    .iter()
                    .filter(|patch| {
                        patch.path != "models"
                            || patch.origin.authority == rb_schema::config::ConfigAuthority::User
                    })
                    .filter_map(|patch| {
                        file::patch_value_at(&patch.path, &patch.value, path).map(|value| {
                            SettingSource {
                                layer: patch.origin.layer.clone(),
                                source: short_source(&patch.origin.source, &config_dir).to_string(),
                                value: value.clone(),
                            }
                        })
                    })
                    .collect();
                // The file as it is now, where the load put it: a value only
                // the UI reads loads no session again when it changes.
                let saved = file::value_at(&opt, path).cloned();
                let at = sources
                    .iter()
                    .position(|source| source.source == file::SOURCE)
                    .unwrap_or_else(|| sources.iter().take_while(|s| s.layer == "user").count());
                sources.retain(|source| source.source != file::SOURCE);
                if let Some(value) = &saved {
                    sources.insert(
                        at.min(sources.len()),
                        SettingSource {
                            layer: "user".into(),
                            source: file::SOURCE.into(),
                            value: value.clone(),
                        },
                    );
                }
                // Rebuild from the user's Lua and the current file even when
                // a running turn has deferred the session's reload. An alias
                // can get its model from one and effort from the other.
                let value = if let Some(key) = path.strip_prefix("models.") {
                    let defaults = serde_json::to_value(rb_lua::config_models::defaults()).ok();
                    defaults
                        .as_ref()
                        .and_then(|root| file::value_at(root, key))
                        .map(|initial| {
                            sources.iter().fold(initial.clone(), |v, source| {
                                rb_schema::config::patched(&v, &source.value)
                            })
                        })
                        .or_else(|| sources.last().map(|s| s.value.clone()))
                } else {
                    sources
                        .last()
                        .map(|source| source.value.clone())
                        .or_else(|| default_of(runtime, path))
                };
                SettingField {
                    path: path.clone(),
                    value,
                    saved,
                    sources,
                    choices: choices_of(runtime, path),
                }
            })
            .collect();
        ServerEvent::Settings {
            session_id: session_id.to_string(),
            file: self.paths.settings_path().to_string_lossy().into_owned(),
            fields,
            error: error.or(read_error),
        }
    }

    /// The notice that values of `settings.json` hide ones the user's
    /// `init.lua` set, the first time each does: `state.json` remembers
    /// what it told.
    pub(crate) fn settings_hidden_notice(
        &self,
        hidden: &[rb_lua::settings::Hidden],
    ) -> Option<ServerEvent> {
        if hidden.is_empty() {
            return None;
        }
        let config_dir = self.paths.config_dir.to_string_lossy().into_owned();
        let new = rb_store::JsonFile::at(&self.paths.state_path, rb_store::layout::STATE_FILE)
            .change_at(
                &[rb_store::layout::SETTINGS_HIDDEN_SHOWN],
                |seen: &mut BTreeMap<String, Value>| {
                    let mut new = Vec::new();
                    for item in hidden {
                        let told =
                            serde_json::json!({ "value": item.value, "hidden": item.hidden });
                        if seen.get(&item.path) != Some(&told) {
                            seen.insert(item.path.clone(), told);
                            new.push(item.clone());
                        }
                    }
                    new
                },
            )
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "could not note the settings notice");
                Vec::new()
            });
        if new.is_empty() {
            return None;
        }
        let shown = |value: &Value| match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        let table = new
            .iter()
            .map(|item| {
                let source = short_source(&item.source, &config_dir);
                CommandRow {
                    key: item.path.clone(),
                    desc: format!(
                        "{}  · settings.json (overrides {source}: {})",
                        shown(&item.value),
                        shown(&item.hidden)
                    ),
                    current: false,
                }
            })
            .collect();
        Some(ServerEvent::MessageAdded {
            message: TranscriptMessage::new(
                Role::System,
                vec![ContentBlock::CommandNotice {
                    command: None,
                    title: Some("Saved settings win over init.lua".into()),
                    status: Some(CommandStatus::Info),
                    lines: vec![
                        "These values were saved from the UI and hide what init.lua sets. \
                         /settings shows each one; x there brings init.lua's back."
                            .into(),
                    ],
                    table,
                    sections: Vec::new(),
                }],
            ),
        })
    }
}

/// The notice that a choice holds for the session but could not be saved in
/// `settings.json`: `what` is the choice, `error` why (the file does not
/// parse, and the error names it).
pub(crate) fn unsaved_notice(what: &str, error: &str) -> ServerEvent {
    ServerEvent::MessageAdded {
        message: TranscriptMessage::new(
            Role::System,
            vec![ContentBlock::CommandNotice {
                command: None,
                title: Some(format!("{what} is not saved")),
                status: Some(CommandStatus::Warn),
                lines: vec![
                    error.to_string(),
                    "The choice holds for this session; new sessions start with what the \
                     file said."
                        .into(),
                ],
                table: Vec::new(),
                sections: Vec::new(),
            }],
        ),
    }
}

/// A source as the user reads it: `user:/home/u/.config/rustbucket/init.lua:2`
/// is `init.lua:2`.
fn short_source<'a>(source: &'a str, config_dir: &str) -> &'a str {
    let source = source
        .strip_prefix("user:")
        .or_else(|| source.strip_prefix("project:"))
        .unwrap_or(source);
    source
        .strip_prefix(config_dir)
        .and_then(|rest| rest.strip_prefix('/'))
        .unwrap_or(source)
}

/// Refuse a change no option of the session takes, a value its option
/// refuses, and a default mode a session cannot start in.
fn check_changes(runtime: &SessionRuntime, changes: &[SettingChange]) -> Result<(), String> {
    let options = runtime
        .options
        .as_ref()
        .ok_or_else(|| "this session has no options to check a setting against".to_string())?;
    let plugin_edit = changes.iter().any(|c| c.path.starts_with("plugins."));
    for change in changes {
        let path = &change.path;
        if plugin_edit {
            let key = path
                .strip_prefix("plugins.")
                .ok_or("Save plugin settings separately")?;
            plugins::validate(runtime, key, change.value.as_ref())?;
            continue;
        }
        if !well_formed(path) || !options.holds(path) {
            return Err(format!("rb.opt.{path} is no setting"));
        }
        let Some(value) = &change.value else {
            continue;
        };
        options
            .check(path, value.clone(), rb_lua::settings::origin())
            .map_err(|error| format!("rb.opt.{path}: {error}"))?;
        if path == "permissions.default_mode" {
            let mode = value.as_str().unwrap_or_default();
            if !runtime.engine.has_mode(mode) || runtime.engine.mode_is_launch_only(mode) {
                return Err(format!("{mode} is not a mode a session starts in"));
            }
        }
    }
    Ok(())
}

/// The value in effect where no file sets `path`.
fn default_of(runtime: &SessionRuntime, path: &str) -> Option<Value> {
    if path == "permissions.default_mode" {
        let mode = runtime
            .host
            .default_permission_mode()
            .unwrap_or_else(|| SHIPPED_DEFAULT_MODE.to_string());
        return Some(Value::String(mode));
    }
    if let Some((mode, key)) = reviewer_key(path) {
        let config = runtime.engine.auto_review_config(mode)?;
        let value = serde_json::to_value(config).ok()?.get(key)?.clone();
        return (!value.is_null()).then_some(value);
    }
    runtime.options.as_ref()?.value(path)
}

/// What `path` may hold, where the daemon knows.
fn choices_of(runtime: &SessionRuntime, path: &str) -> Vec<SettingChoice> {
    if path == "permissions.default_mode" {
        return runtime
            .engine
            .list_modes()
            .unwrap_or_default()
            .into_iter()
            .filter(|mode| !mode.launch_only)
            .map(|mode| SettingChoice {
                label: if mode.label.is_empty() {
                    mode.name.clone()
                } else {
                    mode.label
                },
                value: Value::String(mode.name),
                description: mode.description,
            })
            .collect();
    }
    if path == "models.delegation" {
        return crate::spawn::routing::MODES
            .iter()
            .map(|&(name, help)| SettingChoice {
                value: Value::String(name.into()),
                label: name.into(),
                description: Some(help.into()),
            })
            .collect();
    }
    if path == "models.agents" {
        return runtime
            .host
            .agents_registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .list_agents()
            .into_iter()
            .filter(|a| a.context != rb_agent::agents::AgentContext::Fork)
            .map(|a| SettingChoice {
                label: a.name.clone(),
                value: Value::String(a.name),
                description: Some(a.description),
            })
            .collect();
    }
    if reviewer_key(path).is_some_and(|(_, key)| key == "effort") {
        return EFFORTS
            .iter()
            .map(|level| SettingChoice {
                value: Value::String(level.to_string()),
                label: level.to_string(),
                description: None,
            })
            .collect();
    }
    Vec::new()
}
