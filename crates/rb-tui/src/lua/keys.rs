//! Lua key notation (`<C-c>`, `<Enter>`) and action references.

use super::*;

/// Convert a Lua key string (e.g. `<C-c>`, `<Enter>`, `<PageUp>`, `G`, `a`)
/// to a `KeySequence`. Bare characters preserve their case (so `G` ≠ `g`).
pub(crate) fn parse_lua_key(lua_key: &str) -> Result<KeySequence> {
    use crate::keymap::KeyChord;

    let mut chords: Vec<KeyChord> = Vec::new();
    let mut remaining = lua_key.trim();

    while !remaining.is_empty() {
        if remaining.starts_with('<') {
            let end = remaining
                .find('>')
                .ok_or_else(|| anyhow!("unterminated '<' in key string {:?}", lua_key))?;
            let inner = &remaining[1..end];
            chords.push(parse_angle_bracket_chord(inner)?);
            remaining = remaining[end + 1..].trim();
        } else {
            // Single bare character. A capital is its lowercase key plus
            // shift, the chord the runtime builds for a typed capital.
            let ch = remaining.chars().next().unwrap();
            let ch_len = ch.len_utf8();
            let (key, shift) = canonical_char_key(ch, false, false);
            chords.push(KeyChord {
                key: key.to_string(),
                ctrl: false,
                alt: false,
                shift,
            });
            remaining = &remaining[ch_len..];
        }
    }

    if chords.is_empty() {
        return Err(anyhow!("empty key string: {:?}", lua_key));
    }

    Ok(KeySequence(chords))
}

/// Parse an `<...>` inner string into a `KeyChord`.
fn parse_angle_bracket_chord(inner: &str) -> Result<crate::keymap::KeyChord> {
    use crate::keymap::KeyChord;

    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut rest = inner;

    loop {
        if let Some(s) = rest.strip_prefix("C-") {
            ctrl = true;
            rest = s;
        } else if let Some(s) = rest.strip_prefix("M-") {
            alt = true;
            rest = s;
        } else if let Some(s) = rest.strip_prefix("A-") {
            alt = true;
            rest = s;
        } else if let Some(s) = rest.strip_prefix("S-") {
            shift = true;
            rest = s;
        } else {
            break;
        }
    }

    // Normalize well-known key names to lowercase; a single char is made
    // canonical so `<S-G>`, `<S-g>` and `G` are one chord.
    let rest_lower = rest.to_lowercase();
    let key: String = match rest_lower.as_str() {
        "enter" | "cr" | "return" => "enter".to_string(),
        "esc" | "escape" => "esc".to_string(),
        "space" => "space".to_string(),
        "tab" => "tab".to_string(),
        "backspace" | "bs" => "backspace".to_string(),
        "delete" | "del" => "delete".to_string(),
        "up" => "up".to_string(),
        "down" => "down".to_string(),
        "left" => "left".to_string(),
        "right" => "right".to_string(),
        "pageup" | "pgup" => "pageup".to_string(),
        "pagedown" | "pgdown" | "pgdn" => "pagedown".to_string(),
        "home" => "home".to_string(),
        "end" => "end".to_string(),
        "insert" | "ins" => "insert".to_string(),
        _ => {
            let mut chars = rest.chars();
            if let (Some(c), None) = (chars.next(), chars.next()) {
                let (c, s) = canonical_char_key(c, shift, ctrl || alt);
                shift = s;
                c.to_string()
            } else {
                rest_lower.clone()
            }
        }
    };

    Ok(KeyChord {
        key,
        ctrl,
        alt,
        shift,
    })
}

