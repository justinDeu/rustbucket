use crate::actions::UiAction;
use crate::claims::{ClaimOwner, Shadowed};
use std::collections::BTreeMap;

/// A single key chord with optional modifiers.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeyChord {
    pub key: String,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

/// A sequence of one or more key chords.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeySequence(pub Vec<KeyChord>);

impl KeySequence {
    /// The sequence as a keymap file writes it: `<C-b>`, `<C-x><C-c>`, `gg`,
    /// `G`. What `rb.ui.keymap.list` and the diagnostics show.
    pub fn notation(&self) -> String {
        self.0.iter().map(KeyChord::notation).collect()
    }
}

impl KeyChord {
    /// The chord as a hint shows it for a person: `Ctrl+End`, `Alt+Enter`, `G`.
    pub fn label(&self) -> String {
        let named = self.notation();
        let Some(inner) = named.strip_prefix('<').and_then(|n| n.strip_suffix('>')) else {
            return named;
        };
        let (mut rest, mut out) = (inner, String::new());
        for (marker, word) in [("C-", "Ctrl+"), ("A-", "Alt+"), ("S-", "Shift+")] {
            if let Some(after) = rest.strip_prefix(marker) {
                out.push_str(word);
                rest = after;
            }
        }
        out.push_str(rest);
        out
    }

    pub fn notation(&self) -> String {
        let mut chars = self.key.chars();
        let single = match (chars.next(), chars.next()) {
            (Some(c), None) => Some(c),
            _ => None,
        };
        if let Some(c) = single
            && !self.ctrl
            && !self.alt
        {
            // A typed capital is its lowercase key plus shift.
            return if self.shift {
                c.to_uppercase().collect()
            } else {
                c.to_string()
            };
        }
        let name = match self.key.as_str() {
            "enter" => "Enter".to_string(),
            "esc" => "Esc".to_string(),
            "space" => "Space".to_string(),
            "tab" => "Tab".to_string(),
            "backtab" => "BackTab".to_string(),
            "backspace" => "Backspace".to_string(),
            "delete" => "Delete".to_string(),
            "up" => "Up".to_string(),
            "down" => "Down".to_string(),
            "left" => "Left".to_string(),
            "right" => "Right".to_string(),
            "pageup" => "PageUp".to_string(),
            "pagedown" => "PageDown".to_string(),
            "home" => "Home".to_string(),
            "end" => "End".to_string(),
            "insert" => "Insert".to_string(),
            other if other.starts_with('f') && other[1..].bytes().all(|b| b.is_ascii_digit()) => {
                other.to_uppercase()
            }
            other => other.to_string(),
        };
        format!(
            "<{}{}{}{name}>",
            if self.ctrl { "C-" } else { "" },
            if self.alt { "A-" } else { "" },
            if self.shift { "S-" } else { "" },
        )
    }
}

/// Composite key used as the BTreeMap key inside a mode's bindings.
/// A binding lives under a (mode, context, sequence) triple where context
/// is optional — `None` means mode-global.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct KeyBindingKey {
    pub mode: String,
    pub context: Option<String>,
    pub sequence: KeySequence,
}

impl KeyBindingKey {
    /// `insert <C-b>`, or `normal <Space> (in transcript)` for a key limited
    /// to a panel.
    pub fn describe(&self) -> String {
        match &self.context {
            Some(context) => format!("{} {} (in {context})", self.mode, self.sequence.notation()),
            None => format!("{} {}", self.mode, self.sequence.notation()),
        }
    }
}

/// What a slot holds once the claims are settled.
#[derive(Clone, Debug)]
pub struct KeyBinding {
    pub key: KeyBindingKey,
    pub action: UiAction,
    /// The action as the claimant named it.
    pub name: String,
    pub owner: ClaimOwner,
    pub desc: Option<String>,
}

/// One key that can follow a started chord.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Continuation {
    /// The key, as a keymap file writes it.
    pub key: String,
    /// When the key ends a binding: the action as its claimant named it, and
    /// the binding's description.
    pub action: Option<String>,
    pub desc: Option<String>,
    /// When the key starts longer chords: how many bindings continue it.
    pub more: usize,
}

/// Resolution result returned by `resolve`.
#[derive(Debug)]
pub enum KeyResolution {
    /// No binding matches and no prefix matches.
    None,
    /// The input is a prefix of at least one binding — wait for more keys.
    Pending,
    /// Exact match found.
    Match(Box<KeyBinding>),
}

#[derive(Debug, PartialEq, Eq)]
pub enum KeymapError {
    /// An empty sequence was provided.
    EmptySequence,
    /// The binding's action references itself (detected via LuaCallback ids).
    RecursiveSequence,
}

impl std::fmt::Display for KeymapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KeymapError::EmptySequence => write!(f, "key sequence must not be empty"),
            KeymapError::RecursiveSequence => {
                write!(f, "key sequence would create a recursive binding")
            }
        }
    }
}

impl std::error::Error for KeymapError {}

/// The modes that take keys through the keymap. Each keeps a binding to
/// `quit`, `cancel_or_exit` or `input.clear_or_cancel`, or the UI load warns.
pub(crate) const EXIT_MODES: &[&str] = &["insert", "normal", "approval", "search", "codeblock"];

/// The modes that resolve one key at a time: a sequence bound there can never
/// complete, because a pending prefix would swallow a character meant for the
/// query or the list.
const SINGLE_CHORD_MODES: &[&str] = &["search", "codeblock"];

