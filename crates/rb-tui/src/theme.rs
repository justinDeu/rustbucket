//! Semantic theme registry. Its conversion to ratatui styles is in
//! `runtime/convert.rs`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use ratatui::style::Color;

// ---------------------------------------------------------------------------
// Style types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UiStyle {
    pub fg: Option<UiColor>,
    pub bg: Option<UiColor>,
    /// The color of the underline `underline` draws, as Neovim's `sp`.
    /// None leaves it to the terminal.
    pub sp: Option<UiColor>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub dim: bool,
    pub reverse: bool,
    pub blink: bool,
    pub strike: bool,
}

/// A color as a style names it. A `Name` is a word that resolves at draw
/// time against the active theme's palette, then Neovim's color names
/// (`color_names`). `Indexed` is the terminal's own palette (`ansi:N`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiColor {
    Name(String),
    Hex(String),
    Indexed(u8),
}

// ---------------------------------------------------------------------------
// Theme
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct UiTheme {
    pub id: String,
    /// Named colors. `bg` and `fg` paint every cell no style colors, as
    /// Neovim's `Normal` does. After `finish` every entry is a `Hex` or an
    /// `Indexed`, or a `Name` that is `reset` or `NONE`.
    pub palette: BTreeMap<String, UiColor>,
    /// The palette as written, references and all, merged with the parent's
    /// by `extends`. A child that overrides `purple` takes `accent = "purple"`
    /// along, so it inherits this and not `palette`.
    pub raw_palette: BTreeMap<String, UiColor>,
    pub styles: BTreeMap<String, UiStyle>,
    /// `links = { [name] = target }`: a style the theme does not define
    /// draws as `target` does.
    pub links: BTreeMap<String, String>,
    pub source: String,
}

impl UiTheme {
    /// The palette entry `word` names, matched without regard to case.
    pub(crate) fn palette_get(&self, word: &str) -> Option<&UiColor> {
        self.palette.get(word).or_else(|| {
            self.palette
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(word))
                .map(|(_, color)| color)
        })
    }

    /// Settle a theme the spec parser built, once `extends` has merged the
    /// parent in: resolve the palette's references to other keys and to the
    /// fixed names, require `bg` and `fg`, and check that every color word of
    /// a style resolves.
    pub fn finish(&mut self) -> Result<(), String> {
        let mut done = BTreeMap::new();
        for key in self.palette.keys() {
            let mut stack = Vec::new();
            self.resolve_key(key, &mut stack, &mut done)?;
        }
        self.raw_palette = std::mem::replace(&mut self.palette, done);
        for key in ["bg", "fg"] {
            if self.palette_get(key).is_none() {
                return Err(format!(
                    "theme '{}': palette needs `bg` and `fg` ({key} is missing)",
                    self.id
                ));
            }
        }
        for (group, style) in &self.styles {
            for (field, color) in [("fg", &style.fg), ("bg", &style.bg), ("sp", &style.sp)] {
                if let Some(UiColor::Name(word)) = color
                    && name_color(Some(self), word).is_none()
                {
                    return Err(format!(
                        "theme '{}': style '{group}' {field} uses unknown color '{word}'",
                        self.id
                    ));
                }
            }
        }
        Ok(())
    }

    fn resolve_key(
        &self,
        key: &str,
        stack: &mut Vec<String>,
        done: &mut BTreeMap<String, UiColor>,
    ) -> Result<UiColor, String> {
        if let Some(color) = done.get(key) {
            return Ok(color.clone());
        }
        if stack.iter().any(|seen| seen == key) {
            stack.push(key.to_string());
            return Err(format!(
                "theme '{}': palette {} is a cycle",
                self.id,
                stack.join(" -> ")
            ));
        }
        let color = match &self.palette[key] {
            UiColor::Name(word) if is_terminal_default(word) => UiColor::Name(word.clone()),
            UiColor::Name(word) => {
                stack.push(key.to_string());
                let color = if let Some((other, _)) = self
                    .palette
                    .iter()
                    .find(|(other, _)| other.eq_ignore_ascii_case(word))
                {
                    let other = other.clone();
                    self.resolve_key(&other, stack, done)?
                } else if let Some(rgb) = crate::color_names::lookup(word) {
                    UiColor::Hex(format!("#{rgb:06x}"))
                } else {
                    return Err(format!(
                        "theme '{}': palette {key} uses unknown color '{word}'",
                        self.id
                    ));
                };
                stack.pop();
                color
            }
            other => other.clone(),
        };
        done.insert(key.to_string(), color.clone());
        Ok(color)
    }
}

/// The color a word names: the theme's palette, then `reset` and `NONE`, the
/// terminal's own, then Neovim's table. None when nothing names it.
fn name_color(theme: Option<&UiTheme>, word: &str) -> Option<Color> {
    if let Some(color) = theme.and_then(|theme| theme.palette_get(word)) {
        return fixed_color(color);
    }
    if is_terminal_default(word) {
        return Some(Color::Reset);
    }
    crate::color_names::lookup(word).map(rgb_color)
}

/// A color that names no palette entry. A `Name` is looked up in the fixed
/// table alone, which only an unfinished theme can leave in its palette.
fn fixed_color(color: &UiColor) -> Option<Color> {
    match color {
        UiColor::Name(word) if is_terminal_default(word) => Some(Color::Reset),
        UiColor::Name(word) => crate::color_names::lookup(word).map(rgb_color),
        UiColor::Hex(hex) => Some(hex_color(hex)),
        UiColor::Indexed(index) => Some(Color::Indexed(*index)),
    }
}

/// `reset` and `NONE`: the terminal's own color.
fn is_terminal_default(word: &str) -> bool {
    word.eq_ignore_ascii_case("reset") || word.eq_ignore_ascii_case("none")
}

fn rgb_color(rgb: u32) -> Color {
    Color::Rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

/// `#rrggbb` as a color. A malformed value is the terminal's own color.
fn hex_color(hex: &str) -> Color {
    let s = hex.trim_start_matches('#');
    if s.len() == 6
        && let Ok(rgb) = u32::from_str_radix(s, 16)
    {
        return rgb_color(rgb);
    }
    Color::Reset
}

/// A color of a highlight spec: a color, or `NONE`, which clears what the
/// style under it in a stack set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HlColor {
    Clear,
    Set(UiColor),
}

