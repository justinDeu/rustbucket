use super::*;

/// What the inline autocomplete popup is completing right now.
pub(crate) enum AcContext {
    /// Typing the command name after `/` (no space yet).
    Command { query: String },
    /// Typing an argument value after `/command ` (past the first space).
    Argument {
        command: String,
        arg_index: usize,
        query: String,
    },
    /// Typing a mention: an `@` that starts the input or follows whitespace,
    /// at byte `at`, and what is typed after it up to the cursor.
    Mention { query: String, at: usize },
}

/// The argument the popup completes: the command as typed, the position of
/// the argument among the command's (from zero), and what is typed of it.
pub(crate) struct ArgPosition<'a> {
    pub command: &'a str,
    pub index: usize,
    pub query: &'a str,
}

/// One row in the autocomplete popup: the string inserted on accept, plus a
/// description shown to its right. `hint` is an optional freeform argument
/// hint (command-name completion only) rendered between the two. `kind` is
/// the row's kind — the icon and kind column it draws — and `source` says
/// where it came from: the command registry's own source string, or the
/// argument completion's source name. `insert` is what accepting a mention
/// puts after its `@` when that is not the row's `value`: a script's entry
/// shows a label and inserts its own text.
#[derive(Clone)]
pub(crate) struct AcItem {
    pub(crate) value: String,
    pub(crate) description: String,
    pub(crate) hint: Option<String>,
    pub(crate) kind: &'static str,
    pub(crate) source: String,
    pub(crate) insert: Option<String>,
}

/// The popup's kind for a command of the registry's `source`: the icon and
/// the kind column its row draws. Skills and MCP prompts keep their own
/// kinds, a script's command is `plugin`, and the daemon's built-ins are
/// `command`.
pub(crate) fn ac_kind(source: &str) -> &'static str {
    match source {
        "skill" => "skill",
        "mcp" => "mcp",
        "lua" | "plugin" => "plugin",
        _ => "command",
    }
}

impl TuiRuntime {
    /// Register one slash command for each command the daemon lists: its
    /// built-ins, skills, MCP prompts and the commands plugins register.
    /// A skill carries `source = "skill"` and the rest `source = "daemon"`,
    /// and `execute_command` sends both to the daemon with `RunCommand`.
    ///
    /// Idempotent: `replace` overwrites any prior registration, so repeated
    /// rosters (session open, `/reload`, a server that connected, `/skills`)
    /// never collide, and a command the roster no longer lists loses its
    /// `/<name>`. A name or alias that a command of the UI already has stays
    /// the UI's: a skill file cannot take over `/help` or `/exit`.
    pub(crate) fn register_daemon_commands(&mut self, commands: &[rb_ipc::CommandInfo]) {
        use rb_ipc::{CommandComplete, CommandKind};
        let mut cmds = self.lua.registries.commands.lock().unwrap();

        let incoming: std::collections::HashSet<&str> =
            commands.iter().map(|c| c.name.as_str()).collect();
        for source in ["skill", "daemon"] {
            for stale in cmds.names_by_source(source) {
                if !incoming.contains(stale.as_str()) {
                    cmds.remove(&stale);
                }
            }
        }

        for info in commands {
            let own = |source: &str| source == "skill" || source == "daemon";
            if let Some(existing) = cmds.get(&info.name)
                && !own(&existing.source)
            {
                tracing::warn!(
                    command = %info.name,
                    "a daemon command has the name of a UI command; not registering"
                );
                continue;
            }
            // The words that also run it: its aliases and its short name,
            // when no other command has them.
            let aliases: Vec<String> = info
                .aliases
                .iter()
                .chain(info.short.iter())
                .filter(|word| {
                    cmds.get(word)
                        .is_none_or(|existing| existing.name == info.name)
                })
                .cloned()
                .collect();
            cmds.replace(CommandSpec {
                name: info.name.clone(),
                aliases,
                description: info.description.clone(),
                args: info
                    .args
                    .iter()
                    .map(|arg| crate::commands::CommandArgSpec {
                        name: arg.name.clone(),
                        kind: crate::commands::CommandArgKind::String,
                        required: arg.required,
                        description: arg.description.clone(),
                        complete: arg.complete.as_ref().map(|complete| match complete {
                            CommandComplete::Values(values) => ArgComplete::Values(values.clone()),
                            CommandComplete::Source(source) => ArgComplete::Source(source.clone()),
                        }),
                    })
                    .collect(),
                arg_hint: info.arg_hint.clone(),
                palette: !info.hidden,
                source: if info.kind == CommandKind::Skill {
                    "skill"
                } else {
                    "daemon"
                }
                .to_string(),
                enabled: true,
                // A command may start a turn of its own.
                during_turn: crate::commands::DuringTurn::Queue,
                group: None,
                offline_only: false,
                // It runs in the attached session, and may start a turn there.
                session: true,
            });
        }
    }

