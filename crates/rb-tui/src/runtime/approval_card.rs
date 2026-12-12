//! The native approval card: the one surface a call asks the user to let it
//! run, over the input panel's rect.
//!
//! The card is safety UI, not presentation: what it shows (the command, the
//! first diff hunk, the standing answer the always line makes) and what it
//! refuses to show (a diff it does not have) decide whether a user can
//! review what they authorize. So the runtime owns everything a card must
//! guarantee — the vm the card is drawn from ([`ApprovalVmInputs`], the
//! table `rb.ui.approval.view` returns), the answer path that re-judges
//! every decision at the send, the quiet gate at key delivery, and the
//! fallback card — while the looks are the Lua card's
//! (`rb.ui.cards.approval`, through the `approval.render` hook): the rows,
//! the title and the folding come back from Lua as [`CardContent`] and this
//! file paints them.
//!
//! Layout, as the Lua card draws it: a `paint_window` frame whose top
//! border carries the title on the left and `1 of N` with the requester on
//! the right, then the sections `rb.opt.ui.approval.order` names (where
//! the call runs, the body, the why sentence, the always line `tab` cycles
//! or the options a card speaks in). `d` shows the whole body, `?` the
//! rows a reviewer wants (rule ids, the call id). A card that did not fit
//! names no `approval_reviewable` id, so nothing but a denial can answer
//! it. A Lua card that is missing or broken draws the fallback card: the
//! title, the call itself, and `y`/`n`/Esc — a broken card can never leave
//! the user without an answer.
//!
//! A replacement of the surface (`rb.ui.replace("approval", ...)`) owns
//! the card outright: the native card draws nothing, the `approval` keymap
//! mode stays off, and the replacement's `show`/`update`/`hide` carry a
//! `card` handle — the input panel's rect, `answer` bound to the card's
//! id, and `close`, which hands one card back to the native one. The
//! frame-path half of that rule lives here
//! ([`TuiRuntime::reconcile_approval_replacement`] and
//! [`TuiRuntime::drive_approval_replacement`]); the key half is the event
//! loop's.

use super::*;
use crate::render_tree::{LineAlign, LineNode, TextNode};
use crate::state::ApprovalRequestView;
use rb_ipc::{ApprovalChoice, GrantBreadth};
use rb_schema::approval::ApprovalToolGrant;
use serde::Serialize;
use std::hash::{DefaultHasher, Hasher};

/// One span of a card row: text and the theme style that paints it. The
/// style is a full group name (`ui.approval.command`) as the Lua card drew
/// it, resolved at the paint.
pub(crate) type Part = (String, String);
/// One row of the card's content.
pub(crate) type Row = Vec<Part>;

/// The card's whole content as text and style names: no geometry and no
/// ratatui types, so the same build answers the height question and the
/// draw, and the label rows can go to the chrome as they are. The Lua card
/// answers this shape (a hook may answer its own), and the fallback card
/// builds it in Rust.
#[derive(Clone, Debug)]
pub(crate) struct CardContent {
    /// The verb plus target for the top border's left side.
    pub(crate) title: String,
    /// `1 of N · child: <name>` for the top border's right side.
    pub(crate) title_right: String,
    /// The content stack between the borders.
    pub(crate) rows: Vec<Row>,
    /// The one-key choices of the bottom border (empty when the layout
    /// moved them into `rows`).
    pub(crate) footer: Row,
    /// The call needs the owner by policy (plan mode): the border warns.
    pub(crate) warn_border: bool,
    /// The border style the card named.
    pub(crate) border: crate::win_geometry::WinBorder,
    /// A standing answer is offered, so the card's always line showed.
    pub(crate) always_offered: bool,
    /// Where `rows` stops being chrome (the where row, gaps) and starts
    /// being the call itself: what a cramped card shows first.
    pub(crate) body_start: usize,
    /// A text field's caret, as the row in `rows` and the cells before it
    /// on that row: the terminal cursor goes there while it is in view.
    pub(crate) caret: Option<(usize, usize)>,
}

/// The approval card as the runtime holds it, copied into the registry
/// before each Lua call: the front card, where it runs, and the state of
/// the card's own keys. [`ApprovalVmInputs::vm`] turns it into the value
/// `rb.ui.approval.view` returns.
#[derive(Clone, Debug, Default)]
pub struct ApprovalVmInputs {
    /// The front card of the batch, or `None` when no card waits.
    pub item: Option<ApprovalRequestView>,
    /// How many cards the batch holds.
    pub count: usize,
    /// The child agent that asked, by the name the user reads it by, when
    /// the reason names one.
    pub requester: Option<String>,
    /// The session's working directory.
    pub session_cwd: Option<String>,
    /// The workspace roots of the session.
    pub workspace_roots: Vec<crate::state::WorkspaceRootView>,
    /// Whether every card of the batch offers a session answer
    /// (`grants.standing_scopes`).
    pub scope_session: bool,
    /// Whether every card of the batch offers a project answer.
    pub scope_project: bool,
    /// The card's body is unfolded (`d`).
    pub expanded: bool,
    /// The standing answer `tab` left the always line on.
    pub grant: crate::state::ApprovalGrantChoice,
    /// The words being typed on the card (`t`), with the label that says
    /// what they are for.
    pub feedback: Option<FeedbackVm>,
    /// The `?` rows are up.
    pub details: bool,
}

/// `rb.ui.approval.view`'s `batch` field.
#[derive(Serialize)]
struct BatchVm {
    /// The front card's place, 1-based.
    index: u32,
    /// How many cards wait behind the batch, the front card included.
    count: usize,
}

/// The words being typed on the card, as the vm shows them.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FeedbackVm {
    /// What the words are for: `comment`, `feedback` or `tell the model
    /// why`.
    pub label: String,
    /// The words so far.
    pub text: String,
}

/// The preview the card shows: the first diff hunk of an edit, or the text
/// a preview carried, when it still describes the args on the card.
#[derive(Serialize, PartialEq, Debug)]
struct PreviewVm {
    /// `"diff"` for an edit's or a write's preview, `"text"` otherwise.
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    text: String,
    /// The revision the preview was taken at, when the daemon named one.
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<String>,
}

/// One option of a card that speaks in options.
#[derive(Serialize)]
struct ChoiceVm {
    label: String,
    description: String,
}

/// The standing answer the always line offers, at the breadth and scope
/// `tab` left it on: the same build the `a` key sends.
#[derive(Serialize)]
struct GrantVm {
    scope: rb_ipc::ApprovalScope,
    #[serde(skip_serializing_if = "Option::is_none")]
    breadth: Option<GrantBreadth>,
    /// The breadths this call's grant offers, narrowest first.
    breadths: Vec<GrantBreadth>,
    words: String,
}

/// One top-level argument of a call, as JSON text with its `null`s: the vm's
/// `args` reaches Lua with `null` as nil, which drops the name (or the
/// inner key) from what a card can show.
#[derive(Serialize)]
struct ArgTextVm {
    name: String,
    json: String,
}

/// The arguments of a call the shipped card has no body of its own for, one
/// entry per name in sorted order, as text. `None` for the calls with a
/// body of their own, and for arguments that are not an object.
fn arg_texts(tool: &str, args: &serde_json::Value) -> Option<Vec<ArgTextVm>> {
    if matches!(
        tool,
        "shell" | "web_fetch" | "web_search" | "edit_file" | "write_file" | "exit_plan"
    ) {
        return None;
    }
    let mut named: Vec<_> = args
        .as_object()?
        .iter()
        .map(|(name, value)| ArgTextVm {
            name: name.clone(),
            json: serde_json::to_string(value)
                .unwrap_or_else(|_| "\u{2039}value could not be shown\u{203a}".to_string()),
        })
        .collect();
    named.sort_by(|a, b| a.name.cmp(&b.name));
    Some(named)
}