/// A sequence as a person reads it: `ctrl-p`, `shift-enter`, `esc`, `g g`.
/// A typed capital shows as itself (`G`), not as shift and a letter.
pub(crate) fn display_key_sequence(seq: &KeySequence) -> String {
    seq.0
        .iter()
        .map(|chord| {
            let mut single = chord.key.chars();
            let one_char = matches!((single.next(), single.next()), (Some(_), None));
            if one_char && chord.shift && !chord.ctrl && !chord.alt {
                return chord.key.to_uppercase();
            }
            let mut out = String::new();
            if chord.ctrl {
                out.push_str("ctrl-");
            }
            if chord.alt {
                out.push_str("alt-");
            }
            if chord.shift {
                out.push_str("shift-");
            }
            out.push_str(&chord.key);
            out
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// UiAction construction from Lua
// ---------------------------------------------------------------------------

/// Convert a Lua string action name to a UiAction.
pub(super) fn lua_value_to_ui_action(v: &Value) -> Result<UiAction> {
    match v {
        Value::String(s) => {
            let s = s.to_str().map_err(map_lua)?.to_string();
            Ok(action_from_string(&s))
        }
        Value::Table(tbl) => {
            // { action_id = "...", ... }
            let id: String = tbl
                .get::<Option<String>>("action_id")
                .ok()
                .flatten()
                .or_else(|| tbl.get::<Option<String>>(1).ok().flatten())
                .ok_or_else(|| anyhow!("action table must have action_id or [1]"))?;
            Ok(action_from_string(&id))
        }
        other => Err(anyhow!(
            "action must be a string or table, got {:?}",
            other.type_name()
        )),
    }
}

/// The action `name` stands for when the runtime itself dispatches it, or
/// `None` for a name only a Lua function can answer.
fn built_in_action(name: &str) -> Option<UiAction> {
    crate::runtime::resolve_named_action(name).or_else(|| match action_from_string(name) {
        UiAction::LuaCallback { .. } => None,
        action => Some(action),
    })
}

/// Whether `name` is an action the runtime dispatches itself.
pub(crate) fn is_built_in_action(name: &str) -> bool {
    BUILTIN_ACTIONS.contains(&name) || built_in_action(name).is_some()
}

/// What running the action `name` does: the built-in action, or the Lua
/// function registered under that name.
pub(crate) fn resolve_action(name: &str) -> UiAction {
    built_in_action(name).unwrap_or_else(|| UiAction::LuaCallback {
        callback_id: name.to_string(),
    })
}

pub(super) fn action_from_string(s: &str) -> UiAction {
    match s {
        "agent.back" => UiAction::AgentBack,
        "quit" | "exit" => UiAction::Quit,
        "cancel_or_exit" | "input.cancel" => UiAction::CancelOrExit,
        "input.clear_or_cancel" => UiAction::ClearOrCancel,
        "suspend" => UiAction::Suspend,
        "noop" => UiAction::Noop,
        "input.interrupt_queue" => UiAction::InterruptForQueue,
        "command_palette" => UiAction::CommandPalette,
        "autocomplete.next" => UiAction::AutocompleteNext,
        "autocomplete.prev" => UiAction::AutocompletePrev,
        "autocomplete.accept" => UiAction::AutocompleteAccept { submit: false },
        "autocomplete.accept_submit" | "autocomplete.accept-submit" => {
            UiAction::AutocompleteAccept { submit: true }
        }
        "autocomplete.close" => UiAction::AutocompleteClose,
        "input.submit" => UiAction::Input(crate::actions::InputAction::Submit),
        "input.queue" => UiAction::Input(crate::actions::InputAction::Queue),
        "input.send_now" => UiAction::Input(crate::actions::InputAction::SendNow),
        "input.clear" => UiAction::Input(crate::actions::InputAction::Clear),
        "input.insert_newline" => UiAction::Input(crate::actions::InputAction::InsertNewline),
        "input.delete_before" => UiAction::Input(crate::actions::InputAction::DeleteBefore),
        "input.delete_at" => UiAction::Input(crate::actions::InputAction::DeleteAt),
        "input.delete_word_before" => {
            UiAction::Input(crate::actions::InputAction::DeleteWordBefore)
        }
        "input.move_left" => UiAction::Input(crate::actions::InputAction::MoveLeft),
        "input.move_right" => UiAction::Input(crate::actions::InputAction::MoveRight),
        "input.move_up" => UiAction::Input(crate::actions::InputAction::MoveUp),
        "input.move_down" => UiAction::Input(crate::actions::InputAction::MoveDown),
        "input.move_start" => UiAction::Input(crate::actions::InputAction::MoveStart),
        "input.move_end" => UiAction::Input(crate::actions::InputAction::MoveEnd),
        "approval.respond" => UiAction::ApprovalRespond { approved: true },
        "approval.deny" => UiAction::ApprovalRespond { approved: false },
        "approval.respond_session" => UiAction::ApprovalRespondSession,
        "approval.respond_project" => UiAction::ApprovalRespondProject,
        "approval.respond_always" => UiAction::ApprovalRespondAlways,
        "approval.cycle_grant" => UiAction::ApprovalCycleGrant,
        "approval.toggle_details" => UiAction::ApprovalToggleDetails,
        "approval.details" => UiAction::ApprovalDetails,
        "approval.edit" => UiAction::ApprovalEdit,
        "approval.comment" => UiAction::ApprovalComment,
        "approval.deny_with_reason" => UiAction::ApprovalDenyWithReason,
        "search.cancel" => UiAction::SearchCancel,
        "search.commit" => UiAction::SearchCommit,
        "search.delete_char" => UiAction::SearchDeleteChar,
        "search.toggle_thinking" => UiAction::SearchToggleThinking,
        "codeblock.prev" => UiAction::CodeBlockMove { delta: -1 },
        "codeblock.next" => UiAction::CodeBlockMove { delta: 1 },
        "codeblock.copy" => UiAction::CodeBlockCopyHighlighted,
        "codeblock.cancel" => UiAction::CodeBlockCancel,
        "input.edit" => UiAction::EditInput,
        "input.paste_image" => UiAction::PasteImage,
        id if id.starts_with("approval.choose_") => {
            match id["approval.choose_".len()..].parse::<usize>() {
                // Spelled from one, as the card shows them.
                Ok(number) if number >= 1 => UiAction::ApprovalChoose { index: number - 1 },
                _ => UiAction::LuaCallback {
                    callback_id: id.to_string(),
                },
            }
        }
        // Approval body scrolling: offset counts lines from the TOP of the
        // command payload, so "down" advances into it.
        "approval.scroll_down" => UiAction::Scroll {
            panel: "input".to_string(),
            rows: 2,
        },
        "approval.scroll_up" => UiAction::Scroll {
            panel: "input".to_string(),
            rows: -2,
        },
        "approval.page_down" => UiAction::Page {
            panel: "input".to_string(),
            pages: 1,
        },
        "approval.page_up" => UiAction::Page {
            panel: "input".to_string(),
            pages: -1,
        },
        "focus_next" => UiAction::FocusNext,
        "focus_previous" => UiAction::FocusPrevious,
        id if id.starts_with("toggle_panel.") => {
            let panel = &id["toggle_panel.".len()..];
            UiAction::TogglePanel {
                panel: panel.to_string(),
            }
        }
        "copy.last_message" | "copy_last_message" => UiAction::CopyLastAssistantMessage,
        "copy.code_block_mode" | "copy_code_block_mode" => UiAction::EnterCodeBlockMode,
        "search.enter" | "search_enter" => UiAction::EnterSearchMode,
        "search.reverse" | "search_reverse" => UiAction::EnterReverseSearchMode,
        "search.next" | "search_next" => UiAction::SearchNext,
        "search.prev" | "search_prev" => UiAction::SearchPrev,
        "dictation.toggle" | "dictation_toggle" => UiAction::ToggleDictation,
        "dictation.cancel" => UiAction::CancelDictation,
        "show_help" => UiAction::ShowHelp,
        "open_session_picker" => UiAction::OpenSessionPicker,
        "open_new_session" => UiAction::OpenNewSession,
        // A leading slash names a command, whatever registered it.
        line if line.starts_with('/') => UiAction::Command {
            line: line.to_string(),
        },
        "mouse.toggle" => UiAction::SetMouseCapture { enabled: None },
        "mouse.on" => UiAction::SetMouseCapture {
            enabled: Some(true),
        },
        "mouse.off" => UiAction::SetMouseCapture {
            enabled: Some(false),
        },
        // Transcript navigation + folding. These MUST precede the generic
        // `mode.`/`focus.` prefix arms below, or `mode.normal_enter` would be
        // mis-parsed as SetMode{"normal_enter"} and the nav actions would fall
        // through to the LuaCallback catch-all.
        "mode.normal_enter" => UiAction::EnterNormalMode,
        "mode.insert_return" => UiAction::ReturnToInsert,
        "transcript.cursor_next" => UiAction::TranscriptCursor { delta: 1 },
        "transcript.cursor_prev" => UiAction::TranscriptCursor { delta: -1 },
        "transcript.cursor_first" => UiAction::TranscriptCursorTo { last: false },
        "transcript.cursor_last" => UiAction::TranscriptCursorTo { last: true },
        "transcript.toggle_fold" => UiAction::ToggleFold,
        "transcript.open_all_folds" => UiAction::SetAllFolds { open: true },
        "transcript.close_all_folds" => UiAction::SetAllFolds { open: false },
        "transcript.thinking_toggle" => UiAction::ToggleThinking,
        "transcript.half_page_down" => UiAction::Page {
            panel: "transcript".to_string(),
            pages: -1,
        },
        "transcript.half_page_up" => UiAction::Page {
            panel: "transcript".to_string(),
            pages: 1,
        },
        id if id.starts_with("mode.") => UiAction::SetMode {
            mode: id["mode.".len()..].to_string(),
        },
        id if id.starts_with("focus.") => UiAction::FocusPanel {
            panel: id["focus.".len()..].to_string(),
        },
        "transcript.scroll_top" => UiAction::Scroll {
            panel: "transcript".to_string(),
            rows: i16::MAX,
        },
        "transcript.scroll_bottom" => UiAction::Scroll {
            panel: "transcript".to_string(),
            rows: i16::MIN,
        },
        id if id.starts_with("transcript.scroll") => UiAction::Scroll {
            panel: "transcript".to_string(),
            rows: match id {
                "transcript.scroll_up" => 1,
                "transcript.scroll_down" => -1,
                _ => 0,
            },
        },
        id if id.starts_with("transcript.page") => UiAction::Page {
            panel: "transcript".to_string(),
            pages: match id {
                "transcript.page_up" => 1,
                "transcript.page_down" => -1,
                _ => 0,
            },
        },
        other => UiAction::LuaCallback {
            callback_id: other.to_string(),
        },
    }
}

// ---------------------------------------------------------------------------
// Validate action references in keymaps.
// ---------------------------------------------------------------------------

pub(super) const BUILTIN_ACTIONS: &[&str] = &[
    "input.submit",
    "input.queue",
    "input.send_now",
    "input.cancel",
    "input.clear",
    "input.insert_newline",
    "input.delete_before",
    "input.delete_at",
    "input.delete_word_before",
    "input.move_left",
    "input.move_right",
    "input.move_up",
    "input.move_down",
    "input.move_start",
    "input.move_end",
    "cancel_or_exit",
    "input.clear_or_cancel",
    "suspend",
    "noop",
    "command_palette",
    "autocomplete.next",
    "autocomplete.prev",
    "autocomplete.accept",
    "autocomplete.accept_submit",
    "autocomplete.close",
    "approval.respond",
    "approval.deny",
    "approval.respond_session",
    "approval.respond_project",
    "approval.respond_always",
    "approval.cycle_grant",
    "approval.toggle_details",
    "approval.details",
    "approval.edit",
    "approval.comment",
    "approval.deny_with_reason",
    "dictation.toggle",
    "dictation.cancel",
    "search.cancel",
    "search.commit",
    "search.delete_char",
    "search.toggle_thinking",
    "codeblock.prev",
    "codeblock.next",
    "codeblock.copy",
    "codeblock.cancel",
    "approval.choose_1",
    "approval.choose_2",
    "approval.choose_3",
    "approval.choose_4",
    "input.edit",
    "input.paste_image",
    "approval.scroll_down",
    "approval.scroll_up",
    "approval.page_down",
    "approval.page_up",
    "quit",
    "exit",
    "focus_next",
    "focus_previous",
    "toggle_panel.team_messages",
    "toggle_panel.run_progress",
    "toggle_panel.pipeline_progress",
    "toggle_panel.shared_context",
    "transcript.scroll_up",
    "transcript.scroll_down",
    "transcript.scroll_top",
    "transcript.scroll_bottom",
    "transcript.page_up",
    "transcript.page_down",
    "copy.last_message",
    "copy.code_block_mode",
    "search.enter",
    "search.reverse",
    "search.next",
    "search.prev",
    "transcript.cursor_next",
    "transcript.cursor_prev",
    "transcript.cursor_first",
    "transcript.cursor_last",
    "transcript.toggle_fold",
    "transcript.open_all_folds",
    "transcript.close_all_folds",
    "transcript.thinking_toggle",
    "transcript.half_page_down",
    "transcript.half_page_up",
    "mode.normal_enter",
    "mode.insert_return",
    "show_help",
    "open_session_picker",
    "open_new_session",
];

/// Action names that were renamed, with what replaced each. A binding that
/// names one is an error that says so, not a key that does nothing.
const RENAMED_ACTIONS: &[(&str, &str)] = &[
    ("approval.accept", "approval.respond"),
    ("approval.accept_session", "approval.respond_session"),
    ("approval.accept_project", "approval.respond_project"),
    ("approval.accept_always", "approval.respond_always"),
    ("approval.menu_up", "approval.details"),
    ("approval.menu_down", "approval.details"),
    ("approval.menu_select", "approval.respond"),
];

/// Refuse an action name that was renamed, naming what replaced it.
pub(super) fn check_renamed(action: &UiAction) -> Result<()> {
    match action {
        UiAction::LuaCallback { callback_id } => {
            match RENAMED_ACTIONS
                .iter()
                .find(|(old, _)| *old == callback_id.as_str())
            {
                Some((_, now)) => Err(anyhow!("{callback_id} is now {now}")),
                None => Ok(()),
            }
        }
        UiAction::Sequence { actions } => actions.iter().try_for_each(check_renamed),
        _ => Ok(()),
    }
}

pub(super) fn validate_action_ref(action: &UiAction, _actions: &ActionRegistry) -> Result<()> {
    match action {
        UiAction::LuaCallback { callback_id } => {
            // Check if it's a known built-in.
            if BUILTIN_ACTIONS.contains(&callback_id.as_str()) {
                return Ok(());
            }
            // Also allow mode.*, focus.*, and toggle_panel.* prefixes.
            if callback_id.starts_with("mode.")
                || callback_id.starts_with("focus.")
                || callback_id.starts_with("toggle_panel.")
            {
                return Ok(());
            }
            // Allow action_ids that start with transcript.*
            if callback_id.starts_with("transcript.") {
                return Ok(());
            }
            // Could check the action registry, but many actions are registered
            // inline by Lua. Treat as ok — deeper validation can be added later.
            Ok(())
        }
        UiAction::Sequence { actions } => {
            for a in actions {
                validate_action_ref(a, _actions)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}
