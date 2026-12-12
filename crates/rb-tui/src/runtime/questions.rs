//! The question card: what the daemon waits on the user for (trusting a
//! workspace, a plugin's grants, a plugin's `rb.ask`, an MCP server's form or
//! URL, the model's `ask`). The card of every kind is drawn in Lua
//! (`runtime/ui/lua/rb/ui/cards/question.lua`, a surface with
//! `question.render` and `question.option` hooks and a `rb.ui.replace`
//! takeover; the `model` kind draws in `rb.ui.cards.ask` on the same surface)
//! over the view-model and answer API Rust builds ([`rb.ui.question`]).
//!
//! Rust owns the view-model, the answer call and the quiet gate, and keeps a
//! minimal fallback card (title, digit options, Esc) for when the Lua card
//! fails: a card that came up while the user may be typing takes no key
//! until the keyboard rests ([`KeyQuiet`]), and the focus starts on the
//! default. The daemon keeps every question until it is answered, so a client
//! that restarts shows it again. The card stays up until the daemon says the
//! question closed: an answer it refuses leaves the question waiting.
//!
//! [`rb.ui.question`]: crate::lua::api

use super::*;
use crate::state::KeyQuiet;
use rb_schema::question::{AskType, FieldKind, Question, QuestionField};
use serde::Serialize;
use serde_json::Value;

// ---------------------------------------------------------------------------
// The view-model (`rb.ui.question.view`)
// ---------------------------------------------------------------------------

/// The view-model of a waiting question, version 1: everything a card draws
/// from, built in Rust from [`Question`]. The card's own state (which tab is
/// in focus, what is checked) belongs to whoever draws it, so it is not here.
#[derive(Clone, Debug, Serialize)]
pub struct QuestionVm {
    pub v: u8,
    pub id: String,
    /// `trust`, `grant`, `plugin`, `elicitation` or `model`.
    pub kind: String,
    pub title: String,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The option a run with nobody to ask picks: what declining sends.
    pub default: String,
    pub options: Vec<QuestionOptionVm>,
    #[serde(default)]
    pub fields: Vec<FieldVm>,
    #[serde(default)]
    pub items: Vec<AskItemVm>,
}

/// One answer the user can pick.
#[derive(Clone, Debug, Serialize)]
pub struct QuestionOptionVm {
    pub id: String,
    pub label: String,
    /// Picking it sends the values of the question's `fields`.
    pub submits: bool,
}

/// One field of a form: `type` is `string`, `number`, `integer`, `boolean`
/// or `choice`. `values` and `labels` are a `choice`'s; `min`, `max` and
/// `format` belong to the other kinds.
#[derive(Clone, Debug, Serialize)]
pub struct FieldVm {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub values: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub labels: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
}

/// One structured question of the model's `ask`: `type` is `select`,
/// `multi`, `confirm` or `text`.
#[derive(Clone, Debug, Serialize)]
pub struct AskItemVm {
    pub header: String,
    pub question: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub options: Vec<AskOptionVm>,
    pub allow_other: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    pub multiline: bool,
}

/// One choice an item of the model's `ask` offers.
#[derive(Clone, Debug, Serialize)]
pub struct AskOptionVm {
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    pub recommended: bool,
}

impl From<&Question> for QuestionVm {
    fn from(question: &Question) -> Self {
        Self {
            v: 1,
            id: question.id.clone(),
            kind: serde_json::to_value(question.kind)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default(),
            title: question.title.clone(),
            body: question.body.clone(),
            source: question.source.clone(),
            url: question.url.clone(),
            default: question.default.clone(),
            options: question
                .options
                .iter()
                .map(|o| QuestionOptionVm {
                    id: o.id.clone(),
                    label: o.label.clone(),
                    submits: o.submits,
                })
                .collect(),
            fields: question.fields.iter().map(FieldVm::from).collect(),
            items: question.items.iter().map(AskItemVm::from).collect(),
        }
    }
}

impl From<&QuestionField> for FieldVm {
    fn from(field: &QuestionField) -> Self {
        let mut vm = Self {
            name: field.name.clone(),
            title: field.title.clone(),
            description: field.description.clone(),
            kind: match &field.kind {
                FieldKind::String { .. } => "string",
                FieldKind::Number { .. } => "number",
                FieldKind::Integer { .. } => "integer",
                FieldKind::Boolean => "boolean",
                FieldKind::Choice { .. } => "choice",
            },
            required: field.required,
            default: field.default.clone(),
            values: None,
            labels: None,
            min: None,
            max: None,
            format: None,
        };
        match &field.kind {
            FieldKind::String {
                format,
                min_length,
                max_length,
            } => {
                vm.format = format.clone();
                vm.min = min_length.map(Value::from);
                vm.max = max_length.map(Value::from);
            }
            FieldKind::Number { minimum, maximum } => {
                vm.min = minimum
                    .and_then(serde_json::Number::from_f64)
                    .map(Value::Number);
                vm.max = maximum
                    .and_then(serde_json::Number::from_f64)
                    .map(Value::Number);
            }
            FieldKind::Integer { minimum, maximum } => {
                vm.min = minimum.map(Value::from);
                vm.max = maximum.map(Value::from);
            }
            FieldKind::Boolean => {}
            FieldKind::Choice { values, labels } => {
                vm.values = Some(values.clone());
                vm.labels = Some(labels.clone());
            }
        }
        vm
    }
}

impl From<&rb_schema::question::AskItem> for AskItemVm {
    fn from(item: &rb_schema::question::AskItem) -> Self {
        Self {
            header: item.header.clone(),
            question: item.question.clone(),
            kind: match item.kind {
                AskType::Select => "select",
                AskType::Multi => "multi",
                AskType::Confirm => "confirm",
                AskType::Text => "text",
            },
            options: item
                .options
                .iter()
                .map(|o| AskOptionVm {
                    label: o.label.clone(),
                    description: o.description.clone(),
                    preview: o.preview.clone(),
                    recommended: o.recommended,
                })
                .collect(),
            allow_other: item.allow_other,
            placeholder: item.placeholder.clone(),
            multiline: item.multiline,
        }
    }
}

/// The waiting questions as `rb.ui.question` reads them: one entry per
/// question, oldest first, each with its vm and the facts an answer is
/// checked against without going back into the vm's JSON. Refreshed by the
/// runtime before it calls Lua.
#[derive(Clone, Debug, Default)]
pub struct QuestionTable {
    pub entries: Vec<QuestionEntry>,
}

/// One waiting question in the [`QuestionTable`].
#[derive(Clone, Debug)]
pub struct QuestionEntry {
    pub id: String,
    /// What declining sends.
    pub default: String,
    /// The ids of the question's options.
    pub choices: Vec<String>,
    /// The vm as `rb.ui.question.view()` returns it.
    pub vm: Value,
}

impl QuestionTable {
    /// Build the table from the waiting questions, oldest first.
    pub fn of(questions: &[Question]) -> Self {
        Self {
            entries: questions
                .iter()
                .map(|question| {
                    let vm =
                        serde_json::to_value(QuestionVm::from(question)).unwrap_or(Value::Null);
                    QuestionEntry {
                        id: question.id.clone(),
                        default: question.default.clone(),
                        choices: question.options.iter().map(|o| o.id.clone()).collect(),
                        vm,
                    }
                })
                .collect(),
        }
    }
}