/// The approval card as `rb.ui.approval.view` returns it (version 1): what
/// the Lua card draws from and answers, as one plain table. `None` fields
/// are absent, so Lua reads them as `nil`.
#[derive(Serialize)]
pub struct ApprovalVm {
    v: u8,
    id: String,
    session_id: String,
    batch: BatchVm,
    #[serde(skip_serializing_if = "Option::is_none")]
    requester: Option<String>,
    tool: String,
    verb: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    args: serde_json::Value,
    /// The arguments of a call with no body of its own, as JSON text.
    #[serde(skip_serializing_if = "Option::is_none")]
    arg_text: Option<Vec<ArgTextVm>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    /// The cwd as the where row shows it: relative to the home the user
    /// knows (`~/…`), uncut — the card folds it to its width.
    #[serde(skip_serializing_if = "Option::is_none", rename = "where")]
    where_path: Option<String>,
    inside_workspace: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// What the auto reviewer made of the call, as the daemon sent it: the
    /// card renders the outcome, the cause and the reviewer's sentence from
    /// these fields and never from `reason`.
    #[serde(skip_serializing_if = "Option::is_none")]
    auto_review: Option<rb_schema::approval::AutoReviewSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
    /// The call needs the owner by policy (plan mode): a Lua card warns.
    plan_gate: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    preview: Option<PreviewVm>,
    /// The transcript above the card shows a rendered preview of the call.
    transcript_preview: bool,
    choices: Vec<ChoiceVm>,
    /// The argument a Lua card may let the user edit before approving.
    #[serde(skip_serializing_if = "Option::is_none")]
    editable: Option<String>,
    /// The user already edited `editable`, and `args` holds their version.
    edited: bool,
    expanded: bool,
    /// A call an MCP client waits on, not a turn the session paused.
    served: bool,
    /// The rule ids that matched the call, for the `?` rows.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    matched_rules: Vec<String>,
    /// The words being typed on the card (`t`), when any are.
    #[serde(skip_serializing_if = "Option::is_none")]
    feedback: Option<FeedbackVm>,
    /// The `?` rows are up.
    details: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    grant: Option<GrantVm>,
}

impl ApprovalVmInputs {
    /// The card as `rb.ui.approval.view` shows it, built with the same
    /// functions the answers judge with. `None` when no card waits.
    pub(crate) fn vm(&self) -> Option<ApprovalVm> {
        let item = self.item.as_ref()?;
        let cwd = item.cwd.clone().or_else(|| self.session_cwd.clone());
        let (verb, target) = title_parts(item, self.session_cwd.as_deref());
        // The plan card's title is the card's own words; the vm still
        // names the act.
        let verb = if item.tool_name == "exit_plan" {
            "review".to_string()
        } else {
            verb
        };
        let choice = &self.grant;
        let scope_offered = match choice.scope {
            rb_ipc::ApprovalScope::Project => self.scope_project,
            _ => self.scope_session,
        };
        // The always line shows when the card has no options of its own,
        // the scope is offered and the grant has words: the vm's `grant`
        // is that line as data. An edited call shows none — the grants the
        // daemon sent described the original arguments.
        let standing = standing_answer(item, choice);
        let grant = if item.choices.is_empty() && scope_offered && !item.edited {
            standing.words.as_deref().map(|words| GrantVm {
                scope: choice.scope,
                breadth: standing.breadth,
                breadths: offered_breadths(item),
                words: words.to_string(),
            })
        } else {
            None
        };
        let preview = valid_preview(item).map(|preview| PreviewVm {
            kind: if item.tool_name == "edit_file" || item.tool_name == "write_file" {
                "diff"
            } else {
                "text"
            },
            path: str_arg(&item.args, &["path", "file_path", "file"]),
            text: preview.text.clone(),
            revision: preview.revision.clone(),
        });
        Some(ApprovalVm {
            v: 1,
            id: item.approval_id.clone(),
            session_id: item.session_id.clone(),
            batch: BatchVm {
                index: 1,
                count: self.count,
            },
            requester: self.requester.clone(),
            tool: item.tool_name.clone(),
            verb,
            target,
            args: item.args.clone(),
            arg_text: arg_texts(&item.tool_name, &item.args),
            cwd: cwd.clone(),
            where_path: cwd
                .as_deref()
                .map(|cwd| where_display(cwd, std::env::var("HOME").ok().as_deref())),
            inside_workspace: inside_workspace(cwd.as_deref(), &self.workspace_roots),
            reason: why_sentence(item.reason.as_deref()),
            auto_review: item.auto_review.clone(),
            mode: item.mode.clone(),
            plan_gate: item.mode.as_deref() == Some("plan"),
            preview,
            transcript_preview: item.has_preview,
            choices: item
                .choices
                .iter()
                .map(|option| ChoiceVm {
                    label: option.label.clone(),
                    description: choice_description(option.choice).to_string(),
                })
                .collect(),
            editable: item.editable.clone(),
            edited: item.edited,
            expanded: self.expanded,
            served: item.served,
            matched_rules: item.matched_rules.clone(),
            feedback: self.feedback.clone(),
            details: self.details,
            grant,
        })
    }
}

impl TuiRuntime {
    /// The front card's vm as JSON — what the Lua card and a replacement
    /// draw from — with a hash of the bytes, so a replacement's `update`
    /// frames fire only when what the card shows changed. `None` when no
    /// batch waits.
    pub(super) fn approval_front_vm(&self) -> Option<std::sync::Arc<(serde_json::Value, u64)>> {
        // The revision the vm is keyed on: a snapshot nothing has touched
        // since it was serialized has a generation, and the vm is built
        // again only when that or the card's own state moves.
        let rev = (!self.snapshot.is_dirty()).then(|| crate::lua::ApprovalVmRev {
            generation: self.snapshot.generation(),
            expanded: self.surface.approval_expanded,
            details: self.surface.approval_details,
            grant: self.surface.approval_grant,
            text: self.surface.approval_text,
            feedback: self.surface.approval_feedback.clone(),
        });
        self.lua.approval_frame_vm(rev, || {
            let vm = self.current_approval_inputs()?.vm()?;
            let json = serde_json::to_value(&vm).ok()?;
            let bytes = serde_json::to_string(&json).ok()?;
            let mut hasher = DefaultHasher::new();
            hasher.write(bytes.as_bytes());
            Some((json, hasher.finish()))
        })
    }

    /// How tall the card wants to be: its rows plus the two border rows,
    /// never more than half the screen (so the transcript the call answers
    /// to stays visible), at least enough for a where row and a body. The
    /// Lua card answers the rows; when it cannot, the fallback card's rows
    /// do.
    pub(super) fn approval_card_height(&self, area: Rect, width: u16) -> u16 {
        let rows = match self
            .approval_front_vm()
            .and_then(|vm| self.lua.approval_card(&vm.0, vm.1, width))
        {
            Some(content) => content.rows.len() as u16 + 2,
            None => self
                .approval_fallback_content()
                .map_or(0, |content| content.rows.len() as u16 + 2),
        };
        let max = (area.height / 2).max(9);
        rows.clamp(8, max)
    }

