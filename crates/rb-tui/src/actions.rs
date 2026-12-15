use rb_ipc::ClientRequest;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// PartialEq is not derived here because ClientRequest (embedded in the Ipc
// variant) does not implement PartialEq. Use explicit matching when equality
// checks are needed.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiAction {
    Noop,
    /// From a child's view, the view of the agent above it (`agent.back`),
    /// as Esc does there.
    AgentBack,
    Quit,
    CancelOrExit,
    /// The default of Ctrl+C: clear a non-empty input, else cancel the turn
    /// or exit (the double press).
    ClearOrCancel,
    /// Stop the process as a shell's Ctrl+Z does (SIGTSTP), handing the
    /// terminal back first and taking it again on resume.
    Suspend,
    /// Esc's default: interrupt the turn for its oldest queued message.
    InterruptForQueue,
    CommandPalette,
    RefreshProviderUsage,
    SetMode {
        mode: String,
    },
    FocusPanel {
        panel: String,
    },
    FocusNext,
    FocusPrevious,
    Scroll {
        panel: String,
        rows: i16,
    },
    Page {
        panel: String,
        pages: i16,
    },
    TogglePanel {
        panel: String,
    },
    /// Enter transcript navigation (`normal`) mode: focus the transcript and
    /// place the cursor on the last item if none is set.
    EnterNormalMode,
    /// Leave navigation mode, returning focus to the input in insert mode.
    ReturnToInsert,
    /// Move the transcript navigation cursor by `delta` items (negative = up).
    TranscriptCursor {
        delta: i32,
    },
    /// Jump the navigation cursor to the first (`last=false`) or last item.
    TranscriptCursorTo {
        last: bool,
    },
    /// Toggle the fold on the item under the navigation cursor.
    ToggleFold,
    /// Open (`open=true`) or close all folds currently in the transcript.
    SetAllFolds {
        open: bool,
    },
    /// Flip every thinking block between its one-line preview and its full
    /// text, in place: no mode change, no focus change. The flip applies to
    /// thinking that streams in later, and drops the folds set block by
    /// block.
    ToggleThinking,
    Input(InputAction),
    ApprovalRespond {
        approved: bool,
    },
    ApprovalRespondSession,
    ApprovalRespondProject,
    /// Apply the standing answer the card's always line shows, at the
    /// breadth and scope `tab` left it on.
    ApprovalRespondAlways,
    /// Cycle the always line's breadth (exact, pattern, whole program) and
    /// scope (session, project).
    ApprovalCycleGrant,
    /// Toggle the card's body between the capped preview and the whole
    /// command or diff.
    ApprovalToggleDetails,
    /// Toggle the card's `?` details rows: rule ids, the call id, the
    /// requester, the grant in words.
    ApprovalDetails,
    /// Answer the card with its `index`th option (counting from zero), for
    /// an approval that offers choices, such as a plan.
    ApprovalChoose {
        index: usize,
    },
    /// Edit the card's editable argument (a shell command, a plan, the
    /// content of a write) in `$EDITOR`.
    ApprovalEdit,
    /// Type a comment, then approve once: the comment reaches the model as
    /// the user's own words after the call's result.
    ApprovalComment,
    /// Type the reason, then deny: the reason reaches the model as the
    /// denied call's tool result.
    ApprovalDenyWithReason,
    /// Edit the input box in `$EDITOR`.
    EditInput,
    /// The autocomplete popup: select the next row (wraps). The popup's own
    /// Tab/Enter/Up/Down capture and a keymap's `autocomplete.*` binding both
    /// land here.
    AutocompleteNext,
    /// The autocomplete popup: select the previous row (wraps).
    AutocompletePrev,
    /// The autocomplete popup: insert the selected row. `submit` also sends
    /// the line, as Enter does.
    AutocompleteAccept {
        submit: bool,
    },
    /// The autocomplete popup: dismiss it and keep the text as typed.
    AutocompleteClose,
    /// Attach the image on the clipboard to the message, with a chip at the
    /// cursor.
    PasteImage,
    Ipc {
        request: ClientRequest,
    },
    Sequence {
        actions: Vec<UiAction>,
    },
    LuaCallback {
        callback_id: String,
    },
    /// Run a slash command line as if it were typed and submitted
    /// (`/compact`, `/theme dark`). Bound from a keymap as the string
    /// `"/compact"`, so a key reaches every registered command.
    Command {
        line: String,
    },
    ShowHelp,
    OpenSessionPicker,
    OpenNewSession,
    CopyLastAssistantMessage,
    CopyCodeBlock {
        index: usize,
    },
    EnterCodeBlockMode,
    /// Search the current transcript from its oldest matching message.
    EnterSearchMode,
    /// Preview the newest matching message while editing the query.
    EnterReverseSearchMode,
    /// Jump to the next search match (wraps). No-op without a query.
    SearchNext,
    /// Jump to the previous search match (wraps). No-op without a query.
    SearchPrev,
    /// Search mode: drop the query and return to insert mode.
    SearchCancel,
    /// Search mode: keep the query, keep the selected match in normal mode.
    SearchCommit,
    /// Search mode: delete the last character of the query.
    SearchDeleteChar,
    /// Include or skip collapsed thinking for this search.
    SearchToggleThinking,
    /// Code-block mode: move the highlight by `delta` blocks.
    CodeBlockMove {
        delta: i32,
    },
    /// Code-block mode: copy the highlighted block and leave the mode.
    CodeBlockCopyHighlighted,
    /// Code-block mode: leave without copying.
    CodeBlockCancel,
    /// Abort a dictation recording in flight and return the pipeline to idle.
    /// Reached by `dictation.cancel`, which `/dictation off` runs.
    CancelDictation,
    /// Toggle native dictation: tap to start recording, tap again to stop,
    /// transcribe, optionally refine, and insert at the cursor. Bound via the
    /// Lua keymap (default `<C-S-d>` → `"dictation.toggle"`).
    ToggleDictation,
    /// Switch mouse capture on or off; `None` toggles it. Off hands the mouse
    /// back to the terminal, so text selects without holding Shift. Reached
    /// through `/mouse` or a keymap (`"mouse.toggle"`, `"mouse.on"`,
    /// `"mouse.off"`).
    SetMouseCapture {
        enabled: Option<bool>,
    },
}