/// Modes whose default bindings survive a bare `clear()`. A config written
/// before they existed (`rb.opt.ui.keymaps.bindings`, `rb.ui.keymap.clear()`)
/// has no entries for them and used to get these keys from the runtime.
/// `clear(mode)` drops one by name.
pub(crate) const MODAL_MODES: &[&str] = &["search", "codeblock"];

/// What one claimant wants a slot to do.
#[derive(Clone, Debug)]
struct Bound {
    action: UiAction,
    name: String,
    desc: Option<String>,
}

/// One claimant of a slot. `bound` is `None` for an `unset`: the claimant
/// wants the slot empty.
#[derive(Clone, Debug)]
struct Claim {
    owner: ClaimOwner,
    bound: Option<Bound>,
    /// Load order, for claimants of equal rank. Fixed at the first claim.
    seq: u64,
    /// The latest time this owner touched the slot, to order its own claims
    /// against each other.
    at: u64,
}

/// A `clear()` that still blocks claims of a lower rank that arrive later.
#[derive(Clone, Debug)]
struct Clear {
    owner: ClaimOwner,
    /// `None` is a bare `clear()`: every mode but the [`MODAL_MODES`].
    mode: Option<String>,
}

impl Clear {
    fn covers(&self, mode: &str) -> bool {
        match &self.mode {
            Some(wanted) => wanted == mode,
            None => !MODAL_MODES.contains(&mode),
        }
    }
}

/// A slot as `rb.ui.keymap.list` reports it.
#[derive(Clone, Debug)]
pub struct SlotInfo {
    pub key: KeyBindingKey,
    pub winner: ClaimOwner,
    /// The action name, or `None` when the winner unset the slot.
    pub action: Option<String>,
    pub desc: Option<String>,
    pub shadowed: Vec<(ClaimOwner, Option<String>)>,
}

/// Registry of all key bindings indexed by (mode, context, sequence).
///
/// Every claimant of a slot is kept. `bindings` holds the settled winner of
/// each slot, so `resolve` stays two map lookups.
#[derive(Debug, Default)]
pub struct KeymapRegistry {
    claims: BTreeMap<KeyBindingKey, Vec<Claim>>,
    clears: Vec<Clear>,
    bindings: BTreeMap<KeyBindingKey, KeyBinding>,
    next_seq: u64,
}

impl KeymapRegistry {
    /// Claim a slot for `owner`. Never fails on a taken slot: the claimant of
    /// the highest rank holds it, and the others are listed as shadowed. An
    /// owner that claims a slot twice keeps one claim, the later one.
    pub fn set(
        &mut self,
        owner: ClaimOwner,
        key: KeyBindingKey,
        action: UiAction,
        name: String,
        desc: Option<String>,
    ) -> Result<(), KeymapError> {
        if key.sequence.0.is_empty() {
            return Err(KeymapError::EmptySequence);
        }
        let bound = Bound { action, name, desc };
        self.claim(owner, key, Some(bound));
        Ok(())
    }

    /// Claim a slot as empty. Without a context it empties the key in every
    /// context of `mode`, the way a user reads "this key does nothing".
    pub fn unset(
        &mut self,
        owner: ClaimOwner,
        mode: &str,
        sequence: KeySequence,
        context: Option<String>,
    ) -> Result<(), KeymapError> {
        if sequence.0.is_empty() {
            return Err(KeymapError::EmptySequence);
        }
        let key = KeyBindingKey {
            mode: mode.to_string(),
            context,
            sequence,
        };
        self.claim(owner, key, None);
        Ok(())
    }

    fn claim(&mut self, owner: ClaimOwner, key: KeyBindingKey, bound: Option<Bound>) {
        // A `clear()` of a stronger owner already emptied the mode for this
        // claimant, whatever order the files load in.
        if self
            .clears
            .iter()
            .any(|c| c.covers(&key.mode) && c.owner.rank() > owner.rank())
        {
            return;
        }
        let at = self.next_seq;
        self.next_seq += 1;
        let claims = self.claims.entry(key.clone()).or_default();
        match claims.iter_mut().find(|c| c.owner == owner) {
            Some(existing) => {
                existing.bound = bound;
                existing.at = at;
            }
            None => claims.push(Claim {
                owner,
                bound,
                seq: at,
                at,
            }),
        }
        self.settle(&key);
        if key.context.is_none() {
            // An unset of the mode-global slot reaches the contexts below it.
            let below: Vec<KeyBindingKey> = self
                .claims
                .keys()
                .filter(|k| k.context.is_some() && k.mode == key.mode && k.sequence == key.sequence)
                .cloned()
                .collect();
            for k in below {
                self.settle(&k);
            }
        }
    }

    /// Whether `owner` still holds a claim — a binding or an unset — on
    /// `key`. A `clear` of a stronger owner drops claims without telling the
    /// caller, and the callback of a function binding goes with its claim.
    pub fn holds(&self, owner: &ClaimOwner, key: &KeyBindingKey) -> bool {
        self.claims
            .get(key)
            .is_some_and(|claims| claims.iter().any(|c| &c.owner == owner))
    }

    /// The claims that compete for `key`: its own, and for a context slot the
    /// unsets of the mode-global slot.
    fn contenders(&self, key: &KeyBindingKey) -> Vec<&Claim> {
        let mut out: Vec<&Claim> = self
            .claims
            .get(key)
            .map(|claims| claims.iter().collect())
            .unwrap_or_default();
        if key.context.is_some() {
            let global = KeyBindingKey {
                context: None,
                ..key.clone()
            };
            if let Some(claims) = self.claims.get(&global) {
                out.extend(claims.iter().filter(|c| c.bound.is_none()));
            }
            // One owner speaks once: its later word, a context binding or a
            // global unset, stands against its earlier one.
            let all = out.clone();
            out.retain(|c| {
                !all.iter()
                    .any(|other| other.owner == c.owner && other.at > c.at)
            });
        }
        out
    }