    /// Draw the card into `rect` (the input panel's grown rect), painting
    /// the chrome and the content, and record whether what it drew is
    /// reviewable: the id a positive answer then requires. The rows come
    /// from the Lua card; when it answered none, the fallback card draws.
    pub(super) fn draw_approval_card(&mut self, frame: &mut ratatui::Frame, rect: Rect) {
        let Some(item) = self.snapshot.approval.batch.first().cloned() else {
            return;
        };
        let Some(content) = self
            .approval_front_vm()
            .and_then(|vm| self.lua.approval_card(&vm.0, vm.1, rect.width))
        else {
            self.draw_approval_fallback(frame, rect);
            return;
        };
        let themes = self.lua.registries.themes.lock().unwrap();
        let offset = self
            .surface
            .scroll_offsets
            .get("input")
            .copied()
            .unwrap_or(0) as usize;
        let rects = paint_card_chrome(
            frame,
            rect,
            &content,
            &themes,
            Some((offset, content.rows.len())),
        );
        // The full card is up: whatever fallback drew before it is gone.
        self.surface.approval_fallback = false;

        // The content stack, scrolled by j/k, clipped to what fit.
        let inner = rects.inner;
        if inner.is_empty() {
            paint_too_small(frame, rect, &themes);
            self.surface.approval_reviewable = None;
            self.surface.approval_rect = rect;
            return;
        }
        // Reviewable: the card fits, and what it shows is what the user
        // authorizes — a where row, at least three rows of body, and the
        // always line when one is offered.
        let room = inner.height as usize;
        let min_inner = 1 + 3 + usize::from(content.always_offered);
        let reviewable = rect.width >= 31 && room >= min_inner;
        // A card that cannot fit its layout still names the call: the body
        // comes first, so a tiny terminal shows the command, not chrome.
        let body = content.body_start;
        let cramped = !reviewable && body > 0 && body < content.rows.len();
        let reordered: Vec<Row> = if cramped {
            let mut rows = content.rows[body..].to_vec();
            rows.extend(content.rows[..body].iter().cloned());
            rows
        } else {
            Vec::new()
        };
        let shown: &[Row] = if cramped { &reordered } else { &content.rows };
        let total = shown.len();
        // The caret of the words being typed, as a row of what is shown: a
        // cramped card shows the body first, and the row moved with it.
        let caret_row = content.caret.map(|(row, cells)| {
            let row = match cramped {
                true if row >= body => row - body,
                true => row + (content.rows.len() - body),
                false => row,
            };
            (row, cells)
        });
        let mut scroll = offset.min(total.saturating_sub(room));
        // The words being typed stay in view: a tall card scrolls to the
        // caret's row rather than hide the field the keys go to.
        if let Some((row, _)) = caret_row {
            if row < scroll {
                scroll = row;
            } else if row >= scroll + room {
                scroll = row + 1 - room;
            }
        }
        // Keep the offset where the card shows it: a `j` held past the end
        // must not leave a `k` that scrolls nothing.
        if scroll != offset {
            self.surface
                .scroll_offsets
                .insert("input".to_string(), scroll as u16);
        }
        let lines: Vec<ratatui::text::Line<'static>> = shown
            .iter()
            .skip(scroll)
            .take(room)
            .map(|row| ratatui_line(row, &themes))
            .collect();
        if !lines.is_empty() {
            frame.render_widget(ratatui::widgets::Paragraph::new(lines), inner);
        }
        // A field being typed in proposes the terminal cursor on its caret.
        // Otherwise the card proposes none.
        let caret = caret_row.and_then(|(row, cells)| {
            let row = u16::try_from(row.checked_sub(scroll)?).ok()?;
            let cells = u16::try_from(cells).ok()?;
            (row < inner.height && cells < inner.width)
                .then(|| ratatui::layout::Position::new(inner.x + cells, inner.y + row))
        });
        drop(themes);
        if let Some(cell) = caret {
            super::inspection::cursor(
                super::inspection::CursorOwner::Approval,
                cell,
                self.input_cursor_style(),
            );
        }
        self.surface.approval_reviewable = reviewable.then(|| item.approval_id.clone());
        self.surface.approval_rect = rect;
    }

    /// Refresh the approval card mirror (`rb.ui.approval.view`) from what
    /// the runtime holds: the front card, where it runs and the state of
    /// the card's keys. The copy is one item while a batch waits and one
    /// assignment when it drains.
    pub(super) fn publish_approvals(&mut self) {
        let Ok(mut approvals) = self.lua.registries.approvals.lock() else {
            return;
        };
        match self.current_approval_inputs() {
            Some(inputs) => *approvals = inputs,
            None if approvals.item.is_some() => *approvals = ApprovalVmInputs::default(),
            None => {}
        }
    }

    /// The vm inputs of the batch's front card as the runtime holds it now,
    /// or `None` when no batch waits: the copy the mirror publishes, and
    /// the one a Lua answer is rebuilt against at the send.
    pub(super) fn current_approval_inputs(&self) -> Option<ApprovalVmInputs> {
        let batch = &self.snapshot.approval.batch;
        let front = batch.first()?;
        Some(ApprovalVmInputs {
            item: Some(front.clone()),
            count: batch.len(),
            requester: requester(front, &self.snapshot.runs.by_id),
            session_cwd: self.snapshot.working_dir.clone(),
            workspace_roots: self.snapshot.workspace_roots.clone(),
            scope_session: self.scope_offered(rb_ipc::ApprovalScope::Session),
            scope_project: self.scope_offered(rb_ipc::ApprovalScope::Project),
            expanded: self.surface.approval_expanded,
            grant: self.surface.approval_grant,
            feedback: self.surface.approval_feedback.as_deref().map(|text| {
                let label = match self.surface.approval_text {
                    crate::state::ApprovalText::Comment => "comment",
                    crate::state::ApprovalText::Plan => "feedback",
                    crate::state::ApprovalText::Deny => "tell the model why",
                };
                FeedbackVm {
                    label: label.to_string(),
                    text: text.to_string(),
                }
            }),
            details: self.surface.approval_details,
        })
    }

    /// The fallback card's content: the title, the call itself, and the
    /// three keys, nothing else.
    fn approval_fallback_content(&self) -> Option<CardContent> {
        let item = self.snapshot.approval.batch.first()?;
        Some(CardContent {
            title: card_title(item, self.snapshot.working_dir.as_deref()),
            title_right: title_right(
                self.snapshot.approval.batch.len(),
                requester(item, &self.snapshot.runs.by_id),
            ),
            rows: fallback_call_row(item).into_iter().collect(),
            footer: fallback_footer(),
            warn_border: item.mode.as_deref() == Some("plan"),
            border: crate::win_geometry::WinBorder::Rounded,
            always_offered: false,
            body_start: 0,
            caret: None,
        })
    }

    /// Draw the minimal fallback card into `rect`: the title, the batch, the
    /// call itself and the three keys that still answer, nothing else. It
    /// draws when the Lua card is missing or broken, so a broken card can
    /// never leave the user without an answer. `y` still requires what it
    /// requires of the full card: the draw names the card reviewable only
    /// when the row naming the call fits — a fallback that shows no call
    /// invites no approval, and only `n` and Esc answer.
    pub fn draw_approval_fallback(&mut self, frame: &mut ratatui::Frame, rect: Rect) {
        let Some(item) = self.snapshot.approval.batch.first().cloned() else {
            return;
        };
        let Some(content) = self.approval_fallback_content() else {
            return;
        };
        let themes = self.lua.registries.themes.lock().unwrap();
        let rects = paint_card_chrome(frame, rect, &content, &themes, None);
        self.surface.approval_fallback = true;
        let named = !content.rows.is_empty() && !rects.inner.is_empty();
        if rects.inner.is_empty() {
            paint_too_small(frame, rect, &themes);
        }
        if named {
            let lines: Vec<_> = content
                .rows
                .iter()
                .map(|row| ratatui_line(row, &themes))
                .collect();
            frame.render_widget(ratatui::widgets::Paragraph::new(lines), rects.inner);
        }
        let reviewable = rect.width >= 31 && named;
        self.surface.approval_reviewable = reviewable.then(|| item.approval_id.clone());
        self.surface.approval_rect = rect;
    }

