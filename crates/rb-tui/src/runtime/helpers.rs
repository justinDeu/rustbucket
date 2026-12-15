use super::*;

// ---------------------------------------------------------------------------
// Lua host construction helper
// ---------------------------------------------------------------------------

/// Build the UI VM from `plugins`, the user's files and the project's, and
/// check that the registries refer only to what exists. An error in a file or
/// a plugin is a problem in the result. Only a registry that refers to
/// something missing fails the build.
pub(crate) fn build_lua_host(
    config_dir: &std::path::Path,
    plugins: &[crate::lua::UiPlugin],
) -> Result<crate::lua::UiLoaded> {
    build_lua_host_with(config_dir, plugins, &crate::lua::UiBuild::default())
}

pub(crate) fn build_lua_host_with(
    config_dir: &std::path::Path,
    plugins: &[crate::lua::UiPlugin],
    build: &crate::lua::UiBuild,
) -> Result<crate::lua::UiLoaded> {
    #[cfg(test)]
    if FAIL_BUILD.with(|fail| fail.get()) {
        anyhow::bail!("the UI VM could not be made");
    }
    // What refers to something missing is left out with an error, so a build
    // always succeeds. Only a VM that cannot be made is an error.
    crate::lua::load(&crate::lua::UiLoadPlan {
        plugins,
        config_dir,
        build,
    })
}