    fn settle(&mut self, key: &KeyBindingKey) {
        let winner = ClaimOwner::winner(
            self.contenders(key)
                .into_iter()
                .map(|c| (c, c.owner.rank(), c.seq)),
        );
        let settled = winner.and_then(|claim| {
            claim.bound.as_ref().map(|bound| KeyBinding {
                key: key.clone(),
                action: bound.action.clone(),
                name: bound.name.clone(),
                owner: claim.owner.clone(),
                desc: bound.desc.clone(),
            })
        });
        match settled {
            Some(binding) => {
                self.bindings.insert(key.clone(), binding);
            }
            None => {
                self.bindings.remove(key);
            }
        }
    }

    /// Drop the claims of every owner ranked below `owner`, and the ones
    /// `owner` made so far, in `mode` or, without one, in every mode but the
    /// [`MODAL_MODES`]. Lower-ranked claims that arrive later are dropped too,
    /// so the result does not depend on which file loads first.
    pub fn clear(&mut self, owner: ClaimOwner, mode: Option<&str>) {
        let marker = Clear {
            owner: owner.clone(),
            mode: mode.map(str::to_string),
        };
        for (key, claims) in &mut self.claims {
            if marker.covers(&key.mode) {
                claims.retain(|c| {
                    c.owner.rank() > owner.rank()
                        || c.owner != owner && c.owner.rank() == owner.rank()
                });
            }
        }
        self.claims.retain(|_, claims| !claims.is_empty());
        self.clears.push(marker);
        let keys: Vec<KeyBindingKey> = self
            .bindings
            .keys()
            .chain(self.claims.keys())
            .cloned()
            .collect();
        for key in keys {
            self.settle(&key);
        }
    }

    /// The enabled, context-free action bound to the single chord `chord` in
    /// `mode`.
    pub(crate) fn bound_action(&self, mode: &str, chord: &KeyChord) -> Option<&UiAction> {
        let key = KeyBindingKey {
            mode: mode.to_string(),
            context: None,
            sequence: KeySequence(vec![chord.clone()]),
        };
        self.bindings.get(&key).map(|b| &b.action)
    }

    /// Whether the user's or a project's file bound the single chord `chord`
    /// in `mode`. Only their choice stands against the Ctrl+C fallback: a
    /// plugin's binding does not turn off the way out.
    pub(crate) fn bound_by_the_user(&self, mode: &str, chord: &KeyChord) -> bool {
        let key = KeyBindingKey {
            mode: mode.to_string(),
            context: None,
            sequence: KeySequence(vec![chord.clone()]),
        };
        self.bindings.get(&key).is_some_and(|b| {
            matches!(
                b.owner,
                ClaimOwner::User | ClaimOwner::Project | ClaimOwner::ProjectLocal
            )
        })
    }

    /// The modes in which a plugin other than the bundled ones holds Ctrl+C.
    pub(crate) fn ctrl_c_held_by_plugins(&self) -> Vec<(String, ClaimOwner)> {
        self.bindings
            .values()
            .filter(|b| {
                let [chord] = b.key.sequence.0.as_slice() else {
                    return false;
                };
                b.key.context.is_none()
                    && chord.ctrl
                    && !chord.alt
                    && !chord.shift
                    && chord.key == "c"
                    && matches!(b.owner, ClaimOwner::Plugin { .. })
                    && !b.owner.is_bundled()
                    // Binding it to a way out takes nothing away, whatever
                    // the plugin's name or rank.
                    && !b.action.is_exit_path()
            })
            .map(|b| (b.key.mode.clone(), b.owner.clone()))
            .collect()
    }

    /// Resolve a partial or complete input sequence in a given mode and optional context.
    ///
    /// Context-specific bindings beat mode-global bindings for an exact match.
    /// A prefix of any binding reachable in the current context returns
    /// `Pending`.
    pub fn resolve(&self, mode: &str, context: Option<&str>, input: &[KeyChord]) -> KeyResolution {
        if input.is_empty() {
            return KeyResolution::None;
        }

        let input_seq = KeySequence(input.to_vec());

        // Check for exact match in context-specific, then mode-global.
        for ctx in [context, None] {
            let key = KeyBindingKey {
                mode: mode.to_string(),
                context: ctx.map(|s| s.to_string()),
                sequence: input_seq.clone(),
            };
            if let Some(b) = self.bindings.get(&key) {
                return KeyResolution::Match(Box::new(b.clone()));
            }
        }

        // Check for prefix match — if input is a prefix of any binding,
        // return Pending so the caller waits for more keys.
        let is_prefix = self.bindings.values().any(|b| {
            if b.key.mode != mode {
                return false;
            }
            // A binding is only a candidate prefix for the active context if
            // its context is None (mode-global) or equals the current context
            // — mirroring the exact-match loop above. Without this, a chord
            // registered for one panel's context would make a key Pending in
            // another panel and swallow the next keystroke.
            if b.key.context.is_some() && b.key.context.as_deref() != context {
                return false;
            }
            let seq = &b.key.sequence.0;
            seq.len() > input.len() && seq.starts_with(input)
        });

        if is_prefix {
            KeyResolution::Pending
        } else {
            KeyResolution::None
        }
    }