    /// Settle who owns the card this frame: a replacement that is in, or a
    /// card one handed back, leaves the native card nothing and the
    /// `approval` keymap mode off; a card a replacement was driving comes
    /// back to the native one here, entering the mode the arrival event
    /// usually enters (a replacement that left between events, a
    /// `card.close` from Lua). A batch that waits with no replacement
    /// around is the events' business, not the draw's: a Lua card window
    /// (`rb.ui.win` with `card = true`) owns the card exactly by the mode
    /// staying off. Called at the top of the draw, before anything measures
    /// against the mode.
    pub(super) fn reconcile_approval_replacement(&mut self) {
        let replaced = self.lua.approval_replaced();
        let pending = !self.snapshot.approval.batch.is_empty();
        let front = self
            .snapshot
            .approval
            .batch
            .first()
            .map(|item| item.approval_id.clone());
        // A decline holds only while its card is the front one: a batch
        // that moves on clears it, and the replacement takes the new front.
        if self.surface.approval_card_declined.is_some()
            && self.surface.approval_card_declined.as_deref() != front.as_deref()
        {
            self.surface.approval_card_declined = None;
        }
        let native = !replaced || self.surface.approval_card_declined.is_some();
        // Only a handback enters the mode here: the frame before, a
        // replacement was drawing this card.
        let handback = self.surface.approval_card_shown.is_some();
        if native {
            if handback && pending && self.surface.mode != "approval" {
                self.surface.mode_before_approval = Some(self.surface.mode.clone());
                self.surface.mode = "approval".to_string();
                self.surface.approval_expanded = false;
                self.surface.scroll_offsets.remove("input");
                // The card takes keys from here, and the user may be
                // typing: a `y` meant for the input must not approve.
                self.surface.approval_quiet =
                    crate::state::KeyQuiet::with_gap(self.ui_now(), self.timing().approval_quiet);
            }
        } else if self.surface.mode == "approval" {
            // A replacement owns the card: the approval keys are off, and
            // the native card did not draw, so nothing it drew is
            // reviewable.
            self.surface.mode = self
                .surface
                .mode_before_approval
                .take()
                .unwrap_or_else(|| "insert".to_string());
        }
        if !native {
            self.surface.approval_reviewable = None;
        }
    }

    /// One frame of a replaced card: `show` when the front card changed,
    /// `update` when its vm did, `hide` when it goes — a batch that
    /// drains, a front that moves, or the card the replacement handed back
    /// with `close`. `input_rect` is the input panel's rect: the panel
    /// does not grow under a replacement, so that rect is the card's
    /// anchor, and a replacement that wants the room the native card takes
    /// opens its own window.
    pub(super) fn drive_approval_replacement(&mut self, input_rect: Rect) {
        let replaced = self.lua.approval_replaced();
        let front = self
            .snapshot
            .approval
            .batch
            .first()
            .map(|item| item.approval_id.clone());
        let declined =
            self.surface.approval_card_declined.as_deref() == front.as_deref() && front.is_some();
        // The card a replacement holds: the front one, unless the batch
        // drained or the replacement handed this one back.
        let held = if replaced && front.is_some() && !declined {
            front.clone()
        } else {
            None
        };
        if held.as_deref() != self.surface.approval_card_shown.as_deref() {
            if let Some(gone) = self.surface.approval_card_shown.take() {
                self.lua.approval_replacement_hide(&gone);
            }
            if let Some(new) = held {
                self.surface.approval_card_shown = Some(new);
                self.surface.approval_card_key = 0;
            }
        }
        let Some(id) = self.surface.approval_card_shown.clone() else {
            return;
        };
        let Some(front_vm) = self.approval_front_vm() else {
            return;
        };
        let (vm, key) = (&front_vm.0, front_vm.1);
        if self.surface.approval_card_key != key {
            let opening = self.surface.approval_card_key == 0;
            self.surface.approval_card_key = key;
            let failed = if opening {
                self.lua.approval_replacement_show(vm, &id, input_rect)
            } else {
                self.lua.approval_replacement_update(vm, &id, input_rect)
            };
            // A `show` or `update` that raised or hit its deadline left a
            // card nothing drew and no key answers: this one card goes
            // back to the native card, as `card.close` does. The next
            // frame's reconcile enters the mode (the error's toast asks
            // for that frame).
            if failed {
                self.surface.approval_card_declined = Some(id);
            }
        }
    }
}

/// The call itself, one row of the fallback card: the command a shell runs,
/// the plan it asks to review, the file it touches. What a `y` authorizes —
/// a fallback that names no call invites no approval.
fn fallback_call_row(item: &ApprovalRequestView) -> Option<Row> {
    let text = match item.tool_name.as_str() {
        "shell" => str_arg(&item.args, &["cmd", "command"]),
        "exit_plan" => str_arg(&item.args, &["plan"]),
        _ => str_arg(&item.args, &["path", "file_path", "file"]),
    }?;
    Some(vec![(visible_bidi(&text), "ui.text".to_string())])
}

/// `text` with each Unicode bidirectional control (U+202A-U+202E,
/// U+2066-U+2069) shown as its code point: the controls reorder what is
/// drawn around them, so a path or a command could read as another. The Lua
/// card does the same (`rb.ui.visible`).
pub(crate) fn visible_bidi(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' => {
                format!("\u{2039}U+{:04X}\u{203a}", c as u32)
            }
            other => other.to_string(),
        })
        .collect()
}

/// The fallback card's one-key choices: the three answers that still work
/// when nothing else does.
fn fallback_footer() -> Row {
    let mut row = Vec::new();
    for (at, (key, desc)) in [("y", "approve"), ("n", "deny"), ("esc", "deny")]
        .into_iter()
        .enumerate()
    {
        if at > 0 {
            row.push((" · ".to_string(), "ui.key.desc".to_string()));
        }
        row.push((key.to_string(), "ui.key".to_string()));
        row.push((format!(" {desc}"), "ui.key.desc".to_string()));
    }
    row
}

/// The card's chrome: the window frame with the title and the footer, and
/// the title's right side on the top border. Both cards share it — the
/// border the content named, and the approval groups for the chrome's own
/// styles. Returns the rects it painted into.
fn paint_card_chrome(
    frame: &mut ratatui::Frame,
    rect: Rect,
    content: &CardContent,
    themes: &ThemeRegistry,
    scrolled: Option<(usize, usize)>,
) -> crate::win_geometry::WinRects {
    let border = content.border.clone();
    let rects = crate::win_geometry::chrome_rects(
        rect,
        &border,
        crate::win_geometry::Padding::default(),
        true,
        true,
    );
    let border_style = if content.warn_border {
        format!(
            "ui.approval.border.warn+{}",
            super::overlay::FOCUSED_BORDER_STYLE
        )
    } else {
        "ui.approval.border".to_string()
    };
    let title = line_node(vec![(
        content.title.clone(),
        "ui.approval.title".to_string(),
    )]);
    let footer = line_node(content.footer.clone());
    super::overlay::paint_window(
        frame,
        &rects,
        &super::overlay::WinChrome {
            border: &border,
            title: Some(&title),
            title_pos: LineAlign::Left,
            footer: (!content.footer.is_empty()).then_some(&footer),
            footer_pos: LineAlign::Left,
            normal: "panel.empty",
            border_style: &border_style,
            title_style: "ui.approval.title",
            footer_style: "ui.footer",
            focused: true,
            focus_border: None,
            padded: false,
        },
        themes,
    );
    // The right side of the top border: `1 of N` and the requester, and
    // where a card taller than its room is scrolled to.
    let mut right = content.title_right.clone();
    if let Some((offset, total)) = scrolled {
        let room = rects.inner.height as usize;
        if total > room && room > 0 {
            let first = offset.min(total - room) + 1;
            let position = format!("rows {first}-{} of {total}", first + room - 1);
            let joined = if right.is_empty() {
                position
            } else {
                format!("{right} · {position}")
            };
            // Never over the title: a card too narrow for both keeps the
            // title.
            let taken = content.title.chars().count() + joined.chars().count() + 6;
            if taken <= rect.width as usize {
                right = joined;
            }
        }
    }
    if !right.is_empty()
        && let Some(title_rect) = rects.title
    {
        let mut label = super::overlay::plain_label(right, ratatui::style::Style::new());
        label.line = super::overlay::edge_label(&label.line, true);
        label.pos = LineAlign::Right;
        label.style = themes.to_ratatui_style("ui.approval.title.right");
        super::overlay::paint_edge_label(frame, title_rect, &label, themes);
    }
    rects
}

/// The line a card draws when it has no room for anything else: nothing
/// answers it with a positive key, and the user is told why.
pub(super) fn too_small_notice() -> &'static str {
    "terminal too small to answer"
}