    /// Print the skill roster to the transcript, in response to an explicit
    /// `/skills` command.
    pub(crate) fn print_skill_list(&mut self, commands: &[rb_ipc::CommandInfo]) {
        use rb_ipc::CommandKind;
        use rb_schema::transcript::{CommandRow, CommandStatus, ContentBlock};
        let skills: Vec<&rb_ipc::CommandInfo> = commands
            .iter()
            .filter(|command| command.kind == CommandKind::Skill)
            .collect();
        self.report(ContentBlock::CommandNotice {
            command: Some("/skills".into()),
            title: Some(if skills.is_empty() {
                "No skills".into()
            } else {
                format!("{} skills", skills.len())
            }),
            status: Some(if skills.is_empty() {
                CommandStatus::Warn
            } else {
                CommandStatus::Info
            }),
            lines: Vec::new(),
            table: skills
                .iter()
                .map(|skill| CommandRow {
                    key: format!("/{}", skill.name),
                    desc: skill.description.clone(),
                    current: false,
                })
                .collect(),
            sections: Vec::new(),
        });
        self.snapshot.daemon.status = format!("{} skills", skills.len());
    }

    /// What the inline autocomplete is currently completing, derived from the
    /// input text up to the cursor. `None` when the popup should not show
    /// (input is neither a slash command nor a mention at the cursor, or the
    /// cursor is at byte 0). Queries keep their original case; lowercase at
    /// the match site.
    pub(crate) fn autocomplete_context(&self) -> Option<AcContext> {
        let text = &self.surface.input.text;
        let cursor = self.surface.input.cursor;
        // A line that starts with `/` is a command's, and a message may
        // mention anywhere.
        if !text.starts_with('/')
            && let Some((at, query)) = crate::mention::mention_at(text, cursor)
        {
            return Some(AcContext::Mention {
                query: query.to_string(),
                at,
            });
        }
        if !text.starts_with('/') || cursor < 1 {
            return None;
        }
        let body = &text[1..cursor]; // after the slash, up to the cursor
        match body.find(char::is_whitespace) {
            // No space yet: completing the command name.
            None => Some(AcContext::Command {
                query: body.to_string(),
            }),
            // Past the first space: completing an argument value. The query is
            // the partial word under the cursor; the arg index is how many
            // complete arg words precede it.
            Some(ws) => {
                let command = body[..ws].to_string();
                let args_str = &body[ws..];
                let query = args_str.rsplit(char::is_whitespace).next().unwrap_or("");
                let preceding = &args_str[..args_str.len() - query.len()];
                let arg_index = preceding.split_whitespace().count();
                Some(AcContext::Argument {
                    command,
                    arg_index,
                    query: query.to_string(),
                })
            }
        }
    }

