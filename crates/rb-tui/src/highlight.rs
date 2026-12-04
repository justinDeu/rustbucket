//! Syntax highlighting for fenced code and diff cards.
//!
//! Parsing is `syntect` with the `two-face` syntax pack. Colors are not
//! decided here: scopes from the grammar are folded into a small set of
//! theme groups (`keyword`, `string`, ...) and the UI Lua picks a style for
//! each, so a theme restyles code by defining `syntax.<group>`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::OnceLock;
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet};

/// Lines past this count are shown unhighlighted, and so are lines longer than
/// `MAX_LINE_BYTES`. Both keep one huge block from stalling a frame.
const MAX_LINES: usize = 1500;
const MAX_LINE_BYTES: usize = 4000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub text: String,
    pub group: Option<&'static str>,
}

fn syntaxes() -> &'static SyntaxSet {
    static SET: OnceLock<SyntaxSet> = OnceLock::new();
    SET.get_or_init(two_face::syntax::extra_newlines)
}

/// Load the grammar set on a background thread, so the first code block in a
/// session does not pay for deserializing it inside a frame.
pub fn preload() {
    std::thread::Builder::new()
        .name("rb-highlight-preload".into())
        .spawn(|| {
            let ss = syntaxes();
            // Compiling a grammar's regexes is lazy. Touch the common ones.
            for lang in ["rust", "python", "bash", "json", "javascript"] {
                if let Some(syntax) = resolve(lang) {
                    let mut state = ParseState::new(syntax);
                    let _ = state.parse_line("x\n", ss);
                }
            }
        })
        .ok();
}

/// Names models and people put after a fence that the grammar pack does not
/// know under that name.
fn alias(lang: &str) -> &str {
    match lang {
        "shell" | "zsh" | "console" | "shell-session" | "terminal" => "bash",
        "jsonc" | "json5" | "jsonl" => "json",
        "golang" => "go",
        "c++" | "hpp" | "cc" => "cpp",
        "c#" | "csharp" => "cs",
        "objc" | "objective-c" => "m",
        "yml" => "yaml",
        "patch" => "diff",
        "node" | "mjs" | "cjs" => "js",
        "py3" | "python3" => "python",
        "rs" => "rust",
        "kt" => "kotlin",
        "tex" => "latex",
        "text" | "txt" | "plain" | "plaintext" | "none" | "output" | "log" | "text/plain" => "",
        other => other,
    }
}

fn resolve(lang: &str) -> Option<&'static SyntaxReference> {
    let lower = lang.to_lowercase();
    let token = alias(&lower);
    if token.is_empty() {
        return None;
    }
    let ss = syntaxes();
    let syntax = ss.find_syntax_by_token(token)?;
    // The pack ships a "Plain Text" syntax that matches `txt`; it is not code.
    (syntax.name != "Plain Text").then_some(syntax)
}

/// The grammar's name for a fence language, or `None` when the language is
/// unknown or plain text. Callers use it to decide whether a block is code.
pub fn canonical(lang: &str) -> Option<String> {
    resolve(lang).map(|s| s.name.clone())
}

/// A language for a file path, by extension or well-known file name.
pub fn language_for_path(path: &str) -> Option<String> {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let ss = syntaxes();
    let by_name = ss.find_syntax_by_extension(name);
    let ext = name.rsplit_once('.').map(|(_, e)| e);
    let syntax = by_name.or_else(|| ext.and_then(|e| ss.find_syntax_by_extension(e)))?;
    (syntax.name != "Plain Text").then(|| syntax.name.clone())
}

// ---------------------------------------------------------------------------
// Scope to group
// ---------------------------------------------------------------------------