/// One highlight group's spec, as `rb.ui.hl.set` reads it. Every attribute
/// is tri-state: `None` leaves the attribute as the style under this one in
/// a stack has it, a value replaces it, and `Some(false)` (or
/// [`HlColor::Clear`]) takes it off.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HlSpec {
    pub fg: Option<HlColor>,
    pub bg: Option<HlColor>,
    pub sp: Option<HlColor>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub underline: Option<bool>,
    pub undercurl: Option<bool>,
    pub strikethrough: Option<bool>,
    pub reverse: Option<bool>,
    pub dim: Option<bool>,
}

impl HlSpec {
    /// Whether no attribute is set: `rb.ui.hl.set(name, {})` clears the
    /// group's user entry.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Lay `top` over `self`: an attribute `top` names replaces what this
    /// one has, so `bold = false` and `fg = "NONE"` clear.
    fn overlay(&mut self, top: &HlSpec) {
        if top.fg.is_some() {
            self.fg.clone_from(&top.fg);
        }
        if top.bg.is_some() {
            self.bg.clone_from(&top.bg);
        }
        if top.sp.is_some() {
            self.sp.clone_from(&top.sp);
        }
        if top.bold.is_some() {
            self.bold = top.bold;
        }
        if top.italic.is_some() {
            self.italic = top.italic;
        }
        if top.underline.is_some() {
            self.underline = top.underline;
        }
        if top.undercurl.is_some() {
            self.undercurl = top.undercurl;
        }
        if top.strikethrough.is_some() {
            self.strikethrough = top.strikethrough;
        }
        if top.reverse.is_some() {
            self.reverse = top.reverse;
        }
        if top.dim.is_some() {
            self.dim = top.dim;
        }
    }

    /// The style the spec draws with: the attributes it names on, the rest
    /// off. `undercurl` draws as `underline` (a terminal cell has no curl of
    /// its own), tinted by `sp` when it names a color.
    fn to_style(&self) -> UiStyle {
        let color = |c: &Option<HlColor>| match c {
            Some(HlColor::Set(c)) => Some(c.clone()),
            _ => None,
        };
        UiStyle {
            fg: color(&self.fg),
            bg: color(&self.bg),
            sp: color(&self.sp),
            bold: self.bold == Some(true),
            italic: self.italic == Some(true),
            underline: self.underline == Some(true) || self.undercurl == Some(true),
            dim: self.dim == Some(true),
            reverse: self.reverse == Some(true),
            blink: false,
            strike: self.strikethrough == Some(true),
        }
    }

    /// A theme style as a spec: the attributes the style has, none able to
    /// clear one, so a theme style stacked under another adds up as before.
    fn from_theme_style(style: &UiStyle) -> Self {
        let flag = |on: bool| on.then_some(true);
        Self {
            fg: style.fg.clone().map(HlColor::Set),
            bg: style.bg.clone().map(HlColor::Set),
            sp: style.sp.clone().map(HlColor::Set),
            bold: flag(style.bold),
            italic: flag(style.italic),
            underline: flag(style.underline),
            undercurl: None,
            strikethrough: flag(style.strike),
            reverse: flag(style.reverse),
            dim: flag(style.dim),
        }
    }
}

/// One layer's entry for a group: the spec it draws with, or the group it
/// links to, which resolves through every layer of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HlEntry {
    Spec(HlSpec),
    Link(String),
}

/// The layers a group resolves through, highest first: the user's overrides,
/// the active theme, then the defaults plugins and the runtime declare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HlLayer {
    User,
    Theme,
    Default,
}

impl HlLayer {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Theme => "theme",
            Self::Default => "default",
        }
    }
}

/// What resolving one group name found.
#[derive(Clone, Debug)]
pub struct HlResolution {
    /// The spec of the entry that won.
    pub spec: HlSpec,
    /// The layer that entry came from, or `None` when no layer defines the
    /// name and it draws as the plain style.
    pub layer: Option<HlLayer>,
    /// The names the resolution walked, the name asked for first. A link
    /// adds its target; a name with an entry of its own is one long.
    pub chain: Vec<String>,
    /// A link chain that came back to a name it had passed: the walk stopped
    /// there and the group draws as the plain style.
    pub cycle: bool,
}

impl HlResolution {
    pub fn style(&self) -> UiStyle {
        self.spec.to_style()
    }
}

/// Most links one name follows before it resolves. A cycle stops on its own
/// (a name it passed again), so this only guards a chain that grows without
/// closing, which no layer can make.
const MAX_HOPS: usize = 32;

/// Most names the style cache holds before it starts over. Style names come
/// from render nodes, so a plugin could make up new ones every frame.
const CACHE_CAP: usize = 4096;

/// Resolved styles by name for the active theme, so a frame does not walk
/// the link chain or convert colors per span. Any change to the registry
/// empties it.
#[derive(Clone, Debug, Default)]
pub(crate) struct StyleCache {
    pub ui: HashMap<String, UiStyle>,
    pub rat: HashMap<String, ratatui::style::Style>,
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

/// What resolution has found wrong and the runtime has yet to say.
#[derive(Clone, Debug, Default)]
struct Reports {
    /// The messages of `note_problem` said so far.
    seen: BTreeSet<String>,
    pending: Vec<String>,
    /// The color words reported per theme, so a word says so once however
    /// many groups use it.
    words: HashMap<String, HashSet<String>>,
    words_count: usize,
}

/// Most distinct problems a registry remembers, a plugin being able to make
/// up new bad words forever.
const REPORT_CAP: usize = 256;

#[derive(Clone, Debug, Default)]
pub struct ThemeRegistry {
    themes: BTreeMap<String, UiTheme>,
    active: Option<String>,
    /// `rb.opt.ui.transparent`: the terminal's own background shows where
    /// the theme would paint its palette `bg`.
    transparent: bool,
    /// The user layer, `rb.ui.hl.set` without `default`: it survives every
    /// theme switch and beats the theme and default layers.
    user: BTreeMap<String, HlEntry>,
    /// The default layer, `rb.ui.hl.set` with `default = true`: how a plugin
    /// or the runtime declares its groups, under the theme and user layers.
    /// The first default of a name wins, as Neovim's `default` does.
    defaults: BTreeMap<String, HlEntry>,
    pub(crate) cache: RefCell<StyleCache>,
    /// Bumped by every change that can restyle a frame.
    generation: std::cell::Cell<u64>,
    /// The problems a resolution has met (a link cycle, a color word nothing
    /// names) and the message each was first reported with, so each is said
    /// once.
    reports: RefCell<Reports>,
}

impl ThemeRegistry {
    /// Register a new theme. Fails if the ID already exists.
    pub fn register(&mut self, theme: UiTheme) -> Result<(), String> {
        if self.themes.contains_key(&theme.id) {
            return Err(format!("theme '{}' already exists", theme.id));
        }
        self.themes.insert(theme.id.clone(), theme);
        if self.active.is_none() {
            self.active = Some(self.themes.keys().next().unwrap().clone());
        }
        self.invalidate();
        Ok(())
    }