/// One line of [`too_small_notice`] at the bottom of `rect`, as wide as the
/// rect is (the rest is cut).
pub(super) fn paint_too_small(frame: &mut ratatui::Frame, rect: Rect, themes: &ThemeRegistry) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let line = ratatui::text::Line::styled(too_small_notice(), themes.to_ratatui_style("ui.warn"));
    // The bottom row: the title on the top border stays what names the
    // call.
    let row = Rect {
        y: rect.y + rect.height - 1,
        height: 1,
        ..rect
    };
    frame.render_widget(ratatui::widgets::Clear, row);
    frame.render_widget(ratatui::widgets::Paragraph::new(line), row);
}

/// A string argument of the call, whichever key it sits under.
fn str_arg(args: &serde_json::Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| args.get(k).and_then(|v| v.as_str()).map(str::to_string))
}

/// The card's title in its two parts: the verb (what the call does) and
/// the target it does it to (what it names), which the title shows as
/// `"<verb> <target>"` and the approval vm as `verb` and `target`. An
/// edit's target carries its counts when a valid preview names them. The
/// plan card is the exception: its title has been its own words since
/// before the vm existed, so the pair is the title and no target, and the
/// vm names the act (`verb` below) separately.
fn title_parts(item: &ApprovalRequestView, session_cwd: Option<&str>) -> (String, Option<String>) {
    let rel = |path: &str| -> String {
        session_cwd
            .map(|base| base.trim_end_matches('/').to_string())
            .and_then(|base| path.strip_prefix(&format!("{base}/")).map(str::to_string))
            .unwrap_or_else(|| path.to_string())
    };
    let path = || str_arg(&item.args, &["path", "file_path", "file"]);
    match item.tool_name.as_str() {
        "shell" => ("run".to_string(), Some("shell".to_string())),
        "exit_plan" => ("the plan".to_string(), None),
        "read_file" => (
            "read".to_string(),
            Some(path().map(|p| rel(&p)).unwrap_or_default()),
        ),
        "write_file" => (
            "write".to_string(),
            Some(path().map(|p| rel(&p)).unwrap_or_default()),
        ),
        "edit_file" => {
            let Some(path) = path() else {
                return (item.tool_name.clone(), None);
            };
            let counts = valid_preview(item)
                .and_then(|preview| preview.text.lines().nth(1))
                .and_then(|header| {
                    let mut words = header.split_whitespace();
                    words.next();
                    match (words.next(), words.next()) {
                        (Some(added), Some(removed)) => Some(format!(" {added} {removed}")),
                        _ => None,
                    }
                });
            (
                "edit".to_string(),
                Some(format!("{}{}", rel(&path), counts.unwrap_or_default())),
            )
        }
        other => (other.to_string(), None),
    }
}

/// The card's title: the verb plus the target the call touches. The
/// fallback card's own; the Lua card builds the same words from the vm's
/// `verb` and `target`.
fn card_title(item: &ApprovalRequestView, session_cwd: Option<&str>) -> String {
    let (verb, target) = title_parts(item, session_cwd);
    target.map_or(verb.clone(), |target| {
        format!("{verb} {}", visible_bidi(&target))
    })
}

/// `1 of N` when a batch waits, with the requester when a child asked. The
/// fallback card's own; the Lua card builds the same words from the vm's
/// `batch` and `requester`.
fn title_right(batch: usize, requester: Option<String>) -> String {
    let count = if batch > 1 {
        format!("1 of {batch}")
    } else {
        String::new()
    };
    match requester {
        Some(name) if count.is_empty() => format!("child: {name}"),
        Some(name) => format!("{count} · child: {name}"),
        None => count,
    }
}

/// The agent id a reason's `Agent …(<id>)` prefix names, as its run is
/// known: the alias or focus a user reads, else the id.
fn requester(
    item: &ApprovalRequestView,
    runs: &BTreeMap<String, serde_json::Value>,
) -> Option<String> {
    let reason = item.reason.as_deref()?;
    let rest = reason.strip_prefix("Agent ")?;
    let open = rest.find('(')?;
    let close = rest[open..].find(')')? + open;
    let id = &rest[open + 1..close];
    let name = runs
        .get(id)
        .and_then(|run| {
            ["alias", "focus", "agent_id"]
                .iter()
                .find_map(|key| run.get(key).and_then(|v| v.as_str()))
        })
        .unwrap_or(id);
    Some(name.to_string())
}

/// The cwd as the where row shows it: relative to the home the user knows,
/// uncut — the card folds it to its width.
fn where_display(cwd: &str, home: Option<&str>) -> String {
    home.map(|home| home.trim_end_matches('/'))
        .and_then(|home| cwd.strip_prefix(home))
        .map(|rest| format!("~{rest}"))
        .unwrap_or_else(|| cwd.to_string())
}

/// The preview when it still describes the args on the card.
fn valid_preview(item: &ApprovalRequestView) -> Option<&rb_schema::approval::ApprovalPreview> {
    let preview = item.preview.as_ref()?;
    if item.edited
        || serde_json::to_string(&preview.args).ok() != serde_json::to_string(&item.args).ok()
    {
        return None;
    }
    Some(preview)
}

/// The why sentence: the reason without the requester prefix the title
/// already shows, cut at its first full stop.
fn why_sentence(reason: Option<&str>) -> Option<String> {
    let reason = reason?.trim();
    let stripped = reason
        .strip_prefix("Agent ")
        .and_then(|rest| rest.find(')').map(|end| &rest[end + 1..]))
        .unwrap_or(reason)
        .trim_start_matches([' ', ':', ','])
        .trim();
    let sentence = stripped.split(". ").next().unwrap_or(stripped);
    (!sentence.is_empty()).then(|| sentence.to_string())
}

/// Why `edited` cannot become the input of `item`'s call. The daemon runs
/// the same check before the call runs
/// (`rb_agent::turn::edit::check_edit`, which this mirrors — rb-tui links
/// no agent code) and fails closed, leaving the batch pending: a client
/// that sent such an edit would strand the card, so the check runs here
/// first. Only the editable argument may change, and it must stay text.
pub(crate) fn check_edit(
    item: &ApprovalRequestView,
    edited: &serde_json::Value,
) -> Result<(), String> {
    let Some(field) = item.editable.as_deref() else {
        return Err("this call takes no edited args".to_string());
    };
    let tool = item.tool_name.as_str();
    let (Some(before), Some(after)) = (item.args.as_object(), edited.as_object()) else {
        return Err("an edited input must be a table of the call's arguments".to_string());
    };
    if !after.get(field).is_some_and(serde_json::Value::is_string) {
        return Err(format!("the edited input has no text `{field}`"));
    }
    let same_rest = before
        .iter()
        .filter(|(key, _)| key.as_str() != field)
        .count()
        == after
            .iter()
            .filter(|(key, _)| key.as_str() != field)
            .count()
        && before
            .iter()
            .filter(|(key, _)| key.as_str() != field)
            .all(|(key, value)| after.get(key) == Some(value));
    if !same_rest {
        return Err(format!(
            "only `{field}` may change in an edited {tool} input"
        ));
    }
    Ok(())
}

/// The standing answer at one stop of the always line, as one build for
/// everyone that names it: the words the line shows and the breadth the
/// decision the `a` key (or `rb.ui.approval.answer` with
/// `kind = "always"`) carries. `breadth` is `None` only when the call came
/// with no grant data at all, which leaves the breadth to the grant the
/// daemon offered.
pub(crate) struct StandingAnswer {
    pub breadth: Option<GrantBreadth>,
    /// The words of the always line, or `None` when the call names nothing
    /// the words could quote (a shell card with no command argument): no
    /// always line shows and no `words` reaches the vm.
    pub words: Option<String>,
}