/// Scope prefix to group. A scope matches a rule when the rule is the whole
/// scope or a dotted prefix of it. The longest matching rule wins.
const RULES: &[(&str, &str)] = &[
    ("comment", "comment"),
    ("punctuation.definition.comment", "comment"),
    ("string", "string"),
    ("string.regexp", "string.special"),
    ("constant.character.escape", "string.escape"),
    ("punctuation.definition.string", "string"),
    ("punctuation.definition.char", "string"),
    ("constant.numeric", "number"),
    ("constant.language", "constant"),
    ("constant.other", "constant"),
    ("constant.character", "constant"),
    ("constant", "constant"),
    ("variable.language", "constant"),
    ("keyword.operator", "operator"),
    ("keyword", "keyword"),
    ("storage.type.annotation", "attribute"),
    ("storage", "keyword"),
    ("entity.name.function.macro", "macro"),
    ("support.macro", "macro"),
    ("entity.name.function", "function"),
    ("support.function", "function"),
    ("variable.function", "function"),
    ("meta.function-call", "function"),
    ("entity.name.type", "type"),
    ("entity.name.class", "type"),
    ("entity.name.struct", "type"),
    ("entity.name.enum", "type"),
    ("entity.name.trait", "type"),
    ("entity.name.interface", "type"),
    ("entity.name.namespace", "type"),
    ("entity.name.module", "type"),
    ("entity.other.inherited-class", "type"),
    ("support.type.property-name", "property"),
    ("support.type", "type"),
    ("support.class", "type"),
    ("support.constant", "constant"),
    ("entity.name.tag", "tag"),
    ("entity.other.attribute-name", "attribute"),
    ("meta.annotation", "attribute"),
    ("meta.attribute", "attribute"),
    ("variable.other.member", "property"),
    ("variable.other.property", "property"),
    ("variable.other.readwrite.member", "property"),
    ("meta.mapping.key", "property"),
    // Shell: a flag, the arguments of a command, and `$VAR`. Without these
    // every word after a command is "function" and every flag is "variable".
    ("variable.parameter.option", "option"),
    ("punctuation.definition.parameter", "option"),
    ("meta.function-call.arguments", "argument"),
    ("variable.other.readwrite.shell", "envvar"),
    ("variable.other.readwrite.assignment.shell", "envvar"),
    ("variable.other.special.shell", "envvar"),
    ("punctuation.definition.variable.shell", "envvar"),
    ("variable.parameter", "variable"),
    ("variable", "variable"),
    ("punctuation.definition.inserted", "diff.ins"),
    ("punctuation.definition.deleted", "diff.del"),
    ("punctuation.definition.range", "diff.hunk"),
    ("punctuation", "punctuation"),
    ("markup.inserted", "diff.ins"),
    ("markup.deleted", "diff.del"),
    ("meta.diff.range", "diff.hunk"),
    ("meta.diff.header", "diff.header"),
    ("meta.diff.index", "diff.header"),
    ("markup.heading", "markup.heading"),
    ("markup.bold", "markup.bold"),
    ("markup.italic", "markup.italic"),
    ("markup.raw", "string"),
    ("markup.underline.link", "markup.link"),
    ("markup.list", "punctuation"),
    ("invalid", "invalid"),
];

fn rule_matches(rule: &str, scope: &str) -> bool {
    scope == rule
        || (scope.len() > rule.len()
            && scope.starts_with(rule)
            && scope.as_bytes()[rule.len()] == b'.')
}

fn group_of_scope(scope: Scope) -> Option<&'static str> {
    thread_local! {
        static CACHE: RefCell<HashMap<Scope, Option<&'static str>>> = RefCell::new(HashMap::new());
    }
    CACHE.with(|cache| {
        if let Some(hit) = cache.borrow().get(&scope) {
            return *hit;
        }
        let text = scope.build_string();
        let group = RULES
            .iter()
            .filter(|(rule, _)| rule_matches(rule, &text))
            .max_by_key(|(rule, _)| rule.len())
            .map(|(_, group)| *group);
        cache.borrow_mut().insert(scope, group);
        group
    })
}

/// The group of the innermost scope on `stack` that has one.
fn group_of_stack(stack: &ScopeStack) -> Option<&'static str> {
    stack
        .as_slice()
        .iter()
        .rev()
        .find_map(|scope| group_of_scope(*scope))
}

// ---------------------------------------------------------------------------
// Highlighting
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct LineState {
    parse: ParseState,
    stack: ScopeStack,
}

impl LineState {
    fn new(syntax: &SyntaxReference) -> Self {
        Self {
            parse: ParseState::new(syntax),
            stack: ScopeStack::new(),
        }
    }