    /// Replace an existing theme (or create if missing).
    pub fn replace(&mut self, theme: UiTheme) {
        let is_new = !self.themes.contains_key(&theme.id);
        self.themes.insert(theme.id.clone(), theme);
        if is_new && self.active.is_none() {
            self.active = Some(self.themes.keys().next().unwrap().clone());
        }
        self.invalidate();
    }

    /// Clear all themes.
    pub fn clear(&mut self) {
        self.themes.clear();
        self.active = None;
        self.invalidate();
    }

    /// Bumped by every register, replace, `rb.ui.hl.set`, theme switch and
    /// clear: a cache of styled rows keys on it (`rb.ui.theme.generation`).
    pub fn generation(&self) -> u64 {
        self.generation.get()
    }

    fn invalidate(&self) {
        self.generation.set(self.generation.get() + 1);
        let mut cache = self.cache.borrow_mut();
        cache.ui.clear();
        cache.rat.clear();
    }

    /// `rb.ui.hl.set`. A `default` entry declares the group: the first
    /// default of a name stands, and no layer above is shadowed, because
    /// resolution reads the user and theme layers first whatever the order
    /// of the sets. Without `default`, `entry` is the user's override, and
    /// `None` (an empty spec) clears it, as `:hi clear Name` does.
    pub fn hl_set(
        &mut self,
        name: &str,
        entry: Option<HlEntry>,
        default: bool,
    ) -> Result<(), String> {
        check_link_names(
            name,
            match &entry {
                Some(HlEntry::Link(target)) => Some(target.as_str()),
                _ => None,
            },
        )?;
        if default {
            if let Some(entry) = entry {
                self.defaults.entry(name.to_string()).or_insert(entry);
            }
        } else {
            match entry {
                Some(entry) => {
                    self.user.insert(name.to_string(), entry);
                }
                None => {
                    self.user.remove(name);
                }
            }
        }
        self.invalidate();
        Ok(())
    }

    /// The color words of a user's set that no fixed name and no palette of
    /// any registered theme has, as `(attribute, word)`. The user's files run
    /// before the final theme is chosen, so a word is judged against all of
    /// them. A default is never judged: it waits for the theme that draws it.
    pub fn unknown_words(&self, entry: &HlEntry) -> Vec<(&'static str, String)> {
        let HlEntry::Spec(spec) = entry else {
            return Vec::new();
        };
        [("fg", &spec.fg), ("bg", &spec.bg), ("sp", &spec.sp)]
            .into_iter()
            .filter_map(|(field, color)| match color {
                Some(HlColor::Set(UiColor::Name(word))) if !self.any_theme_names(word) => {
                    Some((field, word.clone()))
                }
                _ => None,
            })
            .collect()
    }

    /// The user-layer groups whose words `unknown_words` finds, as
    /// `(group, attribute, word)`: what a load says once the themes exist.
    pub fn unknown_user_words(&self) -> Vec<(String, &'static str, String)> {
        self.user
            .iter()
            .flat_map(|(group, entry)| {
                self.unknown_words(entry)
                    .into_iter()
                    .map(move |(field, word)| (group.clone(), field, word))
            })
            .collect()
    }

    /// The entry for `name` of the highest layer that has one: the user's,
    /// then the active theme's own style or link, then the defaults'.
    pub fn hl_entry(&self, name: &str) -> Option<(HlEntry, HlLayer)> {
        if let Some(entry) = self.user.get(name) {
            return Some((entry.clone(), HlLayer::User));
        }
        if let Some(theme) = self.active_theme() {
            if let Some(style) = theme.styles.get(name) {
                return Some((
                    HlEntry::Spec(HlSpec::from_theme_style(style)),
                    HlLayer::Theme,
                ));
            }
            if let Some(target) = theme.links.get(name) {
                return Some((HlEntry::Link(target.clone()), HlLayer::Theme));
            }
        }
        self.defaults
            .get(name)
            .map(|entry| (entry.clone(), HlLayer::Default))
    }

    /// Resolve `name` through the layers, following links: a link's target
    /// resolves through every layer of its own, so a user who restyles a
    /// group restyles everything that links to it. A cycle stops the walk,
    /// draws the plain style and is remembered for one report.
    pub fn resolve_hl(&self, name: &str) -> HlResolution {
        let mut chain = Vec::new();
        let mut layer = None;
        let mut current = name.to_string();
        loop {
            if chain.contains(&current) {
                chain.push(current);
                self.note_problem(format!("{} is a cycle", chain.join(" -> ")));
                return HlResolution {
                    spec: HlSpec::default(),
                    layer,
                    chain,
                    cycle: true,
                };
            }
            if chain.len() > MAX_HOPS {
                self.note_problem(format!(
                    "{} links more than {MAX_HOPS} deep",
                    chain.join(" -> ")
                ));
                return HlResolution {
                    spec: HlSpec::default(),
                    layer,
                    chain,
                    cycle: true,
                };
            }
            chain.push(current.clone());
            match self.hl_entry(&current) {
                Some((HlEntry::Spec(spec), at)) => {
                    layer = layer.or(Some(at));
                    return HlResolution {
                        spec,
                        layer,
                        chain,
                        cycle: false,
                    };
                }
                Some((HlEntry::Link(target), at)) => {
                    layer = layer.or(Some(at));
                    current = target;
                }
                None => {
                    return HlResolution {
                        spec: HlSpec::default(),
                        layer: None,
                        chain,
                        cycle: false,
                    };
                }
            }
        }
    }

    /// Remember `message` for the runtime to report, once per message.
    pub(crate) fn note_problem(&self, message: String) {
        let mut reports = self.reports.borrow_mut();
        if reports.seen.len() < REPORT_CAP && reports.seen.insert(message.clone()) {
            reports.pending.push(message);
        }
    }