    /// Resolve the completion candidates `(value, description)` for an arg's
    /// declared source. Dynamic sources read exclusively from the cached
    /// snapshot lists (populated lazily over IPC via
    /// [`Self::ensure_arg_completion_data`]); an empty snapshot yields no
    /// candidates until the corresponding list event arrives.
    pub(crate) fn resolve_arg_candidates(
        &self,
        complete: &ArgComplete,
        arg: &ArgPosition<'_>,
    ) -> Vec<(String, String)> {
        match complete {
            ArgComplete::Values(vals) => vals.iter().map(|v| (v.clone(), String::new())).collect(),
            ArgComplete::Source(source) => match source.as_str() {
                "themes" => {
                    let themes = self.lua.registries.themes.lock().unwrap();
                    themes
                        .theme_ids()
                        .map(|id| (id.to_string(), String::new()))
                        .collect()
                }
                "highlights" => {
                    let themes = self.lua.registries.themes.lock().unwrap();
                    themes
                        .hl_names()
                        .into_iter()
                        .map(|name| (name, String::new()))
                        .collect()
                }
                "layouts" => {
                    let layouts = self.lua.registries.layouts.lock().unwrap();
                    layouts
                        .entries()
                        .map(|spec| (spec.id.clone(), String::new()))
                        .collect()
                }
                "modes" => self
                    .snapshot
                    .permission
                    .modes
                    .iter()
                    .map(|m| (m.name.clone(), m.description.clone().unwrap_or_default()))
                    .collect(),
                // Rely solely on the cached provider snapshot. When it is
                // empty, `ensure_arg_completion_data` requests the list over
                // IPC (`ClientRequest::ListProviders`) and the popup refreshes
                // once the `ProviderList` event lands — mirroring how "modes"
                // works. The TUI must not reach into the daemon's provider
                // registry directly.
                "providers" => self
                    .snapshot
                    .provider
                    .providers
                    .iter()
                    .map(|p| (p.name.clone(), p.description.clone()))
                    .collect(),
                // The sources a daemon command may name. The model list is
                // every registered provider's, each model as `provider/model`
                // with what the catalog knows of it. The skills are the
                // daemon's roster. `files` and `agents` complete nothing here
                // yet.
                "models" => self.model_candidates(),
                "skills" => {
                    let cmds = self.lua.registries.commands.lock().unwrap();
                    cmds.names_by_source("skill")
                        .into_iter()
                        .map(|name| {
                            let description = cmds
                                .get(&name)
                                .map(|spec| spec.description.clone())
                                .unwrap_or_default();
                            (name, description)
                        })
                        .collect()
                }
                // A source a plugin added with `rb.ui.completion.register`.
                name if self.lua.has_completion_source(name) => self
                    .lua_candidates(name, arg)
                    .into_iter()
                    .map(|value| (value, String::new()))
                    .collect(),
                _ => Vec::new(),
            },
        }
    }

    /// The models the popup offers as `provider/model`, each with a short
    /// description: a mark on the session's own model, then its window, its
    /// price per million tokens and what it can do, as far as the catalog
    /// stated them. The daemon's list spans every provider once the first
    /// `ModelList` of the aggregate lands; a list of one provider is
    /// qualified with that provider's name.
    fn model_candidates(&self) -> Vec<(String, String)> {
        let model = &self.snapshot.model;
        let spans_providers = model.provider.as_deref() == Some("all");
        let list_provider = model
            .provider
            .as_deref()
            .or(self.snapshot.provider.current.as_deref());
        let current = match (self.snapshot.provider.current.as_deref(), &model.current) {
            (Some(provider), Some(name)) => Some(format!("{provider}/{name}")),
            _ => None,
        };
        model
            .models
            .iter()
            .map(|name| {
                let id = match list_provider {
                    Some(provider) if !spans_providers => format!("{provider}/{name}"),
                    _ => name.clone(),
                };
                let detail = model.details.get(name);
                let description = model_blurb(current.as_deref() == Some(id.as_str()), detail);
                (id, description)
            })
            .collect()
    }

    /// What a Lua source gives for the argument being typed. Typing the next
    /// letter asks again. The same question within a second is answered from
    /// the last answer, since the popup asks at every frame.
    fn lua_candidates(&self, source: &str, arg: &ArgPosition<'_>) -> Vec<String> {
        let text = &self.surface.input.text;
        let cursor = self.surface.input.cursor.min(text.len());
        let typed = &text[..cursor];
        let before = &typed[..typed.len() - arg.query.len()];
        let words: Vec<String> = before
            .split_whitespace()
            .skip(1)
            .map(str::to_string)
            .collect();
        let key = format!(
            "{source}\u{0}{}\u{0}{}\u{0}{}\u{0}{}",
            arg.command,
            arg.index,
            arg.query,
            words.join("\u{1f}")
        );
        let owner = self
            .lua
            .completion_owner(source)
            .unwrap_or_else(|| "host".to_string());
        self.lua_ui.completion(&key, &owner, || {
            self.lua.call_completion(
                source,
                arg.query,
                serde_json::json!({
                    "command": arg.command,
                    "arg_index": arg.index + 1,
                    "args": words,
                }),
            )
        })
    }