    /// The keys that can follow `prefix` in `mode`, sorted. Bindings of a
    /// context other than `context` do not count, as for `resolve`.
    pub fn continuations(
        &self,
        mode: &str,
        context: Option<&str>,
        prefix: &[KeyChord],
    ) -> Vec<Continuation> {
        let mut found: std::collections::BTreeMap<String, Continuation> = Default::default();
        for b in self.bindings.values() {
            if b.key.mode != mode
                || (b.key.context.is_some() && b.key.context.as_deref() != context)
            {
                continue;
            }
            let seq = &b.key.sequence.0;
            if seq.len() <= prefix.len() || !seq.starts_with(prefix) {
                continue;
            }
            let next = seq[prefix.len()].notation();
            let entry = found.entry(next.clone()).or_insert_with(|| Continuation {
                key: next,
                action: None,
                desc: None,
                more: 0,
            });
            if seq.len() == prefix.len() + 1 {
                entry.action = Some(b.name.clone());
                entry.desc = b.desc.clone();
            } else {
                entry.more += 1;
            }
        }
        found.into_values().collect()
    }

    /// The action bound to the single chord `chord` in `mode`, when it is one
    /// that may run ahead of a modal key handler ([`UiAction::is_interrupt`]).
    /// Two map lookups, no prefix scan: it runs on every key.
    pub(crate) fn interrupt_action(
        &self,
        mode: &str,
        context: Option<&str>,
        chord: &KeyChord,
    ) -> Option<UiAction> {
        for ctx in [context, None] {
            let key = KeyBindingKey {
                mode: mode.to_string(),
                context: ctx.map(str::to_string),
                sequence: KeySequence(vec![chord.clone()]),
            };
            if let Some(b) = self.bindings.get(&key) {
                return b.action.is_interrupt().then(|| b.action.clone());
            }
        }
        None
    }

    /// Whether `mode` has a binding that can fire and reaches an exit
    /// (`quit`, `cancel_or_exit`, `input.clear_or_cancel`). A binding limited
    /// to a context fires only in that panel, and a sequence cannot complete
    /// in a mode that resolves one key at a time, so neither counts.
    pub(crate) fn mode_has_exit(&self, mode: &str) -> bool {
        let single = SINGLE_CHORD_MODES.contains(&mode);
        self.bindings.values().any(|b| {
            b.key.mode == mode
                && b.key.context.is_none()
                && b.action.is_exit_path()
                && (!single || b.key.sequence.0.len() == 1)
        })
    }

    /// The modes of `modes` that [`Self::mode_has_exit`] fails.
    pub(crate) fn modes_without_exit<'a>(&self, modes: &[&'a str]) -> Vec<&'a str> {
        modes
            .iter()
            .copied()
            .filter(|mode| !self.mode_has_exit(mode))
            .collect()
    }

    /// The settled binding of every slot that holds one.
    pub fn bindings(&self) -> Vec<&KeyBinding> {
        self.bindings.values().collect()
    }

    /// Every slot somebody claimed, with the winner and the claimants it
    /// shadows, in slot order. A slot whose winner unset it has no action.
    pub fn slots(&self) -> Vec<SlotInfo> {
        let mut out = Vec::new();
        for key in self.claims.keys() {
            let mut contenders = self.contenders(key);
            contenders.sort_by_key(|c| (std::cmp::Reverse(c.owner.rank()), c.seq));
            let Some((winner, losers)) = contenders.split_first() else {
                continue;
            };
            out.push(SlotInfo {
                key: key.clone(),
                winner: winner.owner.clone(),
                action: winner.bound.as_ref().map(|b| b.name.clone()),
                desc: winner.bound.as_ref().and_then(|b| b.desc.clone()),
                shadowed: losers
                    .iter()
                    .map(|c| (c.owner.clone(), c.bound.as_ref().map(|b| b.name.clone())))
                    .collect(),
            });
        }
        out
    }

    /// One finding per claimant that lost a slot and is worth hearing about.
    pub fn shadowed(&self) -> Vec<Shadowed> {
        let what = |name: &Option<String>| name.clone().unwrap_or_else(|| "unset".to_string());
        let mut out = Vec::new();
        for slot in self.slots() {
            for (loser, loser_action) in &slot.shadowed {
                let found = Shadowed {
                    slot: slot.key.describe(),
                    loser: loser.clone(),
                    loser_what: what(loser_action),
                    winner: slot.winner.clone(),
                    winner_what: what(&slot.action),
                };
                if found.is_worth_a_warning() {
                    out.push(found);
                }
            }
        }
        out
    }
}

// ── shifted characters ─────────────────────────────────────────────────────

/// Shifted symbols on a US layout, as (base key, shifted char). Base keys and
/// shifted chars are disjoint sets, so a lookup never confuses the two.
const US_SHIFTED_SYMBOLS: &[(char, char)] = &[
    ('1', '!'),
    ('2', '@'),
    ('3', '#'),
    ('4', '$'),
    ('5', '%'),
    ('6', '^'),
    ('7', '&'),
    ('8', '*'),
    ('9', '('),
    ('0', ')'),
    ('-', '_'),
    ('=', '+'),
    ('[', '{'),
    (']', '}'),
    ('\\', '|'),
    (';', ':'),
    ('\'', '"'),
    (',', '<'),
    ('.', '>'),
    ('/', '?'),
    ('`', '~'),
];

pub(crate) fn single_char(mut iter: impl Iterator<Item = char>) -> Option<char> {
    match (iter.next(), iter.next()) {
        (Some(c), None) => Some(c),
        _ => None,
    }
}

/// The lowercase form of `c`, when it is one char and differs from `c`.
fn lowercase_of(c: char) -> Option<char> {
    single_char(c.to_lowercase()).filter(|l| *l != c)
}