    /// Remember that the active theme has no color `word`, once per word and
    /// theme. `what` names the first style that used it. With no theme
    /// there is no palette to lack it, so nothing is said. Allocates only
    /// for a word not yet reported.
    pub(crate) fn note_unknown_word(&self, word: &str, what: &str) {
        let Some(id) = self.active.as_deref() else {
            return;
        };
        let mut reports = self.reports.borrow_mut();
        if reports.words_count >= REPORT_CAP
            || reports
                .words
                .get(id)
                .is_some_and(|words| words.contains(word))
        {
            return;
        }
        reports.words_count += 1;
        reports
            .words
            .entry(id.to_string())
            .or_default()
            .insert(word.to_string());
        reports.pending.push(format!(
            "theme '{id}' has no color '{word}' (used by '{what}')"
        ));
    }

    /// The problems resolutions have met that no one has reported yet.
    pub fn take_reports(&self) -> Vec<String> {
        std::mem::take(&mut self.reports.borrow_mut().pending)
    }

    /// Every group name a layer defines: the user's, the active theme's own
    /// styles and links, and the defaults', sorted.
    pub fn hl_names(&self) -> Vec<String> {
        let mut names: BTreeSet<String> = self.user.keys().cloned().collect();
        names.extend(self.defaults.keys().cloned());
        if let Some(theme) = self.active_theme() {
            names.extend(theme.styles.keys().cloned());
            names.extend(theme.links.keys().cloned());
        }
        names.into_iter().collect()
    }

    /// The registered id that `id` names. Ids use `-` and the files that hold
    /// themes use `_`, so `operator_mono_dark` names `operator-mono-dark`.
    pub fn canonical_id(&self, id: &str) -> Option<String> {
        if self.themes.contains_key(id) {
            return Some(id.to_string());
        }
        [id.replace('_', "-"), id.replace('-', "_")]
            .into_iter()
            .find(|other| self.themes.contains_key(other))
    }

    /// Set the active theme by ID.
    pub fn set_active(&mut self, id: &str) -> Result<(), String> {
        let Some(id) = self.canonical_id(id) else {
            return Err(format!("theme '{}' not found", id));
        };
        self.active = Some(id);
        self.invalidate();
        Ok(())
    }

    /// Get the active theme ID.
    pub fn active_id(&self) -> Option<&str> {
        self.active.as_deref()
    }

    /// Resolve a style name through the layers. `a+b` stacks styles: `b` is
    /// laid over `a`, so `markdown.strong+markdown.link` is bold and carries
    /// the link's color, and an attribute `b` names as `false` (or a color
    /// as `NONE`) clears it again. Markdown and syntax highlighting build
    /// their spans from a few named styles this way instead of needing a
    /// theme entry for every combination.
    pub fn resolve_style(&self, name: &str) -> UiStyle {
        if let Some(hit) = self.cache.borrow().ui.get(name) {
            return hit.clone();
        }
        let style = if name.contains('+') {
            let mut stacked = HlSpec::default();
            for part in name.split('+') {
                stacked.overlay(&self.resolve_hl(part).spec);
            }
            stacked.to_style()
        } else {
            self.resolve_hl(name).style()
        };
        let mut cache = self.cache.borrow_mut();
        if cache.ui.len() >= CACHE_CAP {
            cache.ui.clear();
        }
        cache.ui.insert(name.to_string(), style.clone());
        style
    }

    fn active_theme(&self) -> Option<&UiTheme> {
        self.active.as_ref().and_then(|id| self.themes.get(id))
    }

    /// Whether `name` resolves to a style: some layer defines it and its
    /// links lead to an entry instead of a cycle. A caller with a stand-in
    /// of its own for a theme written before `name` existed draws that
    /// instead when this is false.
    pub fn defines(&self, name: &str) -> bool {
        let found = self.resolve_hl(name);
        found.layer.is_some() && !found.cycle
    }

    /// The names `name` passes through, itself first, down to the entry
    /// that has a spec, leads nowhere or closes a cycle.
    pub fn link_chain(&self, name: &str) -> Vec<String> {
        self.resolve_hl(name).chain
    }

    /// A color as the word a render node carries: `#rrggbb`, `ansi:N` or
    /// `reset`, the vocabulary `resolve_word` reads back. A name resolves
    /// through the active theme first. The statusline's powerline separators
    /// take their neighbouring segments' backgrounds as words this way.
    pub fn color_word(&self, color: &UiColor) -> String {
        match self.resolve_color(color) {
            Some(Color::Rgb(r, g, b)) => format!("#{r:02x}{g:02x}{b:02x}"),
            Some(Color::Indexed(index)) => format!("ansi:{index}"),
            _ => "reset".to_string(),
        }
    }

    /// The color a style's color means now: a name through the active
    /// theme's palette, then Neovim's table. None when nothing names it.
    pub(crate) fn resolve_color(&self, color: &UiColor) -> Option<Color> {
        match color {
            UiColor::Name(word) => name_color(self.active_theme(), word),
            other => fixed_color(other),
        }
    }

    /// The color a word means (a render node span's `fg`/`bg`): `ansi:N`,
    /// `#rrggbb` or a name. Allocates nothing.
    pub(crate) fn resolve_word(&self, word: &str) -> Option<Color> {
        if let Some(index) = word.strip_prefix("ansi:") {
            return (!index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()))
                .then(|| index.parse::<u8>().ok().map(Color::Indexed))
                .flatten();
        }
        if word.starts_with('#') {
            return Some(hex_color(word));
        }
        name_color(self.active_theme(), word)
    }

    /// Whether `word` is a fixed name or a palette key of any registered
    /// theme.
    fn any_theme_names(&self, word: &str) -> bool {
        name_color(None, word).is_some()
            || self
                .themes
                .values()
                .any(|theme| theme.palette_get(word).is_some())
    }

    /// The active theme's palette entry `key` (`bg`, `fg`, `border`, ...).
    /// None when there is no theme or the palette lacks it.
    pub fn base_color(&self, key: &str) -> Option<Color> {
        fixed_color(self.active_theme()?.palette_get(key)?)
    }

    pub fn set_transparent(&mut self, transparent: bool) {
        self.transparent = transparent;
    }

    pub fn transparent(&self) -> bool {
        self.transparent
    }

    /// Get a theme by ID.
    pub fn get(&self, id: &str) -> Option<&UiTheme> {
        self.themes.get(id)
    }