    /// Tokens for one line without its newline, advancing the state.
    fn line(&mut self, text: &str) -> Vec<Token> {
        if text.len() > MAX_LINE_BYTES {
            return vec![Token {
                text: text.to_string(),
                group: None,
            }];
        }
        let mut with_newline = String::with_capacity(text.len() + 1);
        with_newline.push_str(text);
        with_newline.push('\n');
        let Ok(ops) = self.parse.parse_line(&with_newline, syntaxes()) else {
            // The regex engine gave up on this line. Show it plain and keep
            // going from a clean scope stack.
            self.stack = ScopeStack::new();
            return vec![Token {
                text: text.to_string(),
                group: None,
            }];
        };
        let mut tokens: Vec<Token> = Vec::new();
        let mut at = 0usize;
        let push = |tokens: &mut Vec<Token>, from: usize, to: usize, group| {
            let to = to.min(text.len());
            if from >= to {
                return;
            }
            let piece = &text[from..to];
            match tokens.last_mut() {
                Some(last) if last.group == group => last.text.push_str(piece),
                _ => tokens.push(Token {
                    text: piece.to_string(),
                    group,
                }),
            }
        };
        for (pos, op) in ops {
            push(&mut tokens, at, pos, group_of_stack(&self.stack));
            at = pos.max(at);
            let _ = self.stack.apply(&op);
        }
        push(&mut tokens, at, text.len(), group_of_stack(&self.stack));
        if tokens.is_empty() {
            tokens.push(Token {
                text: String::new(),
                group: None,
            });
        }
        tokens
    }
}

fn plain(text: &str, from: usize) -> Vec<Vec<Token>> {
    text.split('\n')
        .skip(from)
        .map(|line| {
            vec![Token {
                text: line.to_string(),
                group: None,
            }]
        })
        .collect()
}

/// Continuation of the last block highlighted, so a code block that grows a
/// line at a time costs one line per update and not the whole block.
struct Resume {
    syntax: String,
    /// The complete lines highlighted so far, joined with `\n`, no trailing
    /// newline.
    prefix: String,
    lines: Vec<Vec<Token>>,
    state: LineState,
}

thread_local! {
    static RESUME: RefCell<Option<Resume>> = const { RefCell::new(None) };
}

/// Highlight `code` as language `lang`. One token list per line. `None` when
/// the language is unknown or plain text.
///
/// Every line but the last is treated as complete. The grammar state after
/// those lines is remembered, and the next call resumes from it when its text
/// starts with the same lines.
pub fn highlight(lang: &str, code: &str) -> Option<Vec<Vec<Token>>> {
    highlight_from(lang, code, 0)
}

/// Like `highlight`, but returns only the lines from the zero-based line
/// `from` on. A code block that grows a line at a time keeps the rows of the
/// lines it has already seen and asks for the new ones, so an update costs
/// the new lines and not the whole block.
pub fn highlight_from(lang: &str, code: &str, from: usize) -> Option<Vec<Vec<Token>>> {
    let syntax = resolve(lang)?;
    let lines: Vec<&str> = code.split('\n').collect();
    if lines.len() > MAX_LINES {
        return Some(plain(code, from));
    }
    let complete = lines.len() - 1;

    let resumed = RESUME.with(|r| {
        let mut slot = r.borrow_mut();
        let usable = slot.as_ref().is_some_and(|c| {
            c.syntax == syntax.name
                && !c.lines.is_empty()
                && c.lines.len() <= complete
                && code.starts_with(&c.prefix)
                && code[c.prefix.len()..].starts_with('\n')
        });
        if usable { slot.take() } else { None }
    });

    let mut kept = resumed.unwrap_or_else(|| Resume {
        syntax: syntax.name.clone(),
        prefix: String::new(),
        lines: Vec::new(),
        state: LineState::new(syntax),
    });
    let before = kept.lines.len();
    for line in &lines[before..complete] {
        let tokens = kept.state.line(line);
        kept.lines.push(tokens);
    }
    if kept.lines.len() != before || kept.prefix.is_empty() {
        let prefix_len = lines[..complete]
            .iter()
            .map(|l| l.len() + 1)
            .sum::<usize>()
            .saturating_sub(1);
        kept.prefix = code[..prefix_len].to_string();
    }

    // The tail line may still change, so it is highlighted from a copy of the
    // state and never remembered.
    let tail = kept.state.clone().line(lines[complete]);
    let mut out = kept.lines[from.min(kept.lines.len())..].to_vec();
    out.push(tail);
    RESUME.with(|r| *r.borrow_mut() = Some(kept));
    Some(out)
}

/// Highlight separate lines as one stream, with no resume cache. Diff cards
/// use this for the old and the new side of a hunk.
pub fn highlight_lines(lang: &str, lines: &[&str]) -> Option<Vec<Vec<Token>>> {
    let syntax = resolve(lang)?;
    if lines.len() > MAX_LINES {
        return None;
    }
    let mut state = LineState::new(syntax);
    Some(lines.iter().map(|line| state.line(line)).collect())
}

#[cfg(test)]
mod tests;