/// The standing answer at the breadth and scope `choice` (what `tab` left
/// it on). The card's always line, the approval vm's `grant` and the
/// decision the `a` key sends are all built here, so the three can never
/// disagree about what a standing answer allows.
pub(crate) fn standing_answer(
    item: &ApprovalRequestView,
    choice: &crate::state::ApprovalGrantChoice,
) -> StandingAnswer {
    let command = || str_arg(&item.args, &["cmd", "command"]);
    let (breadth, words) = match item.grants.as_ref().and_then(|g| g.tool.as_ref()) {
        // A pattern grant: the breadth the choice names, and its words.
        Some(ApprovalToolGrant::CommandPrefix { program, args, .. }) => match choice.breadth {
            GrantBreadth::Exact => (Some(choice.breadth), command().map(|c| format!("“{c}”"))),
            GrantBreadth::Prefix => (
                Some(choice.breadth),
                Some(format!(
                    "“{} …”",
                    std::iter::once(program.as_str())
                        .chain(args.iter().map(String::as_str))
                        .collect::<Vec<_>>()
                        .join(" ")
                )),
            ),
            GrantBreadth::Program => (Some(choice.breadth), Some(format!("“{program} …”"))),
        },
        // Every other grant is what it is: one breadth, its own words.
        Some(ApprovalToolGrant::ExactCommand { command, .. }) => {
            (Some(GrantBreadth::Exact), Some(format!("“{command}”")))
        }
        Some(ApprovalToolGrant::Host { host, .. }) => {
            (Some(GrantBreadth::Exact), Some(host.clone()))
        }
        Some(ApprovalToolGrant::WriteDirectory { directory, .. }) => (
            Some(GrantBreadth::Exact),
            Some(format!("writes under {}", directory.display())),
        ),
        Some(ApprovalToolGrant::WholeTool { tool }) => {
            (Some(GrantBreadth::Exact), Some(tool.clone()))
        }
        None => (None, Some(item.tool_name.clone())),
    };
    StandingAnswer { breadth, words }
}

/// The breadths a standing answer for this call may name, narrowest first:
/// a pattern grant with subcommand words offers all three, one without
/// them skips prefix, any other grant offers only the one it is, and a
/// call with no grant data offers none to choose.
pub(crate) fn offered_breadths(item: &ApprovalRequestView) -> Vec<GrantBreadth> {
    match item.grants.as_ref().and_then(|g| g.tool.as_ref()) {
        Some(ApprovalToolGrant::CommandPrefix { args, .. }) if args.is_empty() => {
            vec![GrantBreadth::Exact, GrantBreadth::Program]
        }
        Some(ApprovalToolGrant::CommandPrefix { .. }) => vec![
            GrantBreadth::Exact,
            GrantBreadth::Prefix,
            GrantBreadth::Program,
        ],
        Some(
            ApprovalToolGrant::ExactCommand { .. }
            | ApprovalToolGrant::Host { .. }
            | ApprovalToolGrant::WriteDirectory { .. }
            | ApprovalToolGrant::WholeTool { .. },
        ) => vec![GrantBreadth::Exact],
        None => Vec::new(),
    }
}

/// Whether the call runs inside a workspace root, as the where row judges
/// it: the cwd the daemon named against the roots. A call that names no
/// cwd, or a session with no roots, is not said to be outside.
fn inside_workspace(cwd: Option<&str>, roots: &[crate::state::WorkspaceRootView]) -> bool {
    let Some(cwd) = cwd else {
        return true;
    };
    roots.is_empty()
        || roots.iter().any(|root| {
            let root = root.path.trim_end_matches('/');
            cwd == root || cwd.starts_with(&format!("{root}/"))
        })
}

/// What the option `choice` of a card that speaks in options does, as one
/// plain sentence for the approval vm.
fn choice_description(choice: rb_ipc::ApprovalChoice) -> &'static str {
    match choice {
        ApprovalChoice::PlanRegular => "approve the plan and run in regular mode",
        ApprovalChoice::PlanAuto => "approve the plan and run in auto mode",
        ApprovalChoice::PlanFresh => "approve the plan and start a fresh session from it",
        ApprovalChoice::PlanKeep => "keep planning; the feedback goes back to the model",
    }
}

/// A card row as a chrome label line.
fn line_node(row: Row) -> LineNode {
    LineNode {
        id: None,
        spans: row
            .into_iter()
            .map(|(text, style)| TextNode {
                fg: None,
                bg: None,
                id: None,
                text,
                style: Some(style),
                min_width: None,
                caret: false,
            })
            .collect(),
        style: None,
        align: Default::default(),
        fill: None,
    }
}