impl UiAction {
    /// Whether the action may run ahead of the surface's modal key handlers
    /// (the palette, search, code-block mode). These are the
    /// ways out: none of them answers a card or edits the
    /// input, so the approval quiet gap has nothing to guard.
    pub(crate) fn is_interrupt(&self) -> bool {
        matches!(
            self,
            UiAction::Quit | UiAction::CancelOrExit | UiAction::ClearOrCancel | UiAction::Suspend
        )
    }

    /// Whether the action leaves the program or reaches `cancel_or_exit`:
    /// what the keymap must keep bound in every mode.
    pub(crate) fn is_exit_path(&self) -> bool {
        matches!(
            self,
            UiAction::Quit | UiAction::CancelOrExit | UiAction::ClearOrCancel
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputAction {
    /// Send the input. During a turn it steers: the message joins the turn
    /// at its next request.
    Submit,
    /// Send the input to wait for the turn to end.
    Queue,
    /// Stop the turn now and send the input as the next one.
    SendNow,
    Clear,
    InsertChar,
    InsertNewline,
    DeleteBefore,
    DeleteAt,
    DeleteWordBefore,
    MoveLeft,
    MoveRight,
    MoveUp,
    MoveDown,
    MoveStart,
    MoveEnd,
}

#[derive(Clone, Debug)]
pub struct ActionSpec {
    pub id: String,
    pub description: String,
    pub action: UiAction,
    pub palette: bool,
    pub source: String,
}

#[derive(Debug)]
pub enum ActionError {
    Collision { id: String },
}

impl std::fmt::Display for ActionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ActionError::Collision { id } => write!(f, "action id already registered: {id}"),
        }
    }
}

impl std::error::Error for ActionError {}

#[derive(Debug, Default)]
pub struct ActionRegistry {
    entries: BTreeMap<String, ActionSpec>,
}

impl ActionRegistry {
    pub fn register(&mut self, spec: ActionSpec) -> Result<(), ActionError> {
        if self.entries.contains_key(&spec.id) {
            return Err(ActionError::Collision { id: spec.id });
        }
        self.entries.insert(spec.id.clone(), spec);
        Ok(())
    }

    pub fn replace(&mut self, spec: ActionSpec) {
        self.entries.insert(spec.id.clone(), spec);
    }

    pub fn get(&self, id: &str) -> Option<&ActionSpec> {
        self.entries.get(id)
    }

    pub fn remove(&mut self, id: &str) -> Option<ActionSpec> {
        self.entries.remove(id)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn entries(&self) -> impl Iterator<Item = &ActionSpec> {
        self.entries.values()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(id: &str) -> ActionSpec {
        ActionSpec {
            id: id.to_string(),
            description: "desc".to_string(),
            action: UiAction::Noop,
            palette: false,
            source: "test".to_string(),
        }
    }

    #[test]
    fn register_then_get() {
        let mut reg = ActionRegistry::default();
        reg.register(spec("foo")).unwrap();
        assert!(reg.get("foo").is_some());
    }

    #[test]
    fn register_collision_errors() {
        let mut reg = ActionRegistry::default();
        reg.register(spec("dup")).unwrap();
        let err = reg.register(spec("dup")).unwrap_err();
        assert!(matches!(err, ActionError::Collision { .. }));
    }

    #[test]
    fn replace_overwrites() {
        let mut reg = ActionRegistry::default();
        reg.register(spec("x")).unwrap();
        let s2 = ActionSpec {
            id: "x".to_string(),
            description: "new description".to_string(),
            action: UiAction::Quit,
            palette: true,
            source: "test2".to_string(),
        };
        reg.replace(s2);
        assert_eq!(reg.get("x").unwrap().description, "new description");
        assert!(reg.get("x").unwrap().palette);
    }
}