/// The uppercase form of `c`, when it is one char and differs from `c`.
fn uppercase_of(c: char) -> Option<char> {
    single_char(c.to_uppercase()).filter(|u| *u != c)
}

/// The char a key produces with Shift held: capitals for letters, a US
/// layout for symbols. A char that is already shifted passes through, so it
/// is safe to apply to whatever a terminal reported.
pub(crate) fn shifted_char(c: char) -> char {
    if let Some(u) = uppercase_of(c) {
        return u;
    }
    US_SHIFTED_SYMBOLS
        .iter()
        .find(|(base, _)| *base == c)
        .map_or(c, |(_, shifted)| *shifted)
}

/// Canonical (key, shift) for a char key, so a binding matches in every
/// reporting mode. A capital letter is its lowercase key plus shift, which is
/// also how `G` and `<S-g>` read in a keymap. A shifted symbol with no Ctrl
/// or Alt is the symbol itself without a shift bit, which is how `!` reads.
pub(crate) fn canonical_char_key(c: char, shift: bool, ctrl_or_alt: bool) -> (char, bool) {
    if let Some(lower) = lowercase_of(c) {
        return (lower, true);
    }
    if uppercase_of(c).is_some() {
        return (c, shift);
    }
    if shift && !ctrl_or_alt {
        return (shifted_char(c), false);
    }
    (c, shift)
}

// ── chord parsing ──────────────────────────────────────────────────────────

#[derive(Debug, PartialEq, Eq)]
pub enum KeyChordParseError {
    Empty,
    UnknownModifier(String),
    EmptyKey,
}

impl std::fmt::Display for KeyChordParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KeyChordParseError::Empty => write!(f, "empty chord string"),
            KeyChordParseError::UnknownModifier(m) => write!(f, "unknown modifier: {m}"),
            KeyChordParseError::EmptyKey => write!(f, "no key after modifiers"),
        }
    }
}

impl std::error::Error for KeyChordParseError {}

/// Parse a single chord string like `"ctrl-p"`, `"alt-shift-x"`, `"enter"`,
/// `"esc"`, `"up"`, `"pageup"`, or a bare character.
pub fn parse_chord(s: &str) -> Result<KeyChord, KeyChordParseError> {
    if s.is_empty() {
        return Err(KeyChordParseError::Empty);
    }

    // Special-case: a lone "-" is the minus key (`-`.split('-') would otherwise
    // yield `["", ""]` and be misread as an empty modifier).
    if s == "-" {
        return Ok(KeyChord {
            key: "-".to_string(),
            ctrl: false,
            alt: false,
            shift: false,
        });
    }

    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;

    let parts: Vec<&str> = s.split('-').collect();
    // The key is the last token; everything before it is a modifier.
    // A trailing "--" means the key itself is the minus key: the final "-"
    // is the modifier separator and the preceding "-" is the literal key
    // (e.g. "ctrl--" splits to ["ctrl", "", ""]).
    let (modifiers, key_part) = if parts.len() == 1 {
        (&parts[..0], parts[0])
    } else if parts[parts.len() - 1].is_empty() && parts[parts.len() - 2].is_empty() {
        (&parts[..parts.len() - 2], "-")
    } else {
        (&parts[..parts.len() - 1], parts[parts.len() - 1])
    };

    for modifier in modifiers {
        match *modifier {
            "ctrl" => ctrl = true,
            "alt" => alt = true,
            "shift" => shift = true,
            other => return Err(KeyChordParseError::UnknownModifier(other.to_string())),
        }
    }

    if key_part.is_empty() {
        return Err(KeyChordParseError::EmptyKey);
    }

    // A lone character keeps its case: `G` is `g` plus shift, the same chord
    // the runtime builds for a typed capital. Named keys are lowercased.
    let mut chars = key_part.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        let (key, shift) = canonical_char_key(c, shift, ctrl || alt);
        return Ok(KeyChord {
            key: key.to_string(),
            ctrl,
            alt,
            shift,
        });
    }

    Ok(KeyChord {
        key: key_part.to_lowercase(),
        ctrl,
        alt,
        shift,
    })
}