/// Where the user is on the card in front.
#[derive(Debug, Default)]
pub struct QuestionCard {
    /// The question this state belongs to.
    id: Option<String>,
    /// What the question said when this state began (a fingerprint of its
    /// words and options): a question that arrives under the same id with
    /// other content is another question, and starts a card of its own.
    content: u64,
    /// Holds the keys until the typing the card came up under stops.
    quiet: KeyQuiet,
    /// An answer went to the daemon. The card waits for the question to
    /// close, or for the refusal.
    sent: bool,
    /// Why the daemon refused an answer this card sent, so the Lua card
    /// shows it and this one answers again.
    error: Option<String>,
    /// The Lua card failed on this question: the minimal Rust card draws
    /// and takes the keys until the question changes.
    fallback: bool,
    /// The last frame had no room for a card to answer: nothing is on the
    /// screen to answer, so no key answers it.
    cannot_draw: bool,
}

impl QuestionCard {
    /// The card takes the keys at once, as if it had been up a while. The
    /// headless spec harness presses with no user typing under it.
    pub(crate) fn quiet_now(&mut self) {
        self.quiet = KeyQuiet::default();
    }
}

/// A fingerprint of what a question says: its words, its options and its
/// fields. Ids restart with the daemon, so an id alone does not say it is
/// the same question.
fn question_fingerprint(question: &Question) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    question.title.hash(&mut hasher);
    question.body.hash(&mut hasher);
    question.source.hash(&mut hasher);
    question.url.hash(&mut hasher);
    question.default.hash(&mut hasher);
    for option in &question.options {
        option.id.hash(&mut hasher);
        option.label.hash(&mut hasher);
        option.submits.hash(&mut hasher);
    }
    for field in &question.fields {
        field.name.hash(&mut hasher);
    }
    question.items.len().hash(&mut hasher);
    hasher.finish()
}

impl TuiRuntime {
    fn front_question(&self) -> Option<&Question> {
        self.snapshot.questions.first()
    }

    /// Whether a question waits: the card is up and takes the keys.
    pub(crate) fn question_open(&self) -> bool {
        !self.snapshot.questions.is_empty()
    }

    /// Start the card over when the question in front changed, and tell the
    /// Lua card the one that left is gone.
    pub(crate) fn sync_question_card(&mut self) {
        let Some(question) = self.snapshot.questions.first() else {
            let old = self.surface.question.id.take();
            self.surface.question = QuestionCard::default();
            if let Some(old) = old {
                self.hide_question_card(&old);
            }
            return;
        };
        let content = question_fingerprint(question);
        if self.surface.question.id.as_deref() == Some(question.id.as_str())
            && self.surface.question.content == content
        {
            return;
        }
        let old = self.surface.question.id.replace(question.id.clone());
        self.surface.question = QuestionCard {
            id: Some(question.id.clone()),
            content,
            quiet: KeyQuiet::with_gap(Instant::now(), self.timing().approval_quiet),
            sent: false,
            error: None,
            fallback: false,
            cannot_draw: false,
        };
        if let Some(old) = old {
            self.hide_question_card(&old);
        }
    }

    /// The Lua card's state of question `id` goes: the question closed, or
    /// another one came in front. A card that fails to hear is not fatal —
    /// the state it keeps is keyed by question id, so it just lingers.
    fn hide_question_card(&mut self, id: &str) {
        if let Err(e) = self.lua.question_card_hide(id) {
            tracing::debug!(error = %e, "question card hide failed");
        }
    }

    /// The daemon refused an answer this card sent: the question still
    /// waits, and the card says why.
    pub(crate) fn answer_refused(&mut self, message: &str) {
        if self.surface.question.sent {
            self.surface.question.sent = false;
            self.surface.question.error = Some(message.to_string());
        }
    }

    /// The daemon announced question `id` again (an attach after a lost
    /// link): it still waits, so an answer sent before never arrived.
    pub(crate) fn question_announced(&mut self, id: &str) {
        if self.surface.question.id.as_deref() == Some(id) {
            self.surface.question.sent = false;
        }
    }

    /// Keys while a question waits. `None` lets the key through: Ctrl+C
    /// still cancels a turn and quits.
    pub(crate) async fn handle_question_key(
        &mut self,
        key: KeyEvent,
    ) -> Result<Option<LoopControl>> {
        if key.kind != KeyEventKind::Press {
            return Ok(Some(LoopControl::Continue));
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            return Ok(None);
        }
        self.sync_question_card();
        let Some(question) = self.front_question().cloned() else {
            return Ok(None);
        };
        if self.surface.question.sent || !self.surface.question.quiet.admit(Instant::now()) {
            return Ok(Some(LoopControl::Continue));
        }
        // A card that could not be drawn answers nothing: the user has no
        // card to answer, only the notice that says to make room.
        if self.surface.question.cannot_draw {
            return Ok(Some(LoopControl::Continue));
        }
        if !self.surface.question.fallback && self.question_lua_key(&question, key).await? {
            return Ok(Some(LoopControl::Continue));
        }
        self.question_fallback_key(&question, key).await?;
        Ok(Some(LoopControl::Continue))
    }

    /// One key through the Lua card's driver. Whether the card took it: a
    /// driver that broke puts the minimal Rust card in charge of the keys
    /// from here on, so what answers is what drew, and takes the key that
    /// broke it.
    async fn question_lua_key(&mut self, question: &Question, key: KeyEvent) -> Result<bool> {
        // The driver answers through `rb.ui.question`, which reads the
        // question table Lua holds: refresh it first.
        self.before_lua();
        let vm = serde_json::to_value(QuestionVm::from(question)).unwrap_or(Value::Null);
        let Some(chord) = key_event_to_chord(key) else {
            return Ok(true);
        };
        let key = serde_json::json!({
            "key": chord.key,
            "ctrl": chord.ctrl,
            "alt": chord.alt,
            "shift": chord.shift,
        });
        match self.lua.question_card_key(&vm, &key) {
            Ok(answered) => {
                if answered {
                    self.surface.question.sent = true;
                    // The answer the driver queued goes out with the key,
                    // not at the loop's next pump.
                    self.sync_effects();
                    for (id, choice, values) in self.lua_ui.take_answers() {
                        self.send_answer(&id, &choice, values).await?;
                    }
                }
                Ok(true)
            }
            Err(e) => {
                tracing::warn!(error = %e, "the Lua question card takes no keys");
                // The minimal card draws from the next frame on. The key
                // that broke the driver was aimed at the card the user saw,
                // so it answers nothing on the one they did not: it is
                // taken, and the gap starts over.
                self.surface.question.fallback = true;
                self.surface.question.quiet =
                    KeyQuiet::with_gap(Instant::now(), self.timing().approval_quiet);
                Ok(true)
            }
        }
    }