    /// Look up the completion source for the arg at `arg_index` of `command`
    /// (resolving aliases). `None` if the command or that arg has no source.
    pub(crate) fn arg_complete_source(
        &self,
        command: &str,
        arg_index: usize,
    ) -> Option<ArgComplete> {
        let cmds = self.lua.registries.commands.lock().unwrap();
        let canonical = cmds.resolve_canonical(command).ok()?;
        cmds.get(&canonical)?
            .args
            .get(arg_index)
            .and_then(|a| a.complete.clone())
    }

    /// Whether `command` declares a required argument after position
    /// `arg_index`.
    fn required_arg_after(&self, command: &str, arg_index: usize) -> bool {
        let cmds = self.lua.registries.commands.lock().unwrap();
        cmds.resolve_canonical(command)
            .ok()
            .and_then(|name| cmds.get(&name))
            .is_some_and(|spec| spec.args.iter().skip(arg_index + 1).any(|a| a.required))
    }

    /// The arrow keys moved the popup's highlight since the text last
    /// changed.
    fn autocomplete_moved(&self) -> bool {
        self.surface.autocomplete_moved_for.as_deref() == Some(self.surface.input.text.as_str())
    }

    /// The input is a command's name or alias alone (a space after it is
    /// fine), the cursor is at its end, and the command needs no argument. Gives the name it is
    /// registered under.
    /// With an argument started, Enter keeps completing it, or runs the
    /// command when it is complete.
    fn typed_command_name(&self) -> Option<String> {
        let input = &self.surface.input;
        if input.cursor != input.text.len() || !input.text.starts_with('/') {
            return None;
        }
        let mut words = input.text[1..].split_whitespace();
        let name = words.next()?;
        if words.next().is_some() {
            return None;
        }
        let cmds = self.lua.registries.commands.lock().unwrap();
        let canonical = cmds
            .resolve_canonical(name)
            .or_else(|_| cmds.resolve_canonical(&name.to_lowercase()))
            .ok()?;
        cmds.get(&canonical)
            .filter(|spec| spec.args.iter().all(|a| !a.required))
            .map(|_| canonical)
    }