/// Parse a whitespace-separated sequence of chords (e.g. `"g t"` → two chords).
pub fn parse_sequence(s: &str) -> Result<KeySequence, KeyChordParseError> {
    let chords: Result<Vec<KeyChord>, _> = s.split_whitespace().map(parse_chord).collect();
    let chords = chords?;
    if chords.is_empty() {
        return Err(KeyChordParseError::Empty);
    }
    Ok(KeySequence(chords))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::UiAction;

    #[test]
    fn a_chord_reads_for_a_person_as_ctrl_end_alt_enter_and_a_capital() {
        let label = |text: &str| parse_chord(text).unwrap().label();
        assert_eq!(label("ctrl-end"), "Ctrl+End");
        assert_eq!(label("alt-enter"), "Alt+Enter");
        assert_eq!(label("ctrl-shift-y"), "Ctrl+Shift+y");
        assert_eq!(label("G"), "G");
        assert_eq!(label("pagedown"), "PageDown");
    }

    use crate::claims::PluginRootKind;

    fn plugin(name: &str, root: PluginRootKind) -> ClaimOwner {
        ClaimOwner::Plugin {
            name: name.to_string(),
            root,
        }
    }

    fn slot(mode: &str, context: Option<&str>, seq: KeySequence) -> KeyBindingKey {
        KeyBindingKey {
            mode: mode.to_string(),
            context: context.map(|s| s.to_string()),
            sequence: seq,
        }
    }

    fn set(
        reg: &mut KeymapRegistry,
        owner: &ClaimOwner,
        mode: &str,
        context: Option<&str>,
        seq: KeySequence,
        action: UiAction,
        name: &str,
    ) {
        reg.set(
            owner.clone(),
            slot(mode, context, seq),
            action,
            name.to_string(),
            None,
        )
        .unwrap();
    }

    fn winner_name(reg: &KeymapRegistry, mode: &str, seq: &KeySequence) -> Option<String> {
        match reg.resolve(mode, None, &seq.0) {
            KeyResolution::Match(b) => Some(b.name),
            _ => None,
        }
    }

    fn chord(key: &str) -> KeyChord {
        KeyChord {
            key: key.to_string(),
            ctrl: false,
            alt: false,
            shift: false,
        }
    }

    fn seq1(key: &str) -> KeySequence {
        KeySequence(vec![chord(key)])
    }

    #[test]
    fn parse_chord_reads_modifiers_and_key_names() {
        // (text, ctrl, alt, shift, key)
        for (text, ctrl, alt, shift, key) in [
            ("ctrl-p", true, false, false, "p"),
            ("alt-shift-x", false, true, true, "x"),
            ("enter", false, false, false, "enter"),
            ("esc", false, false, false, "esc"),
            ("up", false, false, false, "up"),
            ("pageup", false, false, false, "pageup"),
        ] {
            let c = parse_chord(text).unwrap();
            assert_eq!(
                (c.ctrl, c.alt, c.shift, c.key.as_str()),
                (ctrl, alt, shift, key),
                "{text}"
            );
        }
    }

    #[test]
    fn parse_chord_lone_minus() {
        // Regression: `-`.split('-') yields ["", ""] which previously produced
        // UnknownModifier("") despite the comment claiming a lone "-" is handled.
        let c = parse_chord("-").unwrap();
        assert_eq!(c.key, "-");
        assert!(!c.ctrl && !c.alt && !c.shift);
    }

    #[test]
    fn parse_chord_ctrl_minus() {
        // Regression: "ctrl--" splits to ["ctrl", "", ""] and previously failed
        // with UnknownModifier("") instead of treating the trailing "--" as the
        // minus key.
        let c = parse_chord("ctrl--").unwrap();
        assert_eq!(c.key, "-");
        assert!(c.ctrl);
        assert!(!c.alt && !c.shift);
    }

    #[test]
    fn parse_chord_minus_with_other_modifiers() {
        let c = parse_chord("alt-shift--").unwrap();
        assert_eq!(c.key, "-");
        assert!(c.alt && c.shift);
        assert!(!c.ctrl);
    }

    #[test]
    fn parse_chord_trailing_single_dash_still_errors() {
        // "x-" is not a valid minus chord (only a trailing "--" is); preserve the
        // historical error rather than silently swallowing the "x".
        assert!(matches!(
            parse_chord("x-"),
            Err(KeyChordParseError::UnknownModifier(_))
        ));
    }

    #[test]
    fn context_specific_binding_beats_mode_global() {
        let mut reg = KeymapRegistry::default();
        let s = seq1("g");
        set(
            &mut reg,
            &ClaimOwner::User,
            "normal",
            None,
            s.clone(),
            UiAction::Noop,
            "global",
        );
        set(
            &mut reg,
            &ClaimOwner::User,
            "normal",
            Some("panel-a"),
            s.clone(),
            UiAction::Quit,
            "panel-a-src",
        );
        match reg.resolve("normal", Some("panel-a"), &s.0) {
            KeyResolution::Match(b) => assert_eq!(b.name, "panel-a-src"),
            other => panic!("expected Match, got {other:?}"),
        }
    }

    #[test]
    fn a_taken_slot_goes_to_the_higher_rank_whatever_the_load_order() {
        let s = seq1("x");
        let bundled = plugin("ui", PluginRootKind::Bundled);
        let extra = plugin("extra", PluginRootKind::User);

        let mut reg = KeymapRegistry::default();
        set(
            &mut reg,
            &bundled,
            "normal",
            None,
            s.clone(),
            UiAction::Noop,
            "default",
        );
        set(
            &mut reg,
            &extra,
            "normal",
            None,
            s.clone(),
            UiAction::Quit,
            "extra",
        );
        set(
            &mut reg,
            &ClaimOwner::User,
            "normal",
            None,
            s.clone(),
            UiAction::Noop,
            "mine",
        );
        assert_eq!(winner_name(&reg, "normal", &s).as_deref(), Some("mine"));

        // The user's file loads first: same result.
        let mut reg = KeymapRegistry::default();
        set(
            &mut reg,
            &ClaimOwner::User,
            "normal",
            None,
            s.clone(),
            UiAction::Noop,
            "mine",
        );
        set(
            &mut reg,
            &extra,
            "normal",
            None,
            s.clone(),
            UiAction::Quit,
            "extra",
        );
        set(
            &mut reg,
            &bundled,
            "normal",
            None,
            s.clone(),
            UiAction::Noop,
            "default",
        );
        assert_eq!(winner_name(&reg, "normal", &s).as_deref(), Some("mine"));
        let slots = reg.slots();
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].winner, ClaimOwner::User);
        let losers: Vec<_> = slots[0].shadowed.iter().map(|(o, _)| o.key()).collect();
        assert_eq!(losers, ["plugin:extra", "plugin:ui"]);
    }

    #[test]
    fn equal_ranks_go_to_the_first_in_load_order_and_an_owner_updates_its_own_claim() {
        let s = seq1("x");
        let a = plugin("a", PluginRootKind::User);
        let b = plugin("b", PluginRootKind::User);
        let mut reg = KeymapRegistry::default();
        set(
            &mut reg,
            &a,
            "normal",
            None,
            s.clone(),
            UiAction::Noop,
            "a1",
        );
        set(
            &mut reg,
            &b,
            "normal",
            None,
            s.clone(),
            UiAction::Quit,
            "b1",
        );
        assert_eq!(winner_name(&reg, "normal", &s).as_deref(), Some("a1"));
        set(
            &mut reg,
            &a,
            "normal",
            None,
            s.clone(),
            UiAction::Noop,
            "a2",
        );
        assert_eq!(winner_name(&reg, "normal", &s).as_deref(), Some("a2"));
        assert_eq!(reg.slots()[0].shadowed.len(), 1);
    }

    #[test]
    fn unset_empties_a_slot_at_its_rank_and_a_higher_claim_fills_it_again() {
        let s = seq1("x");
        let bundled = plugin("ui", PluginRootKind::Bundled);
        let mut reg = KeymapRegistry::default();
        set(
            &mut reg,
            &bundled,
            "normal",
            None,
            s.clone(),
            UiAction::Noop,
            "default",
        );
        reg.unset(ClaimOwner::User, "normal", s.clone(), None)
            .unwrap();
        assert_eq!(winner_name(&reg, "normal", &s), None);
        // A plugin cannot fill what the user emptied.
        set(
            &mut reg,
            &plugin("late", PluginRootKind::Session),
            "normal",
            None,
            s.clone(),
            UiAction::Quit,
            "late",
        );
        assert_eq!(winner_name(&reg, "normal", &s), None);
        set(
            &mut reg,
            &ClaimOwner::User,
            "normal",
            None,
            s.clone(),
            UiAction::Quit,
            "mine",
        );
        assert_eq!(winner_name(&reg, "normal", &s).as_deref(), Some("mine"));
    }

    #[test]
    fn an_unset_without_a_context_reaches_the_contexts_of_the_mode() {
        let s = seq1("x");
        let bundled = plugin("ui", PluginRootKind::Bundled);
        let mut reg = KeymapRegistry::default();
        set(
            &mut reg,
            &bundled,
            "picker",
            Some("models"),
            s.clone(),
            UiAction::Noop,
            "pick",
        );
        assert!(matches!(
            reg.resolve("picker", Some("models"), &s.0),
            KeyResolution::Match(_)
        ));
        reg.unset(ClaimOwner::User, "picker", s.clone(), None)
            .unwrap();
        assert!(matches!(
            reg.resolve("picker", Some("models"), &s.0),
            KeyResolution::None
        ));
    }

    #[test]
    fn clear_drops_lower_ranks_now_and_later_but_not_modal_modes() {
        let bundled = plugin("ui", PluginRootKind::Bundled);
        let mut reg = KeymapRegistry::default();
        set(
            &mut reg,
            &bundled,
            "normal",
            None,
            seq1("x"),
            UiAction::Noop,
            "x",
        );
        set(
            &mut reg,
            &bundled,
            "search",
            None,
            seq1("y"),
            UiAction::Noop,
            "y",
        );
        reg.clear(ClaimOwner::User, None);
        assert_eq!(winner_name(&reg, "normal", &seq1("x")), None);
        assert_eq!(
            winner_name(&reg, "search", &seq1("y")).as_deref(),
            Some("y")
        );
        // A bundled plugin that loads after the user's clear is cleared too.
        set(
            &mut reg,
            &bundled,
            "normal",
            None,
            seq1("z"),
            UiAction::Noop,
            "z",
        );
        assert_eq!(winner_name(&reg, "normal", &seq1("z")), None);
        // The user's own claims after the clear stand.
        set(
            &mut reg,
            &ClaimOwner::User,
            "normal",
            None,
            seq1("w"),
            UiAction::Noop,
            "w",
        );
        assert_eq!(
            winner_name(&reg, "normal", &seq1("w")).as_deref(),
            Some("w")
        );
        reg.clear(ClaimOwner::User, Some("search"));
        assert_eq!(winner_name(&reg, "search", &seq1("y")), None);
    }

    #[test]
    fn a_bundled_default_overridden_by_the_user_is_not_a_warning_but_a_plugin_clash_is() {
        let s = seq1("x");
        let mut reg = KeymapRegistry::default();
        set(
            &mut reg,
            &plugin("ui", PluginRootKind::Bundled),
            "normal",
            None,
            s.clone(),
            UiAction::Noop,
            "default",
        );
        set(
            &mut reg,
            &ClaimOwner::User,
            "normal",
            None,
            s.clone(),
            UiAction::Quit,
            "mouse.toggle",
        );
        assert!(reg.shadowed().is_empty());

        let t = seq1("y");
        set(
            &mut reg,
            &plugin("wordcount", PluginRootKind::User),
            "normal",
            None,
            t.clone(),
            UiAction::Noop,
            "toggle_panel.wordcount",
        );
        set(
            &mut reg,
            &ClaimOwner::User,
            "normal",
            None,
            t,
            UiAction::Quit,
            "mouse.toggle",
        );
        let found = reg.shadowed();
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].message(),
            "normal y: plugin:wordcount's toggle_panel.wordcount is shadowed by user's mouse.toggle"
        );
    }

    #[test]
    fn notation_reads_as_a_keymap_file_writes_it() {
        let n = |s: &str| parse_sequence(s).unwrap().notation();
        assert_eq!(n("ctrl-b"), "<C-b>");
        assert_eq!(n("g t"), "gt");
        assert_eq!(n("enter"), "<Enter>");
        assert_eq!(n("alt-shift-x"), "<A-S-x>");
        assert_eq!(n("f12"), "<F12>");
    }

    #[test]
    fn multi_key_prefix_returns_pending() {
        let mut reg = KeymapRegistry::default();
        // Register "g t" sequence.
        let gt = parse_sequence("g t").unwrap();
        set(
            &mut reg,
            &ClaimOwner::User,
            "normal",
            None,
            gt,
            UiAction::FocusNext,
            "src",
        );

        // Resolving just "g" should be Pending.
        let g_only = parse_sequence("g").unwrap();
        assert!(matches!(
            reg.resolve("normal", None, &g_only.0),
            KeyResolution::Pending
        ));
    }

    #[test]
    fn prefix_match_is_scoped_to_active_context() {
        let mut reg = KeymapRegistry::default();

        // Register a "g t" chord scoped to panel-a.
        let gt = parse_sequence("g t").unwrap();
        set(
            &mut reg,
            &ClaimOwner::User,
            "normal",
            Some("panel-a"),
            gt,
            UiAction::FocusNext,
            "panel-a",
        );

        let g_only = parse_sequence("g").unwrap();

        // A prefix "g" must NOT be Pending in a different context (panel-b);
        // otherwise the next keystroke would be swallowed.
        assert!(matches!(
            reg.resolve("normal", Some("panel-b"), &g_only.0),
            KeyResolution::None
        ));

        // In the mode-global context (None) it is also None, since the only
        // matching binding is panel-a-specific.
        assert!(matches!(
            reg.resolve("normal", None, &g_only.0),
            KeyResolution::None
        ));

        // The same prefix MUST still be Pending in its own context.
        assert!(matches!(
            reg.resolve("normal", Some("panel-a"), &g_only.0),
            KeyResolution::Pending
        ));
    }

    #[test]
    fn empty_sequence_is_error() {
        assert!(matches!(
            KeymapRegistry::default().set(
                ClaimOwner::User,
                slot("normal", None, KeySequence(vec![])),
                UiAction::Noop,
                "noop".into(),
                None,
            ),
            Err(KeymapError::EmptySequence)
        ));
    }

    #[test]
    fn an_owners_later_word_stands_whether_it_is_a_global_unset_or_a_context_set() {
        let s = seq1("o");
        let bundled = plugin("ui", PluginRootKind::Bundled);
        let resolves = |reg: &KeymapRegistry| {
            matches!(
                reg.resolve("normal", Some("transcript"), &s.0),
                KeyResolution::Match(_)
            )
        };
        // unset first, then a binding in a context: the binding stands.
        let mut reg = KeymapRegistry::default();
        set(
            &mut reg,
            &bundled,
            "normal",
            Some("transcript"),
            s.clone(),
            UiAction::Noop,
            "d",
        );
        reg.unset(ClaimOwner::User, "normal", s.clone(), None)
            .unwrap();
        assert!(!resolves(&reg));
        set(
            &mut reg,
            &ClaimOwner::User,
            "normal",
            Some("transcript"),
            s.clone(),
            UiAction::Quit,
            "x",
        );
        assert!(resolves(&reg));
        assert!(reg.shadowed().is_empty(), "{:?}", reg.shadowed());
        // The binding first, then the unset: the unset stands.
        let mut reg = KeymapRegistry::default();
        set(
            &mut reg,
            &ClaimOwner::User,
            "normal",
            Some("transcript"),
            s.clone(),
            UiAction::Quit,
            "x",
        );
        reg.unset(ClaimOwner::User, "normal", s.clone(), None)
            .unwrap();
        assert!(!resolves(&reg));
        // And the binding again after that.
        set(
            &mut reg,
            &ClaimOwner::User,
            "normal",
            Some("transcript"),
            s.clone(),
            UiAction::Quit,
            "y",
        );
        assert!(resolves(&reg));
    }

    #[test]
    fn only_the_users_ctrl_c_turns_off_the_fallback() {
        let ctrl_c = parse_chord("ctrl-c").unwrap();
        let mut reg = KeymapRegistry::default();
        let seq = KeySequence(vec![ctrl_c.clone()]);
        let extra = plugin("extra", PluginRootKind::Session);
        set(
            &mut reg,
            &extra,
            "insert",
            None,
            seq.clone(),
            UiAction::Noop,
            "extra",
        );
        assert!(!reg.bound_by_the_user("insert", &ctrl_c));
        assert_eq!(reg.ctrl_c_held_by_plugins().len(), 1);
        set(
            &mut reg,
            &ClaimOwner::User,
            "insert",
            None,
            seq,
            UiAction::Noop,
            "mine",
        );
        assert!(reg.bound_by_the_user("insert", &ctrl_c));
        assert!(reg.ctrl_c_held_by_plugins().is_empty());
    }

    #[test]
    fn a_plugin_that_binds_ctrl_c_to_a_way_out_is_not_listed() {
        let seq = KeySequence(vec![parse_chord("ctrl-c").unwrap()]);
        let mut reg = KeymapRegistry::default();
        let extra = plugin("extra", PluginRootKind::Session);
        set(
            &mut reg,
            &extra,
            "insert",
            None,
            seq.clone(),
            UiAction::ClearOrCancel,
            "input.clear_or_cancel",
        );
        set(
            &mut reg,
            &extra,
            "normal",
            None,
            seq,
            UiAction::Quit,
            "quit",
        );
        assert!(reg.ctrl_c_held_by_plugins().is_empty());
    }
}