    /// Iterate theme IDs.
    pub fn theme_ids(&self) -> impl Iterator<Item = &str> {
        self.themes.keys().map(|s| s.as_str())
    }
}

/// A link's name and target: group names without `+`, not empty.
pub fn check_link_names(name: &str, target: Option<&str>) -> Result<(), String> {
    for (what, value) in std::iter::once(("name", name)).chain(target.map(|t| ("target", t))) {
        if value.is_empty()
            || value.contains('+')
            || value.len() > 128
            || value.contains(char::is_control)
        {
            return Err(format!(
                "link {what} {value:?} must be a style name (1..128 bytes, no '+')"
            ));
        }
    }
    if target == Some(name) {
        return Err(format!("{name} cannot link to itself"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn make_dark_theme() -> UiTheme {
        let mut palette = BTreeMap::new();
        palette.insert("bg".into(), UiColor::Hex("#161920".into()));
        palette.insert("fg".into(), UiColor::Hex("#dcdfe4".into()));
        palette.insert("dim".into(), UiColor::Hex("#6f7782".into()));
        palette.insert("warn".into(), UiColor::Hex("#d7ba7d".into()));
        palette.insert("error".into(), UiColor::Hex("#dc7878".into()));
        palette.insert("team".into(), UiColor::Hex("#82aaff".into()));

        let mut styles = BTreeMap::new();
        styles.insert(
            "status.dim".into(),
            UiStyle {
                fg: Some(UiColor::Name("dim".into())),
                ..Default::default()
            },
        );
        styles.insert(
            "status.warn".into(),
            UiStyle {
                fg: Some(UiColor::Name("warn".into())),
                ..Default::default()
            },
        );
        styles.insert(
            "ui.transcript.user.glyph".into(),
            UiStyle {
                fg: Some(UiColor::Hex("#78c8e6".into())),
                bold: true,
                ..Default::default()
            },
        );

        UiTheme {
            id: "dark".into(),
            palette,
            styles,
            links: BTreeMap::new(),
            source: "stdlib/ui/themes/dark.lua".into(),
            ..Default::default()
        }
    }

    #[test]
    fn theme_palette_references_resolve() {
        let mut reg = ThemeRegistry::default();
        reg.register(make_dark_theme()).unwrap();

        let style = reg.resolve_style("status.dim");
        assert_eq!(style.fg, Some(UiColor::Name("dim".into())));

        // The word resolves through the active theme's palette.
        let resolved = reg.resolve_color(style.fg.as_ref().unwrap());
        assert_eq!(resolved, Some(Color::Rgb(0x6f, 0x77, 0x82)));
    }

    #[test]
    fn the_layers_win_in_order_user_theme_default() {
        let mut reg = linked_registry();
        // A default entry stands in for a name no layer above it has.
        reg.hl_set("plugin.glyph", Some(spec(Some("#111111"))), true)
            .unwrap();
        assert_eq!(reg.resolve_style("plugin.glyph"), fg("#111111"));
        assert_eq!(reg.hl_entry("plugin.glyph").unwrap().1, HlLayer::Default);
        // The theme shadows the default without changing it.
        let mut other = make_dark_theme();
        other.id = "other".into();
        other.styles.insert("plugin.glyph".into(), fg("#222222"));
        reg.replace(other);
        reg.set_active("other").unwrap();
        assert_eq!(reg.resolve_style("plugin.glyph"), fg("#222222"));
        assert_eq!(reg.hl_entry("plugin.glyph").unwrap().1, HlLayer::Theme);
        // The user beats the theme, and survives a switch back.
        reg.hl_set("plugin.glyph", Some(spec(Some("#333333"))), false)
            .unwrap();
        assert_eq!(reg.resolve_style("plugin.glyph"), fg("#333333"));
        reg.set_active("dark").unwrap();
        assert_eq!(reg.resolve_style("plugin.glyph"), fg("#333333"));
        assert_eq!(reg.hl_entry("plugin.glyph").unwrap().1, HlLayer::User);
    }

    #[test]
    fn missing_style_falls_back_to_default() {
        let reg = ThemeRegistry::default();
        let style = reg.resolve_style("nonexistent.style");
        assert_eq!(style, UiStyle::default());
    }

    #[test]
    fn to_ratatui_converts_hex_color() {
        let mut reg = ThemeRegistry::default();
        reg.register(make_dark_theme()).unwrap();

        let rat_style = reg.to_ratatui_style("ui.transcript.user.glyph");
        assert!(rat_style.fg.is_some());
        let add_mods = rat_style.add_modifier;
        assert!(add_mods.contains(ratatui::style::Modifier::BOLD));
    }

    #[test]
    fn register_duplicate_fails() {
        let mut reg = ThemeRegistry::default();
        reg.register(make_dark_theme()).unwrap();
        let err = reg.register(make_dark_theme()).unwrap_err();
        assert!(err.contains("already exists"));
    }

    #[test]
    fn replace_creates_or_replaces() {
        let mut reg = ThemeRegistry::default();
        let mut theme = make_dark_theme();
        reg.replace(theme.clone());
        assert_eq!(reg.theme_ids().count(), 1);

        theme.styles.insert(
            "extra".into(),
            UiStyle {
                bold: true,
                ..Default::default()
            },
        );
        reg.replace(theme);
        assert_eq!(reg.theme_ids().count(), 1);
        assert!(reg.get("dark").unwrap().styles.contains_key("extra"));
    }

    #[test]
    fn set_active_unknown_fails() {
        let mut reg = ThemeRegistry::default();
        assert!(reg.set_active("nonexistent").is_err());
    }

    #[test]
    fn first_registered_theme_becomes_active() {
        let mut reg = ThemeRegistry::default();
        reg.register(make_dark_theme()).unwrap();
        assert_eq!(reg.active_id(), Some("dark"));
    }

    fn style_with(fg: Option<&str>, bg: Option<&str>, bold: bool) -> UiStyle {
        UiStyle {
            fg: fg.map(|c| UiColor::Hex(c.into())),
            bg: bg.map(|c| UiColor::Hex(c.into())),
            bold,
            ..Default::default()
        }
    }

    fn stacking_registry() -> ThemeRegistry {
        let mut styles = BTreeMap::new();
        styles.insert(
            "code".to_string(),
            style_with(Some("#111111"), Some("#222222"), false),
        );
        styles.insert(
            "keyword".to_string(),
            style_with(Some("#aa0000"), None, false),
        );
        styles.insert("strong".to_string(), style_with(None, None, true));
        styles.insert(
            "struck".to_string(),
            UiStyle {
                strike: true,
                ..Default::default()
            },
        );
        let mut reg = ThemeRegistry::default();
        reg.register(UiTheme {
            id: "t".into(),
            palette: BTreeMap::new(),
            styles,
            links: BTreeMap::new(),
            source: "test".into(),
            ..Default::default()
        })
        .unwrap();
        reg
    }

    #[test]
    fn stacked_names_lay_later_styles_over_earlier_ones() {
        let reg = stacking_registry();
        let style = reg.resolve_style("code+keyword+strong");
        assert_eq!(
            style.fg,
            Some(UiColor::Hex("#aa0000".into())),
            "later fg wins"
        );
        assert_eq!(
            style.bg,
            Some(UiColor::Hex("#222222".into())),
            "bg survives a style with none"
        );
        assert!(style.bold);
    }

    #[test]
    fn stacking_order_decides_color_conflicts() {
        let reg = stacking_registry();
        let style = reg.resolve_style("keyword+code");
        assert_eq!(style.fg, Some(UiColor::Hex("#111111".into())));
    }

    #[test]
    fn unknown_parts_of_a_stack_are_ignored() {
        let reg = stacking_registry();
        assert_eq!(
            reg.resolve_style("nope+keyword"),
            reg.resolve_style("keyword")
        );
        assert_eq!(reg.resolve_style("nope"), UiStyle::default());
    }

    #[test]
    fn strike_reaches_the_painter_as_crossed_out() {
        let reg = stacking_registry();
        let style = reg.to_ratatui_style("code+struck");
        assert!(
            style
                .add_modifier
                .contains(ratatui::style::Modifier::CROSSED_OUT)
        );
        assert_eq!(style.fg, Some(ratatui::style::Color::Rgb(0x11, 0x11, 0x11)));
    }

    fn fg(hex: &str) -> UiStyle {
        style_with(Some(hex), None, false)
    }

    fn link(target: &str) -> HlEntry {
        HlEntry::Link(target.into())
    }

    fn spec(fg: Option<&str>) -> HlEntry {
        HlEntry::Spec(HlSpec {
            fg: fg.map(|c| HlColor::Set(UiColor::Hex(c.into()))),
            ..Default::default()
        })
    }

    fn linked_registry() -> ThemeRegistry {
        let mut theme = make_dark_theme();
        theme.styles.insert("base.a".into(), fg("#aaaaaa"));
        theme.styles.insert("base.b".into(), fg("#bbbbbb"));
        theme.links.insert("ui.own".into(), "base.a".into());
        let mut reg = ThemeRegistry::default();
        reg.register(theme).unwrap();
        reg
    }

    #[test]
    fn the_first_default_of_a_name_stands_and_never_shadows() {
        let mut reg = linked_registry();
        reg.hl_set("mine.glyph", Some(spec(Some("#111111"))), true)
            .unwrap();
        reg.hl_set("mine.glyph", Some(spec(Some("#222222"))), true)
            .unwrap();
        assert_eq!(reg.resolve_style("mine.glyph"), fg("#111111"));
        // The layers above a default shadow it whatever the order of sets.
        reg.hl_set("mine.glyph", Some(spec(Some("#333333"))), false)
            .unwrap();
        reg.hl_set("mine.glyph", Some(spec(Some("#444444"))), true)
            .unwrap();
        assert_eq!(reg.resolve_style("mine.glyph"), fg("#333333"));
        // Clearing the user entry brings the first default back.
        reg.hl_set("mine.glyph", None, false).unwrap();
        assert_eq!(reg.resolve_style("mine.glyph"), fg("#111111"));
    }

    #[test]
    fn a_link_resolves_through_its_targets_layers() {
        let mut reg = linked_registry();
        // The theme's own link reaches the theme's style.
        assert_eq!(reg.resolve_style("ui.own"), fg("#aaaaaa"));
        // A default link reaches a style the theme does not name.
        reg.hl_set("ui.new", Some(link("base.b")), true).unwrap();
        assert_eq!(reg.resolve_style("ui.new"), fg("#bbbbbb"));
        // The theme's link beats the default link of the same name.
        reg.hl_set("ui.own", Some(link("base.b")), true).unwrap();
        assert_eq!(reg.resolve_style("ui.own"), fg("#aaaaaa"));
        // Links chain, and a user link chains through a default one.
        reg.hl_set("ui.chain", Some(link("ui.new")), false).unwrap();
        assert_eq!(reg.resolve_style("ui.chain"), fg("#bbbbbb"));
        assert_eq!(reg.link_chain("ui.chain"), ["ui.chain", "ui.new", "base.b"]);
        // A user override of the target restyles everything that links to it.
        reg.hl_set("base.b", Some(spec(Some("#cccccc"))), false)
            .unwrap();
        assert_eq!(reg.resolve_style("ui.chain"), fg("#cccccc"));
        // Clearing the user entry of a link falls to the layers below.
        reg.hl_set("ui.chain", None, false).unwrap();
        assert_eq!(reg.resolve_style("ui.chain"), UiStyle::default());
    }

    #[test]
    fn defines_says_whether_a_name_reaches_a_style() {
        let mut reg = linked_registry();
        assert!(reg.defines("ui.own"), "the theme's link reaches base.a");
        assert!(reg.defines("base.b"), "the theme names it");
        assert!(!reg.defines("ui.border"), "no layer names it");
        assert!(!reg.defines("nothing"));
        reg.hl_set("ui.border", Some(link("base.b")), true).unwrap();
        assert!(reg.defines("ui.border"), "the default layer reaches it");
    }

    #[test]
    fn a_cycle_stops_at_the_plain_style_and_is_reported_once() {
        let mut reg = linked_registry();
        reg.hl_set("ui.x", Some(link("ui.y")), false).unwrap();
        reg.hl_set("ui.y", Some(link("ui.x")), false).unwrap();
        assert_eq!(reg.resolve_style("ui.x"), UiStyle::default());
        assert!(reg.resolve_hl("ui.x").cycle);
        let reports = reg.take_reports();
        assert_eq!(reports.len(), 1, "{reports:?}");
        assert!(
            reports[0].starts_with("ui.x -> ui.y -> ui.x"),
            "{}",
            reports[0]
        );
        // Said once: resolving again adds no report.
        reg.resolve_style("ui.x");
        assert!(reg.take_reports().is_empty());
        // A cyclic group counts as undefined, so a stand-in can take over.
        assert!(!reg.defines("ui.x"));
        // A theme's link closes a cycle with the user's the same way.
        let mut other = make_dark_theme();
        other.id = "loop".into();
        other.links.insert("ui.p".into(), "ui.q".into());
        reg.replace(other);
        reg.hl_set("ui.q", Some(link("ui.p")), false).unwrap();
        assert_eq!(reg.resolve_style("ui.p"), UiStyle::default());
        assert!(!reg.defines("ui.p"));
        // A self-link and a stacked name are refused at set time.
        assert!(reg.hl_set("ui.self", Some(link("ui.self")), false).is_err());
        assert!(reg.hl_set("a+b", Some(link("base.a")), false).is_err());
    }

    #[test]
    fn a_false_flag_and_a_none_color_clear_what_lies_under() {
        let mut reg = stacking_registry();
        reg.hl_set(
            "off.bold",
            Some(HlEntry::Spec(HlSpec {
                bold: Some(false),
                ..Default::default()
            })),
            false,
        )
        .unwrap();
        reg.hl_set(
            "off.fg",
            Some(HlEntry::Spec(HlSpec {
                fg: Some(HlColor::Clear),
                ..Default::default()
            })),
            false,
        )
        .unwrap();
        // `strong` is bold and `code` has a fg; laying the clearing specs
        // over them takes the attributes off.
        assert!(!reg.resolve_style("strong+off.bold").bold);
        assert_eq!(reg.resolve_style("code+off.fg").fg, None);
        // The parts alone keep what they name.
        assert!(reg.resolve_style("strong").bold);
        assert_eq!(
            reg.resolve_style("code").fg,
            Some(UiColor::Hex("#111111".into()))
        );
        assert_eq!(reg.resolve_style("off.bold"), UiStyle::default());
    }

    #[test]
    fn undercurl_draws_as_an_underline_tinted_by_sp() {
        let mut reg = ThemeRegistry::default();
        reg.hl_set(
            "diag",
            Some(HlEntry::Spec(HlSpec {
                undercurl: Some(true),
                sp: Some(HlColor::Set(UiColor::Hex("#ff0000".into()))),
                ..Default::default()
            })),
            false,
        )
        .unwrap();
        let style = reg.resolve_style("diag");
        assert!(style.underline, "a terminal cell has no curl of its own");
        assert_eq!(style.sp, Some(UiColor::Hex("#ff0000".into())));
    }

    #[test]
    fn hl_names_lists_every_layer_sorted() {
        let mut reg = linked_registry();
        reg.hl_set("zz.user", Some(spec(Some("#111111"))), false)
            .unwrap();
        reg.hl_set("aa.default", Some(link("base.a")), true)
            .unwrap();
        assert_eq!(
            reg.hl_names(),
            [
                "aa.default",
                "base.a",
                "base.b",
                "status.dim",
                "status.warn",
                "ui.own",
                "ui.transcript.user.glyph",
                "zz.user"
            ]
        );
    }

    #[test]
    fn the_style_cache_empties_when_the_registry_changes() {
        let mut reg = linked_registry();
        let before = reg.to_ratatui_style("ui.own");
        assert_eq!(reg.cache.borrow().rat.len(), 1);
        assert_eq!(reg.to_ratatui_style("ui.own"), before);
        reg.hl_set("ui.own2", Some(link("base.b")), false).unwrap();
        assert!(reg.cache.borrow().rat.is_empty());
        reg.to_ratatui_style("ui.own");
        let mut theme = make_dark_theme();
        theme.id = "second".into();
        theme.styles.insert("ui.own".into(), fg("#123123"));
        reg.replace(theme);
        reg.set_active("second").unwrap();
        assert_eq!(
            reg.to_ratatui_style("ui.own").fg,
            Some(ratatui::style::Color::Rgb(0x12, 0x31, 0x23))
        );
    }
}

#[cfg(test)]
mod color_tests {
    use super::*;

    fn name(word: &str) -> UiColor {
        UiColor::Name(word.into())
    }

    fn theme(id: &str, palette: &[(&str, UiColor)]) -> UiTheme {
        UiTheme {
            id: id.into(),
            palette: palette
                .iter()
                .map(|(key, color)| (key.to_string(), color.clone()))
                .collect(),
            ..Default::default()
        }
    }

    fn base_palette() -> Vec<(&'static str, UiColor)> {
        vec![
            ("bg", UiColor::Hex("#000000".into())),
            ("fg", UiColor::Hex("#ffffff".into())),
        ]
    }

    fn active(mut theme: UiTheme) -> ThemeRegistry {
        theme.finish().unwrap();
        let mut reg = ThemeRegistry::default();
        reg.register(theme).unwrap();
        reg
    }

    #[test]
    fn the_palette_beats_the_fixed_table_and_the_table_is_the_fallback() {
        let mut palette = base_palette();
        palette.push(("orange", UiColor::Hex("#112233".into())));
        let reg = active(theme("t", &palette));
        assert_eq!(
            reg.resolve_color(&name("orange")),
            Some(Color::Rgb(0x11, 0x22, 0x33))
        );
        assert_eq!(
            reg.resolve_color(&name("ORANGE")),
            Some(Color::Rgb(0x11, 0x22, 0x33)),
            "palette keys match without regard to case"
        );
        assert_eq!(
            reg.resolve_color(&name("red")),
            Some(Color::Rgb(0xff, 0, 0)),
            "a word is no terminal color"
        );
        let reg = active(theme("t", &base_palette()));
        assert_eq!(
            reg.resolve_color(&name("orange")),
            Some(Color::Rgb(0xff, 0xa5, 0x00))
        );
        assert_eq!(
            reg.resolve_color(&name("OrangeRed")),
            crate::color_names::lookup("orangered").map(rgb_color)
        );
        assert_eq!(reg.resolve_color(&name("no-such-color")), None);
    }

    #[test]
    fn ansi_colors_stay_the_terminals_own() {
        let reg = active(theme("t", &base_palette()));
        assert_eq!(
            reg.resolve_color(&UiColor::Indexed(9)),
            Some(Color::Indexed(9))
        );
        assert_eq!(reg.resolve_word("ansi:9"), Some(Color::Indexed(9)));
        assert_eq!(reg.resolve_word("ansi:256"), None);
        assert_eq!(reg.resolve_word("#ff0000"), Some(Color::Rgb(255, 0, 0)));
        assert_eq!(reg.resolve_word("reset"), Some(Color::Reset));
    }

    #[test]
    fn a_palette_entry_names_another_key_or_a_fixed_color() {
        let mut palette = base_palette();
        palette.push(("accent", name("purple")));
        palette.push(("link", name("Accent")));
        palette.push(("deep", name("link")));
        let reg = active(theme("t", &palette));
        let purple = crate::color_names::lookup("purple").map(rgb_color);
        for word in ["accent", "link", "deep"] {
            assert_eq!(reg.resolve_color(&name(word)), purple, "{word}");
        }
        assert!(matches!(
            reg.get("t").unwrap().palette["deep"],
            UiColor::Hex(_)
        ));
    }

    #[test]
    fn a_palette_cycle_or_unknown_name_is_an_error_naming_theme_and_key() {
        let mut palette = base_palette();
        palette.push(("a", name("b")));
        palette.push(("b", name("a")));
        let error = theme("loop", &palette).finish().unwrap_err();
        assert!(error.contains("loop") && error.contains("cycle"), "{error}");

        let mut palette = base_palette();
        palette.push(("accent", name("nosuchcolor")));
        let error = theme("odd", &palette).finish().unwrap_err();
        assert!(
            error.contains("odd") && error.contains("accent") && error.contains("nosuchcolor"),
            "{error}"
        );
    }

    #[test]
    fn a_theme_needs_bg_and_fg_and_every_style_word_must_resolve() {
        let error = theme("bare", &[("bg", UiColor::Hex("#000000".into()))])
            .finish()
            .unwrap_err();
        assert!(error.contains("bare") && error.contains("fg"), "{error}");

        let mut bad = theme("t", &base_palette());
        bad.styles.insert(
            "ui.x".into(),
            UiStyle {
                bg: Some(name("nothing")),
                ..Default::default()
            },
        );
        let error = bad.finish().unwrap_err();
        assert!(
            error.contains("'t'") && error.contains("ui.x") && error.contains("nothing"),
            "{error}"
        );
    }

    #[test]
    fn a_users_word_is_unknown_only_when_no_theme_and_no_table_has_it() {
        let mut reg = active(theme("t", &base_palette()));
        let mut other = theme("other", &base_palette());
        other
            .palette
            .insert("accent".into(), UiColor::Hex("#abcdef".into()));
        reg.register(other).unwrap();
        let word = |w: &str| {
            HlEntry::Spec(HlSpec {
                fg: Some(HlColor::Set(name(w))),
                ..Default::default()
            })
        };
        assert_eq!(
            reg.unknown_words(&word("nothing")),
            vec![("fg", "nothing".to_string())]
        );
        for known in ["fg", "tomato", "accent"] {
            assert!(reg.unknown_words(&word(known)).is_empty(), "{known}");
        }
        reg.hl_set("ui.x", Some(word("nothing")), false).unwrap();
        assert_eq!(
            reg.unknown_user_words(),
            vec![("ui.x".to_string(), "fg", "nothing".to_string())]
        );
    }

    #[test]
    fn a_word_that_stops_resolving_draws_reset_and_is_reported_once() {
        let mut dark = theme("dark", &base_palette());
        dark.palette
            .insert("accent".into(), UiColor::Hex("#123456".into()));
        dark.styles.insert(
            "ui.x".into(),
            UiStyle {
                fg: Some(name("accent")),
                ..Default::default()
            },
        );
        let mut reg = active(dark);
        assert_eq!(
            reg.to_ratatui_style("ui.x").fg,
            Some(Color::Rgb(0x12, 0x34, 0x56))
        );
        assert!(reg.take_reports().is_empty());
        // Another theme with the style but no `accent`: the word is lost.
        let mut light = theme("light", &base_palette());
        light.styles = reg.get("dark").unwrap().styles.clone();
        reg.replace(light);
        reg.set_active("light").unwrap();
        for _ in 0..3 {
            assert_eq!(reg.to_ratatui_style("ui.x").fg, Some(Color::Reset));
            reg.set_active("light").unwrap();
        }
        let reports = reg.take_reports();
        assert_eq!(reports.len(), 1, "{reports:?}");
        assert!(reports[0].contains("accent") && reports[0].contains("ui.x"));
        assert_eq!(reg.word_color("alsomissing"), Color::Reset);
        assert_eq!(reg.take_reports().len(), 1);
    }

    #[test]
    fn an_unknown_word_is_said_once_per_word_and_theme_and_never_without_a_theme() {
        // No theme active: palette words are unset and nothing is reported.
        let none = ThemeRegistry::default();
        none.note_unknown_word("accent", "ui.a");
        assert!(none.take_reports().is_empty());

        // Three default groups use two words the theme lacks.
        let mut reg = active(theme("dark", &base_palette()));
        for group in ["ui.a", "ui.b", "ui.c"] {
            let spec = HlSpec {
                fg: Some(HlColor::Set(name("accent"))),
                bg: Some(HlColor::Set(name("tint"))),
                ..Default::default()
            };
            reg.hl_set(group, Some(HlEntry::Spec(spec)), true).unwrap();
        }
        for group in ["ui.a", "ui.b", "ui.c"] {
            reg.to_ratatui_style(group);
        }
        let reports = reg.take_reports();
        assert_eq!(reports.len(), 2, "{reports:?}");
        assert!(reports.iter().all(|r| r.contains("'dark'")));
    }

    #[test]
    fn a_palette_entry_may_be_the_terminals_own_color() {
        let reg = active(theme(
            "t",
            &[
                ("bg", name("reset")),
                ("fg", UiColor::Hex("#ffffff".into())),
            ],
        ));
        assert_eq!(reg.base_color("bg"), Some(Color::Reset));
    }

    #[test]
    fn the_ground_is_the_palettes_bg_and_fg() {
        let reg = active(theme("t", &base_palette()));
        assert_eq!(reg.base_color("bg"), Some(Color::Rgb(0, 0, 0)));
        assert_eq!(reg.base_color("fg"), Some(Color::Rgb(255, 255, 255)));
        assert_eq!(reg.base_color("border"), None);
    }
}