#[cfg(test)]
thread_local! {
    /// Makes the next builds on this thread fail, for the tests of what a
    /// start does when the UI VM cannot be made.
    pub(crate) static FAIL_BUILD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The panels that start hidden: `rb.opt.ui.panels.default_hidden`.
pub(crate) fn default_hidden_panels(lua: &UiLuaHost) -> BTreeSet<String> {
    lua.registries
        .options
        .lock()
        .unwrap()
        .hidden_panels
        .iter()
        .cloned()
        .collect()
}

/// Hold-to-talk: the window after the FIRST press to wait for the first
/// auto-repeat, which confirms the key is being held (vs a quick tap). Must
/// exceed the terminal's *initial* key-repeat delay (commonly 200-660ms), so
/// it's deliberately generous. If no repeat arrives within it, the press was a
/// tap. This is also the latency before a lone tap types the key.
pub(crate) const DICTATION_HOLD_INITIAL_GAP: Duration = Duration::from_millis(800);

/// Hold-to-talk: once repeats are flowing (~30-100ms apart), how long the
/// stream must be silent to count as released. Snappy, since at this point the
/// repeat interval is small.
pub(crate) const DICTATION_HOLD_REPEAT_GAP: Duration = Duration::from_millis(200);

/// Match a key code against a configured hold-key name (e.g. `"space"`, `"a"`).
pub(crate) fn hold_key_matches(code: &KeyCode, name: &str) -> bool {
    match hold_key_char(name) {
        Some(c) => *code == KeyCode::Char(c),
        None => false,
    }
}

/// The literal char a hold-key types on a tap. `None` if `name` isn't a single
/// text key (only `"space"` and single characters are supported as hold keys).
pub(crate) fn hold_key_char(name: &str) -> Option<char> {
    match name {
        "space" | "Space" | "<Space>" => Some(' '),
        other => {
            let mut chars = other.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Some(c),
                _ => None,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Key event → KeyChord conversion
// ---------------------------------------------------------------------------

/// The char a key press types, given the char crossterm reported and the
/// modifiers reported with it.
///
/// Terminals disagree on how Shift reaches us. Legacy and "disambiguate"
/// reporting send the shifted char itself (`H`, `!`), with the SHIFT bit set
/// only for capital letters. The kitty protocol with report-all-keys sends
/// the base key plus the SHIFT bit (`h` + SHIFT, `1` + SHIFT). With alternate
/// keys the shifted char arrives and crossterm clears the SHIFT bit. Folding
/// the bit into the char makes all of them type the same text.
pub(crate) fn typed_char(c: char, modifiers: KeyModifiers) -> char {
    if modifiers.contains(KeyModifiers::SHIFT) {
        shifted_char(c)
    } else {
        c
    }
}

pub(crate) fn key_event_to_chord(key: KeyEvent) -> Option<KeyChord> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let mut shift = key.modifiers.contains(KeyModifiers::SHIFT);

    let key_name = match key.code {
        // The space bar must normalize to the same token `<Space>` parses to
        // (`"space"`), otherwise the literal " " char never matches a binding.
        KeyCode::Char(' ') => "space".to_string(),
        KeyCode::Char(c) => {
            let (key, shifted) = canonical_char_key(c, shift, ctrl || alt);
            shift = shifted;
            key.to_string()
        }
        KeyCode::Enter => "enter".to_string(),
        KeyCode::Backspace => "backspace".to_string(),
        KeyCode::Delete => "delete".to_string(),
        KeyCode::Esc => "esc".to_string(),
        KeyCode::Tab => "tab".to_string(),
        KeyCode::BackTab => "backtab".to_string(),
        KeyCode::Up => "up".to_string(),
        KeyCode::Down => "down".to_string(),
        KeyCode::Left => "left".to_string(),
        KeyCode::Right => "right".to_string(),
        KeyCode::Home => "home".to_string(),
        KeyCode::End => "end".to_string(),
        KeyCode::PageUp => "pageup".to_string(),
        KeyCode::PageDown => "pagedown".to_string(),
        KeyCode::Insert => "insert".to_string(),
        KeyCode::F(n) => format!("f{n}"),
        // Bare modifiers or other special keys are not bindable chords.
        _ => return None,
    };

    Some(KeyChord {
        key: key_name,
        ctrl,
        alt,
        shift,
    })
}

/// Read a string field from a transcript item-map entry.
/// Whether an item map entry has this `item_id`, without allocating.
pub(crate) fn item_id_is(entry: &serde_json::Value, id: &str) -> bool {
    entry.get("item_id").and_then(|v| v.as_str()) == Some(id)
}

pub(crate) fn item_field_str(entry: &serde_json::Value, key: &str) -> Option<String> {
    entry.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

/// Extract a printable char from a KeyChord (for insert-mode text entry).
pub(crate) fn chord_to_char(chord: &KeyChord) -> Option<char> {
    if chord.ctrl || chord.alt {
        return None;
    }
    // The space bar normalizes to the token "space" (so `<Space>` bindings
    // resolve); turn it back into a literal ' ' for insert-mode typing.
    if chord.key == "space" {
        return Some(' ');
    }
    // A chord holds the base key plus a shift bit, so typing it applies the
    // shift. Dropping the bit is what lowercased every capital.
    let c = single_char(chord.key.chars())?;
    Some(if chord.shift { shifted_char(c) } else { c })
}

/// Map well-known named action ids to UiAction values.
pub(crate) fn resolve_named_action(name: &str) -> Option<UiAction> {
    match name {
        "quit" | "exit" => Some(UiAction::Quit),
        "cancel_or_exit" | "cancel-or-exit" => Some(UiAction::CancelOrExit),
        "input.clear_or_cancel" => Some(UiAction::ClearOrCancel),
        "dictation.toggle" => Some(UiAction::ToggleDictation),
        "dictation.cancel" => Some(UiAction::CancelDictation),
        "suspend" => Some(UiAction::Suspend),
        "input.interrupt_queue" => Some(UiAction::InterruptForQueue),
        "command_palette" | "command-palette" => Some(UiAction::CommandPalette),
        "autocomplete.next" => Some(UiAction::AutocompleteNext),
        "autocomplete.prev" => Some(UiAction::AutocompletePrev),
        "autocomplete.accept" => Some(UiAction::AutocompleteAccept { submit: false }),
        "autocomplete.accept_submit" | "autocomplete.accept-submit" => {
            Some(UiAction::AutocompleteAccept { submit: true })
        }
        "autocomplete.close" => Some(UiAction::AutocompleteClose),
        "usage.refresh" => Some(UiAction::RefreshProviderUsage),
        "input.submit" => Some(UiAction::Input(InputAction::Submit)),
        "input.queue" => Some(UiAction::Input(InputAction::Queue)),
        "input.send_now" | "input.send-now" => Some(UiAction::Input(InputAction::SendNow)),
        "input.clear" => Some(UiAction::Input(InputAction::Clear)),
        "input.insert_newline" | "input.insert-newline" => {
            Some(UiAction::Input(InputAction::InsertNewline))
        }
        "input.delete_before" | "input.delete-before" => {
            Some(UiAction::Input(InputAction::DeleteBefore))
        }
        "input.delete_at" | "input.delete-at" => Some(UiAction::Input(InputAction::DeleteAt)),
        "input.delete_word_before" | "input.delete-word-before" => {
            Some(UiAction::Input(InputAction::DeleteWordBefore))
        }
        "input.move_left" | "input.move-left" => Some(UiAction::Input(InputAction::MoveLeft)),
        "input.move_right" | "input.move-right" => Some(UiAction::Input(InputAction::MoveRight)),
        "input.move_up" | "input.move-up" => Some(UiAction::Input(InputAction::MoveUp)),
        "input.move_down" | "input.move-down" => Some(UiAction::Input(InputAction::MoveDown)),
        "input.move_start" | "input.move-start" => Some(UiAction::Input(InputAction::MoveStart)),
        "input.move_end" | "input.move-end" => Some(UiAction::Input(InputAction::MoveEnd)),
        "input.newline" => Some(UiAction::Input(InputAction::InsertNewline)),
        "transcript.scroll_up" | "transcript.scroll-up" => Some(UiAction::Scroll {
            panel: "transcript".to_string(),
            rows: 3,
        }),
        "transcript.scroll_down" | "transcript.scroll-down" => Some(UiAction::Scroll {
            panel: "transcript".to_string(),
            rows: -3,
        }),
        "transcript.page_up" | "transcript.page-up" => Some(UiAction::Page {
            panel: "transcript".to_string(),
            pages: 1,
        }),
        "transcript.page_down" | "transcript.page-down" => Some(UiAction::Page {
            panel: "transcript".to_string(),
            pages: -1,
        }),
        "approval.respond_yes" | "approval.respond-yes" => {
            Some(UiAction::ApprovalRespond { approved: true })
        }
        "approval.respond_no" | "approval.respond-no" => {
            Some(UiAction::ApprovalRespond { approved: false })
        }
        "approval.respond_session" | "approval.respond-session" => {
            Some(UiAction::ApprovalRespondSession)
        }
        "approval.respond_project" | "approval.respond-project" => {
            Some(UiAction::ApprovalRespondProject)
        }
        "focus.next" | "focus-next" => Some(UiAction::FocusNext),
        "focus.previous" | "focus-previous" => Some(UiAction::FocusPrevious),
        id if id.starts_with("toggle_panel.") || id.starts_with("toggle-panel.") => {
            let prefix_len = if id.starts_with("toggle_panel.") {
                "toggle_panel.".len()
            } else {
                "toggle-panel.".len()
            };
            let panel = &id[prefix_len..];
            if panel.is_empty() {
                None
            } else {
                Some(UiAction::TogglePanel {
                    panel: panel.to_string(),
                })
            }
        }
        "copy.last_message" | "copy-last-message" => Some(UiAction::CopyLastAssistantMessage),
        "copy.code_block_mode" | "copy-code-block-mode" => Some(UiAction::EnterCodeBlockMode),
        "search.enter" | "search-enter" => Some(UiAction::EnterSearchMode),
        "search.reverse" | "search-reverse" => Some(UiAction::EnterReverseSearchMode),
        "search.next" | "search-next" => Some(UiAction::SearchNext),
        "search.prev" | "search-prev" => Some(UiAction::SearchPrev),
        "mode.normal_enter" | "mode.normal-enter" => Some(UiAction::EnterNormalMode),
        "mode.insert_return" | "mode.insert-return" => Some(UiAction::ReturnToInsert),
        "transcript.cursor_next" | "transcript.cursor-next" => {
            Some(UiAction::TranscriptCursor { delta: 1 })
        }
        "transcript.cursor_prev" | "transcript.cursor-prev" => {
            Some(UiAction::TranscriptCursor { delta: -1 })
        }
        "transcript.cursor_first" | "transcript.cursor-first" => {
            Some(UiAction::TranscriptCursorTo { last: false })
        }
        "transcript.cursor_last" | "transcript.cursor-last" => {
            Some(UiAction::TranscriptCursorTo { last: true })
        }
        "transcript.toggle_fold" | "transcript.toggle-fold" => Some(UiAction::ToggleFold),
        "transcript.open_all_folds" | "transcript.open-all-folds" => {
            Some(UiAction::SetAllFolds { open: true })
        }
        "transcript.close_all_folds" | "transcript.close-all-folds" => {
            Some(UiAction::SetAllFolds { open: false })
        }
        "transcript.thinking_toggle" | "transcript.thinking-toggle" => {
            Some(UiAction::ToggleThinking)
        }
        "transcript.half_page_down" | "transcript.half-page-down" => Some(UiAction::Page {
            panel: "transcript".to_string(),
            pages: -1,
        }),
        "transcript.half_page_up" | "transcript.half-page-up" => Some(UiAction::Page {
            panel: "transcript".to_string(),
            pages: 1,
        }),
        "show_help" | "show-help" => Some(UiAction::ShowHelp),
        "open_session_picker" | "open-session-picker" => Some(UiAction::OpenSessionPicker),
        "open_new_session" | "open-new-session" => Some(UiAction::OpenNewSession),
        "mouse.toggle" => Some(UiAction::SetMouseCapture { enabled: None }),
        "mouse.on" => Some(UiAction::SetMouseCapture {
            enabled: Some(true),
        }),
        "mouse.off" => Some(UiAction::SetMouseCapture {
            enabled: Some(false),
        }),
        _ => None,
    }
}

/// What the `@` mentions of a message resolve to.
#[derive(Default)]
pub(crate) struct Mentions {
    /// Text files, resources: carried as mention blocks.
    pub files: Vec<MentionPayload>,
    /// Image files: carried as pictures, as a paste is.
    pub images: Vec<rb_ipc::ImageInput>,
}

/// Extract `@file` mentions from `input`, read+truncate each file relative to
/// `working_dir`, and build the IPC payloads. Files that don't exist, are
/// binary, or error on read are skipped (no payload) — the raw typed text
/// still references them, but no content block is attached. A mention that
/// names one of `resources` as `server:uri` is an MCP resource: the daemon
/// reads it, so its payload carries only the server and the URI. A mention
/// of an image file is a picture: its bytes go as an image the model sees,
/// named by the path.
pub(crate) fn build_mention_payloads(
    input: &str,
    working_dir: &std::path::Path,
    resources: &[rb_ipc::McpResourceInfo],
) -> Mentions {
    use base64::Engine as _;
    let cap = mention_max_bytes();
    let mut found = Mentions::default();
    for path in extract_mentions(input) {
        if let Some(resource) = resources
            .iter()
            .find(|r| path == format!("{}:{}", r.server, r.uri))
        {
            found.files.push(MentionPayload {
                path: resource.uri.clone(),
                content: String::new(),
                line_count: 0,
                truncated: false,
                original_bytes: 0,
                server: Some(resource.server.clone()),
            });
            continue;
        }
        if let Some((media_type, data)) = images::read_image_file(&path, working_dir) {
            if found.images.len() < images::MAX_ATTACHED_IMAGES {
                found
                    .images
                    .push(rb_ipc::ImageInput::Upload(rb_ipc::ImagePayload {
                        name: path,
                        media_type: media_type.to_string(),
                        data: base64::engine::general_purpose::STANDARD.encode(data),
                    }));
            }
            continue;
        }
        if let MentionRead::Ok {
            content,
            line_count,
            truncated,
            original_bytes,
        } = read_mention(&path, working_dir, cap)
        {
            found.files.push(MentionPayload {
                path,
                content,
                line_count,
                truncated,
                original_bytes,
                server: None,
            });
        }
    }
    found
}