/// A card row as a ratatui line, its style names resolved.
fn ratatui_line(row: &Row, themes: &ThemeRegistry) -> ratatui::text::Line<'static> {
    ratatui::text::Line::from(
        row.iter()
            .map(|(text, style)| {
                ratatui::text::Span::styled(text.clone(), themes.to_ratatui_style(style))
            })
            .collect::<Vec<_>>(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell_item(command: &str) -> ApprovalRequestView {
        ApprovalRequestView {
            grants: None,
            cwd: Some("/home/u/proj".to_string()),
            approval_id: "a1".to_string(),
            session_id: "s1".to_string(),
            tool_name: "shell".to_string(),
            args: serde_json::json!({ "command": command }),
            reason: Some("Plan mode: the model wants to run the tests. See more.".to_string()),
            mode: Some("plan".to_string()),
            matched_rules: vec!["shell.allow".to_string()],
            created_at: 0,
            has_preview: false,
            preview: None,
            choices: vec![],
            editable: Some("command".to_string()),
            edited: false,
            served: false,
            auto_review: None,
        }
    }

    /// The vm carries the auto reviewer's data as the daemon sent it, and
    /// leaves it out when there is none: the card renders from it and never
    /// parses `reason`.
    #[test]
    fn the_vm_carries_the_auto_review() {
        use rb_schema::approval::{AutoReviewOutcome, AutoReviewSummary};
        let review = AutoReviewSummary {
            outcome: AutoReviewOutcome::Deferred,
            cause: "uncertain".into(),
            cause_text: "the reviewer wants your decision and gave no reason".into(),
            explanation: None,
            attempts: Vec::new(),
            permission_reason: None,
            provider: "p".into(),
            model: "m".into(),
            elapsed_ms: 1,
        };
        let mut item = shell_item("curl -s https://example.com");
        item.auto_review = Some(review.clone());
        let vm = vm_inputs(item).vm().expect("a card");
        assert_eq!(vm.auto_review, Some(review));
        let json = serde_json::to_value(&vm).unwrap();
        assert_eq!(json["auto_review"]["outcome"], "deferred");
        assert_eq!(json["auto_review"]["cause"], "uncertain");
        assert!(json["auto_review"].get("explanation").is_none());
        let plain = vm_inputs(shell_item("ls")).vm().expect("a card");
        assert!(
            serde_json::to_value(&plain)
                .unwrap()
                .get("auto_review")
                .is_none()
        );
    }

    #[test]
    fn why_sentence_strips_the_requester_and_cuts_at_the_stop() {
        assert_eq!(
            why_sentence(Some(
                "Agent reviewer-2 (b7) asks to run a shell call. More words"
            )),
            Some("asks to run a shell call".to_string())
        );
        assert_eq!(
            why_sentence(Some("Plan mode: no rule matched")),
            Some("Plan mode: no rule matched".to_string())
        );
        assert_eq!(why_sentence(None), None);
    }

    #[test]
    fn title_right_joins_count_and_child() {
        assert_eq!(title_right(1, None), "");
        assert_eq!(title_right(3, None), "1 of 3");
        assert_eq!(
            title_right(3, Some("reviewer-2".into())),
            "1 of 3 · child: reviewer-2"
        );
        assert_eq!(
            title_right(1, Some("reviewer-2".into())),
            "child: reviewer-2"
        );
    }

    #[test]
    fn where_display_leaves_foreign_homes_alone() {
        assert_eq!(where_display("/home/u/proj", Some("/home/u")), "~/proj");
        assert_eq!(where_display("/home/u", Some("/home/u")), "~");
        // A trailing slash on the home still matches.
        assert_eq!(where_display("/home/u/x", Some("/home/u/")), "~/x");
        assert_eq!(
            where_display("/srv/elsewhere", Some("/home/u")),
            "/srv/elsewhere"
        );
        assert_eq!(where_display("/srv/elsewhere", None), "/srv/elsewhere");
    }

    #[test]
    fn standing_words_follow_the_tab_breadth() {
        let mut item = shell_item("cargo nextest run -P rb-tui");
        item.grants = Some(rb_schema::approval::ApprovalGrants {
            tool: Some(ApprovalToolGrant::CommandPrefix {
                tool: "shell".to_string(),
                program: "cargo".to_string(),
                args: vec!["nextest".to_string()],
            }),
            directories: vec![],
            standing_scopes: vec![rb_ipc::ApprovalScope::Project],
        });
        let mut choice = crate::state::ApprovalGrantChoice::default();
        let answer = standing_answer(&item, &choice);
        assert_eq!(
            answer.words.as_deref(),
            Some("“cargo nextest run -P rb-tui”")
        );
        assert_eq!(answer.breadth, Some(GrantBreadth::Exact));
        choice.breadth = GrantBreadth::Prefix;
        assert_eq!(
            standing_answer(&item, &choice).words.as_deref(),
            Some("“cargo nextest …”")
        );
        choice.breadth = GrantBreadth::Program;
        assert_eq!(
            standing_answer(&item, &choice).words.as_deref(),
            Some("“cargo …”")
        );
        // Every word of the grant is in the label, not only the first.
        item.grants = Some(rb_schema::approval::ApprovalGrants {
            tool: Some(ApprovalToolGrant::CommandPrefix {
                tool: "shell".to_string(),
                program: "npm".to_string(),
                args: vec!["run".to_string(), "build".to_string()],
            }),
            directories: vec![],
            standing_scopes: vec![rb_ipc::ApprovalScope::Project],
        });
        choice.breadth = GrantBreadth::Prefix;
        assert_eq!(
            standing_answer(&item, &choice).words.as_deref(),
            Some("“npm run build …”")
        );
        // No grants at all (an older daemon): the tool itself is the words
        // and the breadth stays the daemon's to choose.
        item.grants = None;
        let answer = standing_answer(&item, &choice);
        assert_eq!(answer.words.as_deref(), Some("shell"));
        assert_eq!(answer.breadth, None);
    }

    #[test]
    fn the_grant_choice_cycles_breadth_then_scope() {
        use crate::state::ApprovalGrantChoice;
        use rb_ipc::ApprovalScope as Scope;
        use rb_ipc::GrantBreadth as Breadth;
        let start = ApprovalGrantChoice {
            breadth: Breadth::Exact,
            scope: Scope::Project,
        };
        // A pattern grant: exact → prefix → program → exact, scope flips on wrap.
        let prefix = start.cycled(true, true);
        assert_eq!(
            (prefix.breadth, prefix.scope),
            (Breadth::Prefix, Scope::Project)
        );
        let program = prefix.cycled(true, true);
        assert_eq!(program.breadth, Breadth::Program);
        let wrap = program.cycled(true, true);
        assert_eq!((wrap.breadth, wrap.scope), (Breadth::Exact, Scope::Session));
        // A grant with no words (a program outside the table) skips prefix.
        assert_eq!(start.cycled(true, false).breadth, Breadth::Program);
        // An exact grant: the scope alone cycles.
        let scope_only = start.cycled(false, false);
        assert_eq!(
            (scope_only.breadth, scope_only.scope),
            (Breadth::Exact, Scope::Session)
        );
    }

    #[test]
    fn the_title_counts_an_edit_from_the_preview_header() {
        let item = |text: &str, args: serde_json::Value| ApprovalRequestView {
            tool_name: "edit_file".to_string(),
            args,
            has_preview: true,
            preview: Some(rb_schema::approval::ApprovalPreview {
                tool_use_id: "edit".to_string(),
                args: serde_json::json!({}),
                text: text.to_string(),
                revision: None,
            }),
            ..shell_item("edit")
        };
        // Two edits: one line swapped for two, a three line block with one
        // changed: the preview header carries the whole count.
        let args =
            serde_json::json!({ "path": "src/main.rs", "old_string": "x", "new_string": "y" });
        let mut view = item(
            "@@edit_file@@\nsrc/main.rs +3 -2\n@ -1,1 +1,2\n",
            args.clone(),
        );
        view.preview.as_mut().unwrap().args = args.clone();
        assert_eq!(card_title(&view, None), "edit src/main.rs +3 -2");
        // An edit that fills an empty file is not an empty change.
        let args = serde_json::json!({ "path": "new.txt", "old_string": "", "new_string": "one" });
        let mut view = item("@@edit_file@@\nnew.txt +3 -0\n", args.clone());
        view.preview.as_mut().unwrap().args = args;
        assert_eq!(card_title(&view, None), "edit new.txt +3 -0");
        // Without a preview there is no count to show.
        let mut view = item("", serde_json::json!({ "path": "plain.rs" }));
        view.preview = None;
        assert_eq!(card_title(&view, None), "edit plain.rs");
    }

    // --- the approval vm (rb.ui.approval.view) --------------------------------

    /// The mirror of a card inside one workspace root, both scopes offered.
    fn vm_inputs(item: ApprovalRequestView) -> ApprovalVmInputs {
        ApprovalVmInputs {
            item: Some(item),
            count: 1,
            requester: None,
            session_cwd: Some("/home/u/proj".to_string()),
            workspace_roots: vec![crate::state::WorkspaceRootView {
                path: "/home/u/proj".to_string(),
                writable: true,
                origin: "cwd".to_string(),
            }],
            scope_session: true,
            scope_project: true,
            expanded: false,
            grant: Default::default(),
            feedback: None,
            details: false,
        }
    }

    #[test]
    fn the_vm_names_a_shell_call() {
        let vm = vm_inputs(shell_item("cargo nextest run"))
            .vm()
            .expect("a card");
        assert_eq!(vm.v, 1);
        assert_eq!(vm.id, "a1");
        assert_eq!(vm.session_id, "s1");
        assert_eq!(vm.batch.index, 1);
        assert_eq!(vm.batch.count, 1);
        assert_eq!(vm.requester, None);
        assert_eq!(vm.tool, "shell");
        assert_eq!(vm.verb, "run");
        assert_eq!(vm.target.as_deref(), Some("shell"));
        assert_eq!(
            vm.args,
            serde_json::json!({ "command": "cargo nextest run" })
        );
        assert_eq!(vm.cwd.as_deref(), Some("/home/u/proj"));
        assert!(vm.inside_workspace);
        // The why sentence, not the raw reason: no requester, one sentence.
        assert_eq!(
            vm.reason.as_deref(),
            Some("Plan mode: the model wants to run the tests")
        );
        assert_eq!(vm.mode.as_deref(), Some("plan"));
        assert!(vm.plan_gate, "the call needs the owner by policy");
        assert_eq!(vm.preview, None);
        assert!(!vm.transcript_preview);
        assert!(vm.choices.is_empty());
        assert_eq!(vm.editable.as_deref(), Some("command"));
        assert!(!vm.edited);
        assert!(!vm.expanded);
        assert!(!vm.served);
        // The card came with no grant data (an older daemon): the always
        // line still shows, naming the tool, and no breadth is chosen.
        let grant = vm.grant.expect("both scopes are offered");
        assert_eq!(grant.scope, rb_ipc::ApprovalScope::Project);
        assert_eq!(grant.breadth, None);
        assert!(grant.breadths.is_empty());
        assert_eq!(grant.words, "shell");
    }

    /// The vm as `to_lua_plain` hands it to Lua: `null` reads as `nil` and
    /// absent fields stay absent, so `v.preview == nil` is the test a Lua
    /// card writes. `where` follows the user's home, so the exact match
    /// covers the json without it and the field only has to be there.
    #[test]
    fn the_vm_serializes_absent_fields_as_nil() {
        let vm = vm_inputs(shell_item("cargo build")).vm().expect("a card");
        let json = serde_json::to_value(&vm).expect("serializes");
        assert!(json.get("where").is_some_and(|field| field.is_string()));
        let mut pinned = json.clone();
        pinned.as_object_mut().unwrap().remove("where");
        assert_eq!(
            pinned,
            serde_json::json!({
                "v": 1,
                "id": "a1",
                "session_id": "s1",
                "batch": { "index": 1, "count": 1 },
                "tool": "shell",
                "verb": "run",
                "target": "shell",
                "args": { "command": "cargo build" },
                "cwd": "/home/u/proj",
                "inside_workspace": true,
                "reason": "Plan mode: the model wants to run the tests",
                "mode": "plan",
                "plan_gate": true,
                "transcript_preview": false,
                "choices": [],
                "editable": "command",
                "edited": false,
                "expanded": false,
                "served": false,
                "matched_rules": ["shell.allow"],
                "details": false,
                "grant": { "scope": "project", "breadths": [], "words": "shell" },
            })
        );
        // No card waits: the vm is nil, not an empty table.
        assert!(ApprovalVmInputs::default().vm().is_none());
    }

    #[test]
    fn the_vm_carries_the_typed_words_and_the_detail_rows() {
        let mut inputs = vm_inputs(shell_item("cargo build"));
        inputs.feedback = Some(FeedbackVm {
            label: "tell the model why".to_string(),
            text: "use nextest".to_string(),
        });
        inputs.details = true;
        let vm = inputs.vm().expect("a card");
        assert_eq!(
            vm.feedback.as_ref(),
            Some(&FeedbackVm {
                label: "tell the model why".to_string(),
                text: "use nextest".to_string(),
            })
        );
        assert!(vm.details);
        // With neither, the fields stay out of the table Lua reads.
        let json =
            serde_json::to_value(vm_inputs(shell_item("cargo build")).vm().unwrap()).unwrap();
        assert!(json.get("feedback").is_none());
        assert_eq!(json.get("details"), Some(&serde_json::json!(false)));
    }

    #[test]
    fn the_vm_carries_an_edits_diff_preview() {
        let args =
            serde_json::json!({ "path": "src/main.rs", "old_string": "x", "new_string": "y" });
        let mut item = shell_item("edit");
        item.tool_name = "edit_file".to_string();
        item.args = args.clone();
        item.has_preview = true;
        item.preview = Some(rb_schema::approval::ApprovalPreview {
            tool_use_id: "edit".to_string(),
            args,
            text: "@@edit_file@@\nsrc/main.rs +2 -1\n@ -1,1 +1,2\n".to_string(),
            revision: Some("9f2b7c51d0e8".to_string()),
        });
        let vm = vm_inputs(item.clone()).vm().expect("a card");
        assert_eq!(vm.verb, "edit");
        assert_eq!(vm.target.as_deref(), Some("src/main.rs +2 -1"));
        let preview = vm.preview.expect("a valid preview");
        assert_eq!(preview.kind, "diff");
        assert_eq!(preview.path.as_deref(), Some("src/main.rs"));
        assert!(preview.text.starts_with("@@edit_file@@"));
        assert_eq!(preview.revision.as_deref(), Some("9f2b7c51d0e8"));
        assert!(vm.transcript_preview);
        // An edited call makes its preview stale: the vm names no preview,
        // and the edit counts leave the title with it.
        let inputs = vm_inputs(ApprovalRequestView {
            edited: true,
            ..item
        });
        assert!(inputs.item.as_ref().unwrap().edited);
        let vm = inputs.vm().expect("a card");
        assert_eq!(vm.preview, None, "the diff no longer describes the args");
        assert_eq!(vm.target.as_deref(), Some("src/main.rs"));
        assert!(vm.edited);
    }

    #[test]
    fn the_vm_counts_the_batch_and_names_the_child() {
        let mut item = shell_item("grep -rn TODO src");
        item.reason = Some("Agent inspect (child-7) asks to run a shell call. More.".to_string());
        let mut inputs = vm_inputs(item);
        inputs.count = 3;
        inputs.requester = Some("inspect".to_string());
        let vm = inputs.vm().expect("a card");
        assert_eq!(vm.batch.index, 1);
        assert_eq!(vm.batch.count, 3);
        assert_eq!(vm.requester.as_deref(), Some("inspect"));
        // The why sentence drops the requester the title shows.
        assert_eq!(vm.reason.as_deref(), Some("asks to run a shell call"));
    }

    #[test]
    fn the_vm_says_when_a_call_runs_outside_the_workspace() {
        let mut item = shell_item("cat /srv/secrets/credentials");
        item.cwd = Some("/srv/secrets".to_string());
        let vm = vm_inputs(item).vm().expect("a card");
        assert_eq!(vm.cwd.as_deref(), Some("/srv/secrets"));
        assert!(!vm.inside_workspace);
        // A call that names no cwd, or a session with no roots, is not
        // said to be outside.
        let mut item = shell_item("cargo build");
        item.cwd = None;
        assert!(
            vm_inputs(item.clone()).vm().unwrap().inside_workspace,
            "no cwd named"
        );
        let mut inputs = vm_inputs(item);
        inputs.workspace_roots.clear();
        assert!(
            inputs.vm().unwrap().inside_workspace,
            "no roots to check against"
        );
    }

    #[test]
    fn the_vms_grant_follows_the_tab_choice_and_offers_only_what_fits() {
        let mut item = shell_item("cargo nextest run -P rb-tui");
        item.grants = Some(rb_schema::approval::ApprovalGrants {
            tool: Some(ApprovalToolGrant::CommandPrefix {
                tool: "shell".to_string(),
                program: "cargo".to_string(),
                args: vec!["nextest".to_string()],
            }),
            directories: vec![],
            standing_scopes: vec![rb_ipc::ApprovalScope::Project],
        });
        let inputs = vm_inputs(item.clone());
        let vm = inputs.vm().expect("a card");
        let grant = vm.grant.expect("project is offered");
        assert_eq!(grant.scope, rb_ipc::ApprovalScope::Project);
        assert_eq!(grant.breadth, Some(GrantBreadth::Exact));
        assert_eq!(
            grant.breadths,
            vec![
                GrantBreadth::Exact,
                GrantBreadth::Prefix,
                GrantBreadth::Program
            ]
        );
        assert_eq!(grant.words, "“cargo nextest run -P rb-tui”");
        // A pattern grant with no subcommand words offers no prefix.
        item.grants = Some(rb_schema::approval::ApprovalGrants {
            tool: Some(ApprovalToolGrant::CommandPrefix {
                tool: "shell".to_string(),
                program: "npm".to_string(),
                args: vec![],
            }),
            directories: vec![],
            standing_scopes: vec![rb_ipc::ApprovalScope::Session],
        });
        let mut inputs = vm_inputs(item);
        assert_eq!(
            inputs.vm().unwrap().grant.unwrap().breadths,
            vec![GrantBreadth::Exact, GrantBreadth::Program]
        );
        // An unoffered scope leaves no always line to show.
        inputs.grant.scope = rb_ipc::ApprovalScope::Project;
        inputs.scope_project = false;
        assert!(inputs.vm().unwrap().grant.is_none());
        // A card that speaks in options has no always line either.
        let mut inputs = vm_inputs(shell_item("cargo build"));
        inputs.item.as_mut().unwrap().choices = vec![rb_ipc::ApprovalChoiceOption {
            choice: rb_ipc::ApprovalChoice::PlanRegular,
            label: "Approve and run".to_string(),
        }];
        let vm = inputs.vm().expect("a card");
        assert!(vm.grant.is_none());
        assert_eq!(vm.choices.len(), 1);
        assert_eq!(vm.choices[0].label, "Approve and run");
        assert_eq!(
            vm.choices[0].description,
            "approve the plan and run in regular mode"
        );
    }
}