    /// The current popup entries: command names when typing the command, or
    /// argument values when past the first space. Ranked by fuzzy score.
    pub(crate) fn compute_autocomplete_items(&self) -> Vec<AcItem> {
        use crate::mention::fuzzy_match;
        if self.surface.autocomplete_dismissed.as_deref() == Some(self.surface.input.text.as_str())
        {
            return Vec::new();
        }
        let Some(ctx) = self.autocomplete_context() else {
            return Vec::new();
        };
        match ctx {
            AcContext::Command { query } => {
                let q = query.to_lowercase();
                let cmds = self.lua.registries.commands.lock().unwrap();
                let connected = self.link_connected();
                let mut scored: Vec<((bool, bool, i64), AcItem)> = cmds
                    .palette_entries()
                    .iter()
                    .filter(|c| !(c.offline_only && connected))
                    .filter_map(|c| {
                        let name_score = fuzzy_match(&q, &c.name);
                        let alias_score = c.aliases.iter().filter_map(|a| fuzzy_match(&q, a)).max();
                        let best = name_score.into_iter().chain(alias_score).max()?;
                        // A command typed in full, by name or alias, leads
                        // whatever else the query also matches.
                        let exact = !q.is_empty()
                            && (c.name.to_lowercase() == q
                                || c.aliases.iter().any(|a| a.to_lowercase() == q));
                        // A name the query begins leads the commands that
                        // only have an alias it begins: `/th` is `/theme`
                        // before `/effort` (alias `think`).
                        let named = !q.is_empty() && c.name.to_lowercase().starts_with(&q);
                        Some((
                            (exact, named, best),
                            AcItem {
                                value: c.name.clone(),
                                description: c.description.clone(),
                                hint: c.arg_hint.clone(),
                                kind: ac_kind(&c.source),
                                source: c.source.clone(),
                                insert: None,
                            },
                        ))
                    })
                    .collect();
                scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.value.cmp(&b.1.value)));
                let mut items: Vec<AcItem> = scored.into_iter().map(|(_, item)| item).collect();
                items.dedup_by(|a, b| a.value == b.value);
                items
            }
            AcContext::Mention { query, at } => self.mention_items(&query, at),
            AcContext::Argument {
                command,
                arg_index,
                query,
            } => {
                let Some(complete) = self.arg_complete_source(&command, arg_index) else {
                    return Vec::new();
                };
                let q = query.to_lowercase();
                let position = ArgPosition {
                    command: &command,
                    index: arg_index,
                    query: &query,
                };
                // Every argument item is `arg`; its source names where the
                // values came from, so a hook can tell `themes` from `values`.
                let source = match &complete {
                    ArgComplete::Source(name) => name.clone(),
                    ArgComplete::Values(_) => "values".to_string(),
                };
                let mut scored: Vec<((bool, i64), AcItem)> = self
                    .resolve_arg_candidates(&complete, &position)
                    .into_iter()
                    .filter_map(|(value, description)| {
                        let score = fuzzy_match(&q, &value)?;
                        let exact = !q.is_empty() && value.to_lowercase() == q;
                        Some((
                            (exact, score),
                            AcItem {
                                value,
                                description,
                                hint: None,
                                kind: "arg",
                                source: source.clone(),
                                insert: None,
                            },
                        ))
                    })
                    .collect();
                scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.value.cmp(&b.1.value)));
                scored.into_iter().map(|(_, item)| item).collect()
            }
        }
    }

    /// Plain insertable strings for the current popup; used by tests.
    #[cfg(test)]
    pub(crate) fn compute_autocomplete_matches(&self) -> Vec<String> {
        self.compute_autocomplete_items()
            .into_iter()
            .map(|i| i.value)
            .collect()
    }

    /// Lazily fetch the data backing a dynamic arg source the first time the
    /// user begins completing it. Themes and static value sets are already in
    /// memory; models/modes/providers are requested from the daemon once and
    /// land via a later `ServerEvent` that the popup then reflects.
    pub(crate) async fn ensure_arg_completion_data(&mut self) -> Result<()> {
        let Some(AcContext::Argument {
            command, arg_index, ..
        }) = self.autocomplete_context()
        else {
            return Ok(());
        };
        let Some(ArgComplete::Source(source)) = self.arg_complete_source(&command, arg_index)
        else {
            return Ok(());
        };
        let empty = match source.as_str() {
            "modes" => self.snapshot.permission.modes.is_empty(),
            "providers" => self.snapshot.provider.providers.is_empty(),
            // Only the aggregate spans every provider. Once it is held, the
            // request may go out again if a list of one provider replaces it.
            "models" => {
                let aggregate = self.snapshot.model.provider.as_deref() == Some("all");
                if aggregate {
                    self.arg_fetch_requested.remove("models");
                }
                !aggregate
            }
            _ => false, // themes are synchronous
        };
        if !empty || !self.arg_fetch_requested.insert(source.clone()) {
            return Ok(());
        }
        let session_id = self.snapshot.session_id.clone().unwrap_or_default();
        match source.as_str() {
            "modes" => {
                self.client
                    .send(ClientRequest::ListPermissionModes {
                        session_id,
                        picker_id: None,
                    })
                    .await?
            }
            "providers" => self.client.send(ClientRequest::ListProviders).await?,
            "models" => {
                self.client
                    .send(ClientRequest::ListModels { provider: None })
                    .await?
            }
            _ => {}
        }
        Ok(())
    }

    /// Track the popup's open state for the surface contract: bump the open
    /// revision on a reopen and tell a replacement the popup closed. Returns
    /// whether this frame is the one the popup opened on.
    pub(crate) fn ac_surface_transition(&mut self, open: bool) -> bool {
        if open == self.surface.autocomplete_open {
            return false;
        }
        self.surface.autocomplete_open = open;
        if open {
            self.surface.autocomplete_rev = self.surface.autocomplete_rev.wrapping_add(1);
            true
        } else {
            self.lua.ac_popup_hide();
            false
        }
    }

    /// Move the popup's selection by `delta` rows, wrapping at both ends,
    /// when the popup has anything to select. `autocomplete.next` and
    /// `autocomplete.prev` both land here, whatever bound them.
    pub(crate) fn ac_select(&mut self, delta: i32) {
        let len = self.compute_autocomplete_items().len();
        if len == 0 {
            return;
        }
        self.surface.autocomplete_moved_for = Some(self.surface.input.text.clone());
        let current = self.surface.autocomplete_selected.min(len - 1) as i32;
        self.surface.autocomplete_selected = (current + delta).rem_euclid(len as i32) as usize;
    }

    /// Take the popup's highlighted row. `submit_on_complete` is Enter, and
    /// `false` is Tab (or a binding of `autocomplete.accept`).
    ///
    /// Tab always completes the highlighted row and never runs the line.
    /// Enter completes it only when the user chose it or when a partial word
    /// is under the cursor. Otherwise Enter runs the line as typed:
    /// - after Up, Down or `autocomplete.next`: the highlighted row is taken;
    /// - a command typed in full, with a space after it or not: it runs;
    /// - an argument position with nothing typed in it (`/theme `), or a lone
    ///   `@`: the line runs, so the command's own picker opens, or its usage
    ///   answers;
    /// - an argument typed in full: it runs, spelled as the row spells it;
    /// - a partial word: the top row completes it and the line waits.
    pub(crate) async fn accept_autocomplete(
        &mut self,
        items: &[AcItem],
        submit_on_complete: bool,
    ) -> Result<LoopControl> {
        if items.is_empty() {
            return Ok(LoopControl::Continue);
        }
        // Enter on a line that already names a command, with the arguments
        // it needs, runs the line as typed. Tab, or Enter after the arrow
        // keys moved the highlight, takes the highlighted entry instead.
        if submit_on_complete
            && !self.autocomplete_moved()
            && let Some(name) = self.typed_command_name()
        {
            // Names are looked up as registered, so `/MODE` runs as `/mode`.
            let typed = self.surface.input.text.trim_end().len() - 1;
            self.surface.input.text.replace_range(1..1 + typed, &name);
            self.surface.input.cursor = self.surface.input.text.len();
            self.surface.autocomplete_selected = 0;
            return self
                .dispatch_action(UiAction::Input(InputAction::Submit))
                .await;
        }
        // Enter where an argument or a mention is due and nothing is typed of
        // it: the popup lists what could go there, and the first row was
        // never asked for. The line runs as typed, and a command that needs
        // the argument opens its picker or answers with its usage.
        if submit_on_complete
            && !self.autocomplete_moved()
            && matches!(
                self.autocomplete_context(),
                Some(AcContext::Argument { ref query, .. } | AcContext::Mention { ref query, .. })
                    if query.is_empty()
            )
        {
            self.surface.autocomplete_selected = 0;
            return self
                .dispatch_action(UiAction::Input(InputAction::Submit))
                .await;
        }
        let selected = self.surface.autocomplete_selected.min(items.len() - 1);
        let value = items[selected].value.clone();
        let Some(ctx) = self.autocomplete_context() else {
            return Ok(LoopControl::Continue);
        };
        let cursor = self.surface.input.cursor;
        let after_cursor = self.surface.input.text[cursor..].to_string();

        match ctx {
            AcContext::Mention { query, at } => {
                let item = &items[selected];
                let insert = item.insert.as_deref().unwrap_or(&value);
                // Enter on a name typed in full sends the line, as Enter on a
                // command typed in full runs it. A directory has a next name to
                // step to, and Tab, or Enter after the arrow keys, completes.
                if submit_on_complete
                    && !self.autocomplete_moved()
                    && item.kind != "dir"
                    && query == insert.trim_end()
                {
                    self.surface.autocomplete_selected = 0;
                    return self
                        .dispatch_action(UiAction::Input(InputAction::Submit))
                        .await;
                }
                let text = &self.surface.input.text;
                // The mention is the whole word: what follows the cursor up to
                // whitespace is replaced with it.
                let end = cursor
                    + text[cursor..]
                        .find(char::is_whitespace)
                        .unwrap_or(text.len() - cursor);
                // A directory stays open for its next name. Anything else is
                // done and gets the space that ends the mention, unless one
                // is there.
                let closes = !insert.ends_with('/') && !insert.ends_with(char::is_whitespace);
                let spaced = closes && !text[end..].starts_with(char::is_whitespace);
                let replacement = format!("{insert}{}", if spaced { " " } else { "" });
                let mut text = text.clone();
                text.replace_range(at + 1..end, &replacement);
                // The cursor goes past the space that ends the mention, so
                // typing goes on in the next word.
                let gap = if closes {
                    text[at + 1 + replacement.len()..]
                        .chars()
                        .next()
                        .filter(|c| c.is_whitespace())
                        .map_or(0, char::len_utf8)
                } else {
                    0
                };
                self.surface.input.cursor = at + 1 + replacement.len() + gap;
                self.surface.input.text = text;
            }
            AcContext::Command { ref query } => {
                // Inspect the resolved command: whether it takes args at all
                // (drives the trailing space), whether any arg is *required*
                // (drives the submit-vs-fill decision on Enter), and whether the
                // typed query already names it exactly — by canonical name or by
                // an alias (so `/models` counts as naming `model`).
                let (has_args, has_required_args, exact_match) = {
                    let cmds = self.lua.registries.commands.lock().unwrap();
                    cmds.get(&value)
                        .map(|c| {
                            let exact = query.eq_ignore_ascii_case(&value)
                                || c.aliases.iter().any(|a| query.eq_ignore_ascii_case(a));
                            (!c.args.is_empty(), c.args.iter().any(|a| a.required), exact)
                        })
                        .unwrap_or((false, false, query.eq_ignore_ascii_case(&value)))
                };
                // When Enter is pressed and the query already names the command
                // exactly, the user typed the full command and wants to run it.
                // Submit as long as no required arg is still missing — commands
                // whose args are all optional (e.g. `/model`, `/mode`) run their
                // no-arg branch, which is the surface that actually selects (the
                // model float, issue #87). Only hold back to fill args when the
                // command declares a required arg.
                if !has_required_args && submit_on_complete && exact_match {
                    // Names are looked up as registered, so `/MODE` runs as
                    // the completion spells it, as an argument does.
                    let start = cursor - query.len();
                    self.surface.input.text.replace_range(start..cursor, &value);
                    self.surface.input.cursor = start + value.len();
                    self.surface.autocomplete_selected = 0;
                    return self
                        .dispatch_action(UiAction::Input(InputAction::Submit))
                        .await;
                }
                let space = if has_args { " " } else { "" };
                let new_prefix = format!("/{}{}", value, space);
                self.surface.input.cursor = new_prefix.len();
                self.surface.input.text = format!("{new_prefix}{after_cursor}");
            }
            AcContext::Argument {
                command,
                arg_index,
                query,
            } => {
                let start = cursor - query.len();
                let mut text = self.surface.input.text.clone();
                // Enter on an argument typed in full runs the command, as it
                // does for a command name. It runs with the value as the
                // completion spells it, so `/mode Plan` sends `plan`. Another
                // required argument after this one still has to be filled.
                if submit_on_complete
                    && query.eq_ignore_ascii_case(&value)
                    && !self.required_arg_after(&command, arg_index)
                {
                    text.replace_range(start..cursor, &value);
                    self.surface.input.cursor = start + value.len();
                    self.surface.input.text = text;
                    self.surface.autocomplete_selected = 0;
                    return self
                        .dispatch_action(UiAction::Input(InputAction::Submit))
                        .await;
                }
                // Otherwise replace the partial word under the cursor with the
                // value, plus a trailing space so the popup advances to the
                // next arg (or closes, letting Enter submit).
                let replacement = format!("{value} ");
                text.replace_range(start..cursor, &replacement);
                self.surface.input.cursor = start + replacement.len();
                self.surface.input.text = text;
            }
        }
        self.surface.autocomplete_selected = 0;
        // Accepting a command name may drop us into argument position; start
        // fetching that arg's value list now rather than on the next keystroke.
        self.ensure_arg_completion_data().await?;
        Ok(LoopControl::Continue)
    }
}

/// `128000` as `128k`, `1000000` as `1m`.
pub(crate) fn short_tokens(tokens: u32) -> String {
    if tokens >= 1_000_000 {
        format!("{}m", tokens as f64 / 1_000_000.0)
    } else {
        format!("{}k", tokens / 1000)
    }
}

/// The description of a model row: `current` for the session's own model,
/// then the window, `$in/$out` per million tokens and the capabilities the
/// catalog stated, two spaces apart.
pub(crate) fn model_blurb(current: bool, detail: Option<&rb_ipc::ModelDetail>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if current {
        parts.push("\u{25cf} current".to_string());
    }
    if let Some(detail) = detail {
        if let Some(window) = detail.context_window {
            parts.push(short_tokens(window));
        }
        if let (Some(input), Some(output)) = (detail.input_per_mtok, detail.output_per_mtok) {
            parts.push(format!("${input}/${output}"));
        }
        if detail.reasoning {
            parts.push("reasoning".to_string());
        }
        if detail.vision {
            parts.push("vision".to_string());
        }
    }
    parts.join("  ")
}