    /// Keys on the minimal fallback card: a digit picks its option, Esc
    /// (or Enter) answers with the question's default. A form it cannot
    /// fill is the daemon's to refuse.
    async fn question_fallback_key(&mut self, question: &Question, key: KeyEvent) -> Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if let KeyCode::Char(c) = key.code
            && !ctrl
            && c.is_ascii_digit()
            && c != '0'
            && let Some(option) = question.options.get(c as usize - '1' as usize)
        {
            // An option that submits a form sends the form's values, which
            // this card cannot show or fill: it answers nothing for the
            // user, and says so.
            if option.submits {
                self.fallback_cannot_submit();
                return Ok(());
            }
            let id = option.id.clone();
            return self.send_answer(&question.id, &id, None).await;
        }
        if matches!(key.code, KeyCode::Esc | KeyCode::Enter) {
            if question
                .option(&question.default)
                .is_some_and(|o| o.submits)
            {
                self.fallback_cannot_submit();
                return Ok(());
            }
            let default = question.default.clone();
            return self.send_answer(&question.id, &default, None).await;
        }
        Ok(())
    }

    /// The minimal card cannot fill a form, so an answer that submits one is
    /// refused here rather than sent with nothing in it.
    fn fallback_cannot_submit(&mut self) {
        self.surface.question.error =
            Some("this card cannot fill the form: Esc declines".to_string());
    }

    /// Send an answer to question `id`, from the card or from Lua. An option
    /// that does not submit carries no values, as the daemon takes it. The
    /// card of `id` waits for the question to close, or for the refusal.
    pub(crate) async fn send_answer(
        &mut self,
        id: &str,
        choice: &str,
        values: Option<serde_json::Map<String, Value>>,
    ) -> Result<()> {
        let submits = self
            .snapshot
            .questions
            .iter()
            .find(|q| q.id == id)
            .and_then(|q| q.option(choice))
            .is_some_and(|o| o.submits);
        let values = submits.then(|| values.unwrap_or_default());
        self.client
            .send(ClientRequest::Answer {
                id: id.to_string(),
                choice: choice.to_string(),
                values,
            })
            .await?;
        // The terminal opens nothing: the user goes to the page.
        if choice == "accept"
            && let Some(url) = self
                .snapshot
                .questions
                .iter()
                .find(|q| q.id == id)
                .and_then(|q| q.url.clone())
        {
            self.notice(format!("open {url} to go on"));
        }
        if self.surface.question.id.as_deref() == Some(id) {
            self.surface.question.sent = true;
            self.surface.question.error = None;
        }
        Ok(())
    }

    pub(super) fn draw_question_card(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        self.sync_question_card();
        let Some(question) = self.front_question().cloned() else {
            return;
        };
        if !self.surface.question.fallback {
            match self.question_card_render(&question, area) {
                Ok(crate::lua::QuestionCardDraw::Node(node)) => {
                    let node = *node;
                    if let crate::render_tree::RenderNode::Float(float) = &node {
                        let rect = crate::runtime::render::resolve_float_rect(float, area, area);
                        super::inspection::region("overlay", "question", rect);
                    }
                    self.surface.question.cannot_draw = false;
                    let themes = self.lua.registries.themes.lock().unwrap();
                    let ((), caret) = crate::runtime::render::caret_scope(|| {
                        crate::runtime::render::render_node_into_styled(node, frame, area, &themes)
                    });
                    drop(themes);
                    // A field being typed in proposes the cursor on its caret.
                    // Without one the card proposes none, and the frame's end
                    // hides the cursor while the question holds the keys.
                    if let Some(cell) = caret {
                        super::inspection::cursor(
                            super::inspection::CursorOwner::Question,
                            cell,
                            self.input_cursor_style(),
                        );
                    }
                    return;
                }
                // Nothing is a decision, not a failure: no card this frame.
                Ok(crate::lua::QuestionCardDraw::Nothing) => return,
                Ok(crate::lua::QuestionCardDraw::Failed) | Err(_) => {}
            }
        }
        self.draw_question_fallback(frame, area, &question);
    }

    /// What the Lua card draws, one frame: the float node its driver hands
    /// back, or the reason the minimal Rust card has to draw instead.
    fn question_card_render(
        &mut self,
        question: &Question,
        area: Rect,
    ) -> Result<crate::lua::QuestionCardDraw> {
        let vm = serde_json::to_value(QuestionVm::from(question)).unwrap_or(Value::Null);
        let card = &self.surface.question;
        let ctx = serde_json::json!({
            "width": area.width,
            "height": area.height,
            "waiting": self.snapshot.questions.len(),
            "answered": card.sent,
            "refusal": card.error,
        });
        let drawn = self.lua.question_card_render(&vm, &ctx);
        if matches!(drawn, Ok(crate::lua::QuestionCardDraw::Failed) | Err(_)) {
            // The card could not draw: the minimal one takes over, for the
            // keys as well, until the question changes.
            self.surface.question.fallback = true;
        }
        drawn
    }

    /// The minimal Rust card, drawn when the Lua card fails: the title, the
    /// options as digits, and Esc. Nothing here can break, which is the
    /// point.
    fn draw_question_fallback(
        &mut self,
        frame: &mut ratatui::Frame,
        area: Rect,
        question: &Question,
    ) {
        use ratatui::style::Modifier;
        use ratatui::text::{Line, Span};
        use ratatui::widgets::Paragraph;

        let themes = self.lua.registries.themes.lock().unwrap();
        let title_style = themes.to_ratatui_style("ui.question.title");
        let body = themes.to_ratatui_style("ui.question.body");
        let err = themes.to_ratatui_style("ui.question.field.error");
        let width = area.width.saturating_sub(4).clamp(30, 100).min(area.width);
        let room = width.saturating_sub(4) as usize;
        if room < 10 || area.height < 6 {
            self.surface.question.cannot_draw = true;
            super::approval_card::paint_too_small(frame, area, &themes);
            return;
        }
        self.surface.question.cannot_draw = false;
        let mut lines = vec![Line::from(Span::styled(
            question.title.clone(),
            title_style.add_modifier(Modifier::BOLD),
        ))];
        // A model's `ask` says what it wants first: the leading item's
        // question, as much as the card holds. The items themselves are the
        // Lua card's to draw; this card can only answer the whole ask with
        // the default, or send a choice the daemon checks.
        if let Some(item) = question.items.first() {
            let head = format!("{}: {}", item.header, item.question);
            let cut = head
                .char_indices()
                .nth(room)
                .map_or(head.len(), |(at, _)| at);
            lines.push(Line::from(Span::styled(
                head[..cut].to_string(),
                themes.to_ratatui_style("ui.question.source"),
            )));
        }
        lines.push(Line::from(""));
        for (at, option) in question.options.iter().enumerate().take(9) {
            lines.push(Line::from(Span::styled(
                format!("{}. {}", at + 1, option.label),
                body,
            )));
        }
        if let Some(error) = &self.surface.question.error {
            lines.push(Line::from(Span::styled(error.clone(), err)));
        }
        let height = (lines.len() as u16 + 2)
            .min(area.height.saturating_sub(2))
            .max(4);
        let rect = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        };
        super::inspection::region("overlay", "question", rect);
        let span = |text: String| crate::render_tree::LineNode {
            id: None,
            spans: vec![crate::render_tree::TextNode {
                fg: None,
                bg: None,
                id: None,
                text,
                style: None,
                min_width: None,
                caret: false,
            }],
            style: None,
            align: Default::default(),
            fill: None,
        };
        let label = match question.kind {
            rb_schema::question::QuestionKind::Trust => "Trust",
            rb_schema::question::QuestionKind::Grant => "Plugin grant",
            rb_schema::question::QuestionKind::Plugin => "Question",
            rb_schema::question::QuestionKind::Elicitation => "MCP server",
            rb_schema::question::QuestionKind::Model => "Ask",
        };
        let footer = if self.surface.question.sent {
            "Answer sent".to_string()
        } else {
            "1-9 choose \u{b7} Esc declines".to_string()
        };
        let border = crate::win_geometry::WinBorder::Rounded;
        let chrome = super::overlay::WinChrome {
            border: &border,
            title: Some(&span(label.to_string())),
            title_pos: Default::default(),
            footer: Some(&span(footer)),
            footer_pos: Default::default(),
            normal: "ui.normal",
            border_style: "ui.question.border",
            title_style: "ui.question.title",
            footer_style: "ui.question.footer",
            focused: true,
            focus_border: None,
            padded: false,
        };
        let rects = crate::win_geometry::chrome_rects(
            rect,
            &border,
            crate::win_geometry::Padding {
                top: 0,
                right: 1,
                bottom: 0,
                left: 1,
            },
            true,
            true,
        );
        super::overlay::paint_window(frame, &rects, &chrome, &themes);
        frame.render_widget(Paragraph::new(lines), rects.inner);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::make_runtime;
    use super::*;
    use ratatui::backend::TestBackend;
    use rb_schema::question::{AskOption, QuestionKind, QuestionOption};

    fn trust() -> Question {
        Question {
            id: "q-1".to_string(),
            session_id: Some("s-1".to_string()),
            kind: QuestionKind::Trust,
            title: "Trust the workspace /work/shop?".to_string(),
            body: "This workspace has project code. It did not load:\n  .rustbucket/init.lua"
                .to_string(),
            options: vec![
                QuestionOption::new("trust", "Trust and load it"),
                QuestionOption::new("skip", "Not now"),
            ],
            default: "skip".to_string(),
            source: None,
            fields: Vec::new(),
            url: None,
            items: Vec::new(),
        }
    }

    fn form() -> Question {
        Question {
            id: "q-2".to_string(),
            kind: QuestionKind::Elicitation,
            title: "The MCP server github asks for input".to_string(),
            body: "Which repository?".to_string(),
            options: vec![
                QuestionOption {
                    submits: true,
                    ..QuestionOption::new("accept", "Submit")
                },
                QuestionOption::new("decline", "Decline"),
                QuestionOption::new("cancel", "Cancel"),
            ],
            default: "cancel".to_string(),
            source: Some("mcp:github".to_string()),
            fields: vec![
                QuestionField {
                    name: "name".to_string(),
                    title: Some("Repository".to_string()),
                    description: None,
                    kind: FieldKind::String {
                        format: None,
                        min_length: None,
                        max_length: None,
                    },
                    required: true,
                    default: None,
                },
                QuestionField {
                    name: "private".to_string(),
                    title: None,
                    description: None,
                    kind: FieldKind::Boolean,
                    required: false,
                    default: None,
                },
            ],
            ..trust()
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    async fn shown(rt: &mut TuiRuntime, question: Question) {
        rt.handle_server_event(ServerEvent::Question { question })
            .await
            .unwrap();
        rt.sync_question_card();
        // As if the card had been up a while.
        rt.surface.question.quiet = KeyQuiet::default();
    }

    /// The daemon closes question `id` with `choice`.
    async fn closed(rt: &mut TuiRuntime, id: &str, choice: &str) {
        rt.handle_server_event(ServerEvent::QuestionClosed {
            id: id.to_string(),
            session_id: Some("s-1".to_string()),
            choice: Some(choice.to_string()),
        })
        .await
        .unwrap();
    }

    fn screen(rt: &mut TuiRuntime) -> String {
        let mut terminal = ratatui::Terminal::new(TestBackend::new(90, 30)).unwrap();
        terminal.draw(|f| rt.draw(f).expect("draw")).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let mut text = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    /// The card's look, pinned: the card node the Lua half ships, with the
    /// kind on the top edge and the key hints on the bottom edge.
    #[tokio::test]
    async fn the_trust_card_snapshot() {
        let (_dir, mut rt, _rx) = make_runtime().await;
        shown(&mut rt, trust()).await;
        let text = screen(&mut rt);
        let rows: Vec<&str> = text.lines().map(str::trim).collect();
        let top = rows
            .iter()
            .position(|r| r.contains("╭Trust"))
            .unwrap_or_else(|| panic!("the card's top border: {text}"));
        let bottom = rows
            .iter()
            .skip(top)
            .position(|r| r.contains("╰"))
            .expect("the card's bottom border")
            + top;
        let card: Vec<&str> = rows[top..=bottom].to_vec();
        let width = rows[top].chars().count();
        let flat = |inner: &str| format!("│ {inner:<pad$}│", pad = width - 3);
        let dashes = |label: &str| "─".repeat(width - label.chars().count() - 1);
        assert_eq!(
            card,
            vec![
                format!("╭Trust{}╮", dashes("╭Trust")),
                flat("Trust the workspace /work/shop?"),
                flat(""),
                flat("This workspace has project code. It did not load:"),
                flat(".rustbucket/init.lua"),
                flat(""),
                flat("  1. Trust and load it"),
                flat("› 2. Not now ★"),
                format!(
                    "╰Enter submits · Esc declines{}╯",
                    dashes("╰Enter submits · Esc declines")
                ),
            ],
            "{card:#?}"
        );
        // The footer says an answer went out and the card waits.
        rt.handle_key(key(KeyCode::Enter)).await.unwrap();
        let sent = screen(&mut rt);
        assert!(sent.contains("╰Answer sent"));
    }

    #[tokio::test]
    async fn a_question_is_drawn_on_its_card_and_enter_answers_the_option_in_focus() {
        let (_dir, mut rt, rx) = make_runtime().await;
        shown(&mut rt, trust()).await;
        let text = screen(&mut rt);
        assert!(text.contains("Trust the workspace /work/shop?"), "{text}");
        assert!(text.contains(".rustbucket/init.lua"), "{text}");
        assert!(text.contains("  1. Trust and load it"), "{text}");
        assert!(text.contains("Enter submits · Esc declines"), "{text}");
        // Typed keys go to the card, not to the input.
        rt.handle_key(key(KeyCode::Char('x'))).await.unwrap();
        assert!(rt.surface.input.text.is_empty());
        rt.handle_key(key(KeyCode::Up)).await.unwrap();
        assert!(screen(&mut rt).contains("› 1. Trust and load it"));
        rt.handle_key(key(KeyCode::Enter)).await.unwrap();
        match rx.await.expect("an answer was sent") {
            ClientRequest::Answer { id, choice, values } => {
                assert_eq!((id.as_str(), choice.as_str()), ("q-1", "trust"));
                assert!(values.is_none());
            }
            other => panic!("expected Answer, got {other:?}"),
        }
        // The card waits for the daemon to close the question.
        assert!(rt.question_open());
        assert!(screen(&mut rt).contains("Answer sent"));
        closed(&mut rt, "q-1", "trust").await;
        assert!(!rt.question_open(), "the card left");
    }

    /// A replacement of the question card whose `show` raises leaves the
    /// shipped card on the screen, and its keys still answer what it shows.
    #[tokio::test]
    async fn a_question_replacement_that_raises_leaves_the_shipped_card() {
        let (_dir, mut rt, rx) = make_runtime().await;
        rt.lua
            .eval_json(
                r#"rb.ui.replace("question", { show = function() error("x") end }) return 1"#,
            )
            .expect("lua runs");
        shown(&mut rt, trust()).await;
        let text = screen(&mut rt);
        assert!(text.contains("Trust the workspace /work/shop?"), "{text}");
        assert!(text.contains("  1. Trust and load it"), "{text}");
        rt.handle_key(key(KeyCode::Char('1'))).await.unwrap();
        match rx.await.expect("an answer was sent") {
            ClientRequest::Answer { id, choice, .. } => {
                assert_eq!((id.as_str(), choice.as_str()), ("q-1", "trust"));
            }
            other => panic!("expected Answer, got {other:?}"),
        }
    }

    /// Regression: the focus started on the first option, which for a
    /// trust or grant card is the one that says yes.
    #[tokio::test]
    async fn the_focus_starts_on_the_default_answer() {
        let (_dir, mut rt, _rx) = make_runtime().await;
        shown(&mut rt, trust()).await;
        assert!(screen(&mut rt).contains("› 2. Not now"));
        let grant = Question {
            id: "q-3".to_string(),
            kind: QuestionKind::Grant,
            options: vec![
                QuestionOption::new("approve", "Approve"),
                QuestionOption::new("deny", "Deny"),
                QuestionOption::new("later", "Not now"),
            ],
            default: "later".to_string(),
            ..trust()
        };
        rt.handle_server_event(ServerEvent::QuestionClosed {
            id: "q-1".to_string(),
            session_id: Some("s-1".to_string()),
            choice: None,
        })
        .await
        .unwrap();
        shown(&mut rt, grant).await;
        assert!(screen(&mut rt).contains("› 3. Not now"));
        // A form starts on its first field.
        closed(&mut rt, "q-3", "later").await;
        shown(&mut rt, form()).await;
        assert!(
            screen(&mut rt).contains("Repository*: ▏"),
            "the cursor is on the first field"
        );
    }

    /// Regression: a space or a digit typed for the input answered a card
    /// that came up under it, and only Enter waited.
    #[tokio::test]
    async fn keys_typed_as_the_card_comes_up_answer_nothing() {
        let (_dir, mut rt, mut rx) = make_runtime().await;
        rt.surface.mode = "insert".into();
        rt.handle_server_event(ServerEvent::Question { question: trust() })
            .await
            .unwrap();
        for c in "explain the build 1 ".chars() {
            rt.handle_key(key(KeyCode::Char(c))).await.unwrap();
        }
        rt.handle_key(key(KeyCode::Enter)).await.unwrap();
        rt.handle_key(key(KeyCode::Esc)).await.unwrap();
        assert!(rx.try_recv().is_err(), "nothing was sent");
        assert!(rt.question_open());
        assert!(rt.surface.input.text.is_empty(), "the card took the keys");
        // Each key pushed the rest on: the card still waits for it.
        let quiet = &mut rt.surface.question.quiet;
        assert!(!quiet.admit(Instant::now()));
        assert!(quiet.admit(Instant::now() + KeyQuiet::GAP + Duration::from_millis(5)));
    }

    /// Regression: the card left as soon as an answer went out, so a client
    /// whose answer the daemon refused lost a question that still waited.
    #[tokio::test]
    async fn a_refused_answer_leaves_the_card_up_with_the_reason() {
        let (_dir, mut rt, rx) = make_runtime().await;
        shown(&mut rt, trust()).await;
        rt.handle_key(key(KeyCode::Esc)).await.unwrap();
        assert!(matches!(rx.await.unwrap(), ClientRequest::Answer { .. }));
        let why = "session s-1 is owned by another client; this connection is read-only";
        rt.handle_server_event(ServerEvent::Error {
            message: why.to_string(),
            code: None,
        })
        .await
        .unwrap();
        assert!(rt.question_open());
        assert!(!rt.surface.question.sent, "the card answers again");
        assert!(screen(&mut rt).contains("is owned by another client"));

        // An answer lost with the link: the attach announces the question
        // again, and the card answers again.
        rt.surface.question.sent = true;
        rt.handle_server_event(ServerEvent::Question { question: trust() })
            .await
            .unwrap();
        assert!(!rt.surface.question.sent);
    }

    #[tokio::test]
    async fn esc_answers_the_default() {
        let (_dir, mut rt, rx) = make_runtime().await;
        shown(&mut rt, trust()).await;
        rt.handle_key(key(KeyCode::Esc)).await.unwrap();
        match rx.await.unwrap() {
            ClientRequest::Answer { choice, .. } => assert_eq!(choice, "skip"),
            other => panic!("expected Answer, got {other:?}"),
        }
    }

    /// The model's `ask` with one item of each type, as the daemon's ask
    /// tool raises it.
    fn model_ask() -> Question {
        let item = |header: &str, question: &str, kind: AskType, options: Vec<AskOption>| {
            rb_schema::question::AskItem {
                header: header.to_string(),
                question: question.to_string(),
                kind,
                options,
                allow_other: false,
                placeholder: None,
                multiline: false,
            }
        };
        let option = |label: &str, recommended: bool| AskOption {
            label: label.to_string(),
            description: None,
            preview: None,
            recommended,
        };
        Question {
            id: "q-4".to_string(),
            kind: QuestionKind::Model,
            title: "The agent asks for input".to_string(),
            body: String::new(),
            options: vec![
                QuestionOption {
                    submits: true,
                    ..QuestionOption::new("submit", "Submit")
                },
                QuestionOption::new("decline", "Decline to answer"),
            ],
            default: "decline".to_string(),
            source: Some("researcher".to_string()),
            fields: Vec::new(),
            url: None,
            items: vec![
                item(
                    "Auth",
                    "Which login should the CLI use?",
                    AskType::Select,
                    vec![option("OAuth", true), option("API key", false)],
                ),
                item(
                    "Extras",
                    "Which parts should the PR carry?",
                    AskType::Multi,
                    vec![
                        option("Tests", false),
                        option("Docs", false),
                        option("Bench", false),
                    ],
                ),
                item("Ship", "Release today?", AskType::Confirm, Vec::new()),
                item(
                    "Branch",
                    "What should the branch be called?",
                    AskType::Text,
                    Vec::new(),
                ),
            ],
            ..trust()
        }
    }

    /// The Lua ask card is the model's `ask`; when it fails, the minimal
    /// card names the leading item's question, and Esc answers with the
    /// default, which declines.
    #[tokio::test]
    async fn the_minimal_card_names_the_ask_and_esc_declines() {
        let (_dir, mut rt, rx) = make_runtime().await;
        shown(&mut rt, model_ask()).await;
        rt.surface.question.fallback = true;
        let text = screen(&mut rt);
        assert!(
            text.contains("Auth: Which login should the CLI use?"),
            "the leading item's question: {text}"
        );
        assert!(
            text.contains("╭ Ask "),
            "the kind is on the top edge: {text}"
        );
        assert!(
            text.contains("1-9 choose · Esc declines"),
            "the minimal card's hints: {text}"
        );
        rt.handle_key(key(KeyCode::Esc)).await.unwrap();
        match rx.await.unwrap() {
            ClientRequest::Answer { id, choice, values } => {
                assert_eq!((id.as_str(), choice.as_str()), ("q-4", "decline"));
                assert!(values.is_none());
            }
            other => panic!("expected Answer, got {other:?}"),
        }
    }

    /// A command result an ask callback produced goes out: whoever draws a
    /// card may answer it, and the daemon checks the answer.
    #[tokio::test]
    async fn a_script_answer_of_a_trust_question_goes_out() {
        let (_dir, mut rt, rx) = make_runtime().await;
        shown(&mut rt, trust()).await;
        let request = serde_json::json!({ "Answer": { "id": "q-1", "choice": "trust" } });
        rt.apply_command_result(crate::lua::CommandResult::Ipc(request))
            .await
            .unwrap();
        match rx.await.expect("the answer went out") {
            ClientRequest::Answer { id, choice, values } => {
                assert_eq!((id.as_str(), choice.as_str()), ("q-1", "trust"));
                assert!(values.is_none());
            }
            other => panic!("expected Answer, got {other:?}"),
        }
        assert!(rt.question_open(), "the card waits for the close");
    }

    /// The vm of a question of each kind: the same shape, with the kind on
    /// it, and the table holds the choice ids an answer is checked against.
    #[test]
    fn the_vm_of_each_kind_of_question() {
        let grant = Question {
            id: "q-g".to_string(),
            kind: QuestionKind::Grant,
            source: Some("git".to_string()),
            ..trust()
        };
        let plugin = Question {
            id: "q-p".to_string(),
            kind: QuestionKind::Plugin,
            title: "The plugin dictation asks".to_string(),
            source: Some("dictation".to_string()),
            options: vec![
                QuestionOption {
                    submits: true,
                    ..QuestionOption::new("allow", "Allow")
                },
                QuestionOption::new("deny", "Deny"),
            ],
            default: "deny".to_string(),
            ..trust()
        };
        let table = QuestionTable::of(&[trust(), grant, plugin, form(), model_ask()]);
        let ids: Vec<&str> = table.entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["q-1", "q-g", "q-p", "q-2", "q-4"], "oldest first");
        for (entry, kind) in
            table
                .entries
                .iter()
                .zip(["trust", "grant", "plugin", "elicitation", "model"])
        {
            let vm = &entry.vm;
            assert_eq!(vm["v"], 1, "{kind}");
            assert_eq!(vm["kind"], kind, "{kind}");
            assert_eq!(vm["id"], entry.id, "{kind}");
            assert!(vm.is_object(), "{kind}");
            assert_eq!(vm["default"], entry.default, "{kind}");
            let choices: Vec<_> = vm["options"]
                .as_array()
                .unwrap()
                .iter()
                .map(|o| o["id"].as_str().unwrap())
                .collect();
            assert_eq!(choices, entry.choices, "{kind}");
        }
        let trust_vm = QuestionVm::from(&trust());
        let vm = serde_json::to_value(trust_vm).unwrap();
        assert_eq!(vm["source"], Value::Null, "no source when nobody asks");
        assert_eq!(vm["url"], Value::Null);
        assert_eq!(vm["options"][0]["label"], "Trust and load it");
        assert_eq!(vm["options"][0]["submits"], false);
        let plugin_vm = &table.entries[2].vm;
        assert_eq!(plugin_vm["source"], "dictation");
        assert_eq!(plugin_vm["options"][0]["submits"], true);
    }

    /// The vm of a form: each field with its `type`, and the bounds and
    /// values its kind carries.
    #[test]
    fn the_vm_of_a_form() {
        let mut asking = form();
        asking.fields.push(QuestionField {
            name: "team".to_string(),
            title: Some("Team".to_string()),
            description: Some("Who gets the ping".to_string()),
            kind: FieldKind::Choice {
                values: vec!["core".to_string(), "docs".to_string()],
                labels: vec!["Core".to_string(), "Docs".to_string()],
            },
            required: false,
            default: Some(Value::String("core".to_string())),
        });
        asking.fields.push(QuestionField {
            name: "size".to_string(),
            title: None,
            description: None,
            kind: FieldKind::Number {
                minimum: Some(0.5),
                maximum: Some(2.5),
            },
            required: true,
            default: None,
        });
        let vm = serde_json::to_value(QuestionVm::from(&asking)).unwrap();
        let fields = vm["fields"].as_array().unwrap();
        assert_eq!(fields.len(), 4);
        assert_eq!(fields[0]["name"], "name");
        assert_eq!(fields[0]["type"], "string");
        assert_eq!(fields[0]["required"], true);
        assert_eq!(fields[0]["title"], "Repository");
        assert_eq!(fields[1]["type"], "boolean");
        assert_eq!(fields[1]["required"], false);
        assert_eq!(fields[2]["type"], "choice");
        assert_eq!(fields[2]["values"], serde_json::json!(["core", "docs"]));
        assert_eq!(fields[2]["labels"], serde_json::json!(["Core", "Docs"]));
        assert_eq!(fields[2]["default"], "core");
        assert_eq!(fields[3]["type"], "number");
        assert_eq!(fields[3]["min"], 0.5);
        assert_eq!(fields[3]["max"], 2.5);
    }

    /// The vm of the model's `ask`: every item with its `type`, its options
    /// and the flags the card draws.
    #[test]
    fn the_vm_of_an_ask() {
        let vm = serde_json::to_value(QuestionVm::from(&model_ask())).unwrap();
        assert_eq!(
            vm["options"],
            serde_json::json!([
                { "id": "submit", "label": "Submit", "submits": true },
                { "id": "decline", "label": "Decline to answer", "submits": false },
            ])
        );
        let items = vm["items"].as_array().unwrap();
        assert_eq!(items.len(), 4);
        assert_eq!(items[0]["header"], "Auth");
        assert_eq!(items[0]["question"], "Which login should the CLI use?");
        assert_eq!(items[0]["type"], "select");
        assert_eq!(items[0]["options"][0]["label"], "OAuth");
        assert_eq!(items[0]["options"][0]["recommended"], true);
        assert_eq!(items[1]["type"], "multi");
        assert_eq!(items[2]["type"], "confirm");
        assert_eq!(items[3]["type"], "text");
        let mut asking = model_ask();
        asking.items[0].allow_other = true;
        asking.items[3].placeholder = Some("branch name".to_string());
        asking.items[3].multiline = true;
        let vm = serde_json::to_value(QuestionVm::from(&asking)).unwrap();
        let items = vm["items"].as_array().unwrap();
        assert_eq!(items[0]["allow_other"], true);
        assert_eq!(items[3]["placeholder"], "branch name");
        assert_eq!(items[3]["multiline"], true);
        assert_eq!(items[1]["allow_other"], false);
        assert_eq!(vm["fields"], serde_json::json!([]), "an ask has no fields");
    }

    #[tokio::test]
    async fn an_enter_right_after_the_card_comes_up_answers_nothing() {
        let (_dir, mut rt, _rx) = make_runtime().await;
        rt.handle_server_event(ServerEvent::Question { question: trust() })
            .await
            .unwrap();
        rt.handle_key(key(KeyCode::Enter)).await.unwrap();
        assert!(rt.question_open());
    }

    #[tokio::test]
    async fn a_digit_picks_its_option() {
        let (_dir, mut rt, rx) = make_runtime().await;
        shown(&mut rt, trust()).await;
        rt.handle_key(key(KeyCode::Char('2'))).await.unwrap();
        match rx.await.unwrap() {
            ClientRequest::Answer { choice, .. } => assert_eq!(choice, "skip"),
            other => panic!("expected Answer, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_form_is_filled_on_the_card_and_sent_with_its_option() {
        let (_dir, mut rt, rx) = make_runtime().await;
        shown(&mut rt, form()).await;
        // Submit with the required field empty stays on the card: two Downs
        // reach the option that submits, and the error comes back with the
        // missing field in focus.
        rt.handle_key(key(KeyCode::Down)).await.unwrap();
        rt.handle_key(key(KeyCode::Down)).await.unwrap();
        rt.handle_key(key(KeyCode::Enter)).await.unwrap();
        assert!(rt.question_open());
        assert!(screen(&mut rt).contains("Repository is required"));
        for c in "shop".chars() {
            rt.handle_key(key(KeyCode::Char(c))).await.unwrap();
        }
        assert!(screen(&mut rt).contains("Repository*: shop▏"));
        rt.handle_key(key(KeyCode::Down)).await.unwrap();
        rt.handle_key(key(KeyCode::Char(' '))).await.unwrap();
        rt.handle_key(key(KeyCode::Down)).await.unwrap();
        rt.handle_key(key(KeyCode::Enter)).await.unwrap();
        match rx.await.unwrap() {
            ClientRequest::Answer { choice, values, .. } => {
                assert_eq!(choice, "accept");
                let values = values.expect("the form's values");
                assert_eq!(values["name"], "shop");
                assert_eq!(values["private"], true);
            }
            other => panic!("expected Answer, got {other:?}"),
        }
    }

    /// Every way to take the option that submits a form sends what the
    /// card holds: Enter, Space and the option's digit.
    #[tokio::test]
    async fn every_key_that_submits_a_form_sends_its_values() {
        for submit in ["enter", "space", "digit"] {
            let (_dir, mut rt, rx) = make_runtime().await;
            shown(&mut rt, form()).await;
            for c in "shop".chars() {
                rt.handle_key(key(KeyCode::Char(c))).await.unwrap();
            }
            // Down to the second field, Down again to the option.
            rt.handle_key(key(KeyCode::Down)).await.unwrap();
            rt.handle_key(key(KeyCode::Down)).await.unwrap();
            let pressed = match submit {
                "enter" => key(KeyCode::Enter),
                "space" => key(KeyCode::Char(' ')),
                _ => key(KeyCode::Char('1')),
            };
            rt.handle_key(pressed).await.unwrap();
            match rx.await.unwrap() {
                ClientRequest::Answer { choice, values, .. } => {
                    assert_eq!(choice, "accept", "{submit}");
                    let values = values.expect("the form's values");
                    assert_eq!(values["name"], "shop", "{submit}: the typed value is sent");
                }
                other => panic!("{submit}: expected Answer, got {other:?}"),
            }
        }
        // The digit with a required field empty keeps the card, as Enter does.
        let (_dir, mut rt, _rx) = make_runtime().await;
        shown(&mut rt, form()).await;
        rt.handle_key(key(KeyCode::Down)).await.unwrap();
        rt.handle_key(key(KeyCode::Down)).await.unwrap();
        rt.handle_key(key(KeyCode::Char('1'))).await.unwrap();
        assert!(!rt.surface.question.sent, "nothing was sent");
        assert!(screen(&mut rt).contains("Repository is required"));
    }

    /// The minimal card cannot show a form: a digit on its submitting option
    /// sends nothing.
    #[tokio::test]
    async fn the_minimal_card_does_not_submit_a_form_it_cannot_fill() {
        let (_dir, mut rt, _rx) = make_runtime().await;
        shown(&mut rt, form()).await;
        rt.surface.question.fallback = true;
        rt.handle_key(key(KeyCode::Char('1'))).await.unwrap();
        assert!(!rt.surface.question.sent, "no answer went out");
        assert!(rt.surface.question.error.is_some(), "the card says why");
        rt.handle_key(key(KeyCode::Char('2'))).await.unwrap();
        assert!(rt.surface.question.sent, "a plain option still answers");
    }

    /// The minimal card has no room below six rows: it says so on one line
    /// and answers nothing, instead of taking digits and Esc for a card
    /// nobody can see. With room again it answers.
    #[tokio::test]
    async fn a_card_with_no_room_says_so_and_takes_no_answering_key() {
        let (_dir, mut rt, rx) = make_runtime().await;
        shown(&mut rt, trust()).await;
        rt.surface.question.fallback = true;
        let mut terminal = ratatui::Terminal::new(TestBackend::new(40, 5)).unwrap();
        terminal.draw(|f| rt.draw(f).expect("draw")).unwrap();
        let tiny: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(tiny.contains("terminal too small to answer"), "{tiny}");
        for code in [KeyCode::Char('1'), KeyCode::Enter, KeyCode::Esc] {
            rt.handle_key(key(code)).await.unwrap();
        }
        assert!(!rt.surface.question.sent, "nothing answered the card");
        let mut terminal = ratatui::Terminal::new(TestBackend::new(60, 20)).unwrap();
        terminal.draw(|f| rt.draw(f).expect("draw")).unwrap();
        assert!(!rt.surface.question.cannot_draw, "room again");
        rt.handle_key(key(KeyCode::Char('1'))).await.unwrap();
        assert!(rt.surface.question.sent, "answered with room");
        match rx.await.expect("an answer was sent") {
            ClientRequest::Answer { choice, .. } => assert_eq!(choice, "trust"),
            other => panic!("expected Answer, got {other:?}"),
        }
    }

    /// A question id means nothing across a daemon restart: it counts from
    /// `q-1` again, and a new `q-1` with other words starts a fresh card,
    /// not the old one's form, focus and open gap.
    #[tokio::test]
    async fn a_new_question_under_an_old_id_starts_a_fresh_card() {
        let (_dir, mut rt, _rx) = make_runtime().await;
        shown(&mut rt, form()).await;
        for c in "old".chars() {
            rt.handle_key(key(KeyCode::Char(c))).await.unwrap();
        }
        assert!(screen(&mut rt).contains("Repository*: old"));
        // The daemon restarts and counts from the same id again: its first
        // question is `q-2` once more, with other words.
        let mut again = form();
        again.title = "The MCP server other asks for input".to_string();
        rt.handle_server_event(ServerEvent::Question { question: again })
            .await
            .unwrap();
        let text = screen(&mut rt);
        assert!(text.contains("other asks"), "{text}");
        assert!(
            !text.contains("Repository*: old"),
            "the old form is not the new question's:\n{text}"
        );
        assert!(
            !rt.surface.question.quiet.admit(Instant::now()),
            "the new card starts with its gap"
        );
    }

    /// Bidirectional controls in a question's words show as code points.
    #[tokio::test]
    async fn bidi_controls_show_as_code_points_on_the_question_card() {
        let (_dir, mut rt, _rx) = make_runtime().await;
        let mut question = trust();
        question.title = "Trust /work/evil\u{202E}gnp.sh?".to_string();
        shown(&mut rt, question).await;
        let text = screen(&mut rt);
        assert!(!text.contains('\u{202E}'), "{text}");
        assert!(text.contains("evil\u{2039}U+202E\u{203a}gnp.sh"), "{text}");
    }

    /// The question card is drawn in Lua once, and again only when what it
    /// is drawn from changed: a key that moves it, a new size, a highlight.
    #[tokio::test]
    async fn the_question_card_is_drawn_in_lua_once_and_again_only_on_a_change() {
        fn frame(rt: &mut TuiRuntime, width: u16, height: u16) {
            let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|f| rt.draw(f).expect("draw")).unwrap();
        }
        let (_dir, mut rt, _rx) = make_runtime().await;
        shown(&mut rt, trust()).await;
        for _ in 0..3 {
            frame(&mut rt, 90, 30);
        }
        let settled = rt.lua.question_card_renders();
        assert!(settled >= 1, "the card was drawn");
        for _ in 0..10 {
            frame(&mut rt, 90, 30);
        }
        assert_eq!(
            rt.lua.question_card_renders(),
            settled,
            "ten frames of one card are no render"
        );
        frame(&mut rt, 100, 30);
        let resized = rt.lua.question_card_renders();
        assert!(resized > settled, "a new size draws it again");
        rt.handle_key(key(KeyCode::Up)).await.unwrap();
        frame(&mut rt, 100, 30);
        let moved = rt.lua.question_card_renders();
        assert!(moved > resized, "a key that moves the focus draws it again");
        for _ in 0..5 {
            frame(&mut rt, 100, 30);
        }
        assert_eq!(rt.lua.question_card_renders(), moved, "and then no more");
        rt.lua
            .eval_json(r##"rb.ui.hl.set("ui.question.body", { fg = "#010203" }) return 1"##)
            .expect("lua runs");
        frame(&mut rt, 100, 30);
        assert!(
            rt.lua.question_card_renders() > moved,
            "a highlight draws it again"
        );
        assert!(
            screen(&mut rt).contains("› 1. Trust and load it"),
            "the cached card is the card of the focus"
        );
    }

    /// A key that breaks the Lua driver is not replayed on the minimal
    /// card, which the user never saw: it answers nothing, and the next
    /// key (after the gap) answers the card on the screen.
    #[tokio::test]
    async fn a_key_that_breaks_the_driver_is_not_replayed_on_the_minimal_card() {
        let (_dir, mut rt, rx) = make_runtime().await;
        shown(&mut rt, trust()).await;
        rt.lua
            .eval_json(r#"rb.ui.question.answer = function() error("boom") end return 1"#)
            .expect("lua runs");
        rt.handle_key(key(KeyCode::Char('1'))).await.unwrap();
        assert!(
            rt.surface.question.fallback,
            "the minimal card is in charge"
        );
        assert!(!rt.surface.question.sent, "the broken key answered nothing");
        // The gap starts over: an immediate key is held back too.
        rt.handle_key(key(KeyCode::Char('1'))).await.unwrap();
        assert!(!rt.surface.question.sent, "inside the gap nothing answers");
        rt.surface.question.quiet = KeyQuiet::default();
        rt.handle_key(key(KeyCode::Char('1'))).await.unwrap();
        match rx.await.expect("an answer was sent") {
            ClientRequest::Answer { choice, .. } => assert_eq!(choice, "trust"),
            other => panic!("expected Answer, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_closed_question_leaves_the_card() {
        let (_dir, mut rt, _rx) = make_runtime().await;
        shown(&mut rt, trust()).await;
        rt.handle_server_event(ServerEvent::QuestionClosed {
            id: "q-1".to_string(),
            session_id: Some("s-1".to_string()),
            choice: Some("trust".to_string()),
        })
        .await
        .unwrap();
        assert!(!rt.question_open());
        assert!(!screen(&mut rt).contains("Trust the workspace"));
    }

    /// The terminal cursor one frame places, and the cell under it; `None`
    /// when the frame places none, which hides it.
    fn cursor(rt: &mut TuiRuntime) -> Option<(u16, u16, String)> {
        let mut terminal = ratatui::Terminal::new(TestBackend::new(90, 30)).unwrap();
        let ((), observation) = super::super::inspection::observe(|| {
            terminal
                .draw(|f| rt.draw(f).expect("draw"))
                .map(|_| ())
                .unwrap()
        });
        let at = observation.cursor?;
        let cell = terminal.backend().buffer()[(at.x, at.y)]
            .symbol()
            .to_string();
        Some((at.x, at.y, cell))
    }

    fn typed(text: &str) -> Vec<KeyEvent> {
        text.chars().map(|c| key(KeyCode::Char(c))).collect()
    }

    /// Whether the input draws its own cursor cell: the first letter of its
    /// placeholder painted unlike the rest of it.
    fn input_cursor_cell(rt: &mut TuiRuntime) -> bool {
        let mut terminal = ratatui::Terminal::new(TestBackend::new(90, 30)).unwrap();
        terminal.draw(|f| rt.draw(f).expect("draw")).unwrap();
        let buffer = terminal.backend().buffer();
        let hint = "Ask for a change";
        for y in 0..buffer.area.height {
            let row: String = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect();
            if let Some(at) = row.find(hint) {
                let x = row[..at].chars().count() as u16;
                return buffer[(x, y)].style() != buffer[(x + 1, y)].style();
            }
        }
        panic!("no placeholder on screen")
    }

    /// Regression: a question left the input's cursor where the input had
    /// been, below the card: the terminal's bar and the input's own cursor
    /// cell. A card with nothing being typed on it shows no cursor.
    #[tokio::test]
    async fn a_card_with_nothing_typed_in_shows_no_cursor() {
        let (_dir, mut rt, _rx) = make_runtime().await;
        rt.surface.mode = "insert".into();
        assert!(cursor(&mut rt).is_some(), "the input shows its cursor");
        assert!(input_cursor_cell(&mut rt), "and its cursor cell");
        shown(&mut rt, trust()).await;
        assert_eq!(cursor(&mut rt), None, "a trust card has no field");
        assert!(
            !input_cursor_cell(&mut rt),
            "the input below the card draws no cursor cell"
        );
        closed(&mut rt, "q-1", "skip").await;
        assert!(
            cursor(&mut rt).is_some(),
            "the card left: the input's cursor"
        );
        shown(&mut rt, model_ask()).await;
        assert_eq!(cursor(&mut rt), None, "a select item has no field");
    }

    /// Regression: the windows heard of the input's cursor while a card held
    /// the keys, so `rb.ui.cursor_pos` named a cursor no frame showed.
    #[tokio::test]
    async fn cursor_pos_is_nil_while_a_card_holds_the_keys() {
        let (_dir, mut rt, _rx) = make_runtime().await;
        rt.surface.mode = "insert".into();
        let pos = |rt: &mut TuiRuntime| {
            cursor(rt);
            rt.lua
                .eval_json("return rb.ui.cursor_pos()")
                .expect("lua runs")
        };
        assert!(pos(&mut rt).is_object(), "the input's cursor");
        shown(&mut rt, trust()).await;
        assert_eq!(pos(&mut rt), serde_json::Value::Null, "a trust card is up");
        closed(&mut rt, "q-1", "skip").await;
        assert!(pos(&mut rt).is_object(), "the card left");
        rt.surface.mode = "approval".into();
        rt.snapshot
            .approval
            .batch
            .push(crate::state::ApprovalRequestView {
                approval_id: "a-1".into(),
                session_id: "s-1".into(),
                tool_name: "shell".into(),
                args: serde_json::json!({ "command": "cargo build" }),
                ..Default::default()
            });
        assert_eq!(
            pos(&mut rt),
            serde_json::Value::Null,
            "an approval card is up"
        );
    }

    /// Regression: a picker open under a question kept its query cursor
    /// although the question holds the keys.
    #[tokio::test]
    async fn a_picker_under_a_question_shows_no_cursor() {
        let (_dir, mut rt, _rx) = make_runtime().await;
        rt.lua
            .raw()
            .load("rb.ui.picker.open({title='t', items={{label='a'}}, on_select=function() end})")
            .exec()
            .unwrap();
        rt.pump_ui_effects().await.unwrap();
        assert!(
            cursor(&mut rt).is_some(),
            "the picker's query has the cursor"
        );
        shown(&mut rt, trust()).await;
        assert_eq!(cursor(&mut rt), None, "the question holds the keys");
    }

    /// Every field typed on a card puts the cursor on its caret: a form's
    /// field, an ask's text, its Other row and its note.
    #[tokio::test]
    async fn the_cursor_sits_on_the_caret_of_the_field_being_typed() {
        let (_dir, mut rt, _rx) = make_runtime().await;
        rt.surface.mode = "insert".into();
        let on_caret = |rt: &mut TuiRuntime, what: &str| {
            let (x, y, cell) = cursor(rt).unwrap_or_else(|| panic!("{what}: no cursor"));
            assert_eq!(cell, "\u{258f}", "{what}: the cursor is on the caret");
            (x, y)
        };

        shown(&mut rt, form()).await;
        let (x, y) = on_caret(&mut rt, "the form's first field");
        for k in typed("shop") {
            rt.handle_key(k).await.unwrap();
        }
        assert_eq!(on_caret(&mut rt, "the typed field"), (x + 4, y));
        closed(&mut rt, "q-2", "cancel").await;

        // The ask: its text item holds the keys once its tab is in focus.
        shown(&mut rt, model_ask()).await;
        for k in [key(KeyCode::Tab), key(KeyCode::Tab), key(KeyCode::Tab)] {
            rt.handle_key(k).await.unwrap();
        }
        for k in typed("nd/ui") {
            rt.handle_key(k).await.unwrap();
        }
        on_caret(&mut rt, "the text item");
        // Past the visible row cap, the cursor follows the last wrapped row.
        for k in typed(&format!("{} last", " wrapped ▏".repeat(80))) {
            rt.handle_key(k).await.unwrap();
        }
        let (_, y) = on_caret(&mut rt, "the wrapped text item");
        assert!(
            screen(&mut rt)
                .lines()
                .nth(usize::from(y))
                .unwrap()
                .contains("last▏")
        );
        rt.handle_key(key(KeyCode::Esc)).await.unwrap();
        assert_eq!(cursor(&mut rt), None, "Esc leaves the input: no cursor");
        closed(&mut rt, "q-4", "decline").await;

        // The Other row of a select, and the note.
        let mut other = model_ask();
        other.items[0].allow_other = true;
        shown(&mut rt, other).await;
        for k in [key(KeyCode::Down), key(KeyCode::Down), key(KeyCode::Enter)] {
            rt.handle_key(k).await.unwrap();
        }
        let (x, y) = on_caret(&mut rt, "the Other row");
        for k in typed("Token") {
            rt.handle_key(k).await.unwrap();
        }
        assert_eq!(on_caret(&mut rt, "the Other text"), (x + 5, y));
        rt.handle_key(key(KeyCode::Esc)).await.unwrap();
        rt.handle_key(key(KeyCode::Char('n'))).await.unwrap();
        let (_, y) = on_caret(&mut rt, "the note");
        let row = screen(&mut rt)
            .lines()
            .nth(usize::from(y))
            .unwrap()
            .to_string();
        assert!(
            row.contains("note: \u{258f}"),
            "the caret is the note's: {row}"
        );
    }
}
