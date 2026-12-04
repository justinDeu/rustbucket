//! Property tests for `edit_file`: a call applies every edit or none, and the
//! reverse edits give the original file back.

use crate::edit_file::EditFileTool;
use crate::{Tool, ToolContext};
use proptest::prelude::*;
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Clone, Debug)]
struct Step {
    old: String,
    new: String,
    all: bool,
}

impl Step {
    fn json(&self) -> Value {
        json!({ "old_string": self.old, "new_string": self.new, "replace_all": self.all })
    }

    fn reversed(&self) -> Step {
        Step {
            old: self.new.clone(),
            new: self.old.clone(),
            all: self.all,
        }
    }
}

/// A scratch directory with one file in it, and a runtime to drive the tool.
struct Fixture {
    _dir: tempfile::TempDir,
    cwd: PathBuf,
    rt: tokio::runtime::Runtime,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let cwd = std::fs::canonicalize(dir.path()).expect("canonical temp dir");
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        Self { _dir: dir, cwd, rt }
    }

    fn write(&self, text: &str) {
        std::fs::write(self.cwd.join("f.txt"), text).expect("seed");
    }

    fn read(&self) -> String {
        std::fs::read_to_string(self.cwd.join("f.txt")).expect("read")
    }

    /// One `edit_file` call with all of `steps` as its `edits`. True when the
    /// call succeeded.
    fn edit(&self, steps: &[Step]) -> bool {
        let args = json!({
            "path": "f.txt",
            "edits": steps.iter().map(Step::json).collect::<Vec<_>>(),
        });
        let ctx = ToolContext::new(&self.cwd);
        !self
            .rt
            .block_on(EditFileTool::new().run(args, &ctx))
            .is_error
    }
}

/// How often `needle` occurs in `text`, overlapping occurrences included.
/// `old_string` must occur exactly once, and "aa" occurs twice in "aaa".
fn occurrences(text: &str, needle: &str) -> usize {
    text.char_indices()
        .filter(|(at, _)| text[*at..].starts_with(needle))
        .count()
}

/// What the documented rules make of `steps`: each edit applies to the result
/// of the one before, and one that cannot apply fails the whole call.
fn model(original: &str, steps: &[Step]) -> Option<String> {
    let mut text = original.to_string();
    for step in steps {
        if step.old == step.new {
            return None;
        }
        if step.old.is_empty() {
            if !text.is_empty() {
                return None;
            }
            text = step.new.clone();
            continue;
        }
        match occurrences(&text, &step.old) {
            0 => return None,
            1 => {}
            _ if step.all => {}
            _ => return None,
        }
        text = text.replace(&step.old, &step.new);
    }
    Some(text)
}

/// Short strings over a small alphabet, so that edits collide with the text
/// and with each other: ambiguous matches, matches that overlap, text an
/// earlier edit removed.
fn small() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => "[ab]{0,3}",
        1 => "[ab\n é]{0,3}",
    ]
}

fn step() -> impl Strategy<Value = Step> {
    (small(), small(), any::<bool>()).prop_map(|(old, new, all)| Step { old, new, all })
}

/// The choices that make an edit of the current text, taken modulo what the
/// text allows.
#[derive(Clone, Debug)]
struct Pick {
    start: usize,
    len: usize,
    new: String,
    all: bool,
}

fn pick() -> impl Strategy<Value = Pick> {
    (any::<usize>(), any::<usize>(), small(), any::<bool>()).prop_map(|(start, len, new, all)| {
        Pick {
            start,
            len,
            new,
            all,
        }
    })
}

/// Edits of `original`, each built so that it can be undone, and the text
/// after all of them. A replace-all edit puts back a character the text did
/// not hold, so every one of them is the edit's own and the reverse finds
/// exactly those. Any other edit widens its text with the context around it
/// until the old text is unique before and the new text is unique after.
fn reversible(original: &str, picks: &[Pick]) -> (Vec<Step>, String) {
    let mut text: Vec<char> = original.chars().collect();
    let mut steps = Vec::new();
    for pick in picks {
        if text.is_empty() {
            break;
        }
        let whole: String = text.iter().collect();
        let start = pick.start % text.len();
        let len = 1 + pick.len % (text.len() - start);
        let fresh = ['X', 'Y', 'Z'].into_iter().find(|c| !text.contains(c));
        let step = match fresh {
            Some(fresh) if pick.all => Step {
                old: text[start..start + len].iter().collect(),
                new: fresh.to_string(),
                all: true,
            },
            _ => {
                let mut around = 0;
                loop {
                    let from = start.saturating_sub(around);
                    let to = (start + len + around).min(text.len());
                    let left: String = text[from..start].iter().collect();
                    let old: String = text[start..start + len].iter().collect();
                    let right: String = text[start + len..to].iter().collect();
                    let (old, new) = (
                        format!("{left}{old}{right}"),
                        format!("{left}{}{right}", pick.new),
                    );
                    let after = whole.replacen(&old, &new, 1);
                    // An empty new text cannot be put back: `edit_file` takes an
                    // empty old_string only for an empty file.
                    let reversible = !new.is_empty()
                        && occurrences(&whole, &old) == 1
                        && occurrences(&after, &new) == 1;
                    if reversible || (from == 0 && to == text.len()) {
                        break Step {
                            old,
                            new,
                            all: false,
                        };
                    }
                    around += 1;
                }
            }
        };
        if step.old == step.new {
            continue;
        }
        let next = if step.all {
            whole.replace(&step.old, &step.new)
        } else {
            whole.replacen(&step.old, &step.new, 1)
        };
        text = next.chars().collect();
        steps.push(step);
    }
    (steps, text.into_iter().collect())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    /// Whatever the file and the edits, the call either leaves the file byte
    /// for byte as it was or leaves exactly what applying the edits in order
    /// gives.
    #[test]
    fn a_call_applies_every_edit_or_none(
        original in prop_oneof![3 => "[ab]{0,12}", 1 => "[ab\n é]{0,20}"],
        steps in prop::collection::vec(step(), 1..5),
    ) {
        let fixture = Fixture::new();
        fixture.write(&original);
        let applied = fixture.edit(&steps);
        match model(&original, &steps) {
            Some(expected) => {
                prop_assert!(applied, "the call failed but the edits apply");
                prop_assert_eq!(fixture.read(), expected);
            }
            None => {
                prop_assert!(!applied, "the call succeeded but an edit cannot apply");
                prop_assert_eq!(fixture.read(), original);
            }
        }
    }

    /// The reverse edits, in reverse order, give back the original file.
    #[test]
    fn the_reverse_edits_restore_the_original(
        original in "[ab\n é]{1,24}",
        picks in prop::collection::vec(pick(), 1..5),
    ) {
        let (steps, edited) = reversible(&original, &picks);
        prop_assume!(!steps.is_empty());
        let fixture = Fixture::new();
        fixture.write(&original);
        prop_assert!(fixture.edit(&steps), "the edits do not apply");
        prop_assert_eq!(fixture.read(), edited);
        let undo: Vec<Step> = steps.iter().rev().map(Step::reversed).collect();
        prop_assert!(fixture.edit(&undo), "the reverse edits do not apply");
        prop_assert_eq!(fixture.read(), original);
    }
}

/// Found by `a_call_applies_every_edit_or_none`: "aaa" matches twice in
/// "aaaaa", at offsets 0, 1 and 2, and the edit took the first without a word.
#[test]
fn an_overlapping_match_is_not_unique() {
    let fixture = Fixture::new();
    fixture.write("aaaaa");
    let step = |all| Step {
        old: "aaa".to_string(),
        new: "b".to_string(),
        all,
    };
    assert!(!fixture.edit(&[step(false)]));
    assert_eq!(fixture.read(), "aaaaa");
    // Naming every place is still an answer, and takes them left to right.
    assert!(fixture.edit(&[step(true)]));
    assert_eq!(fixture.read(), "baa");
}
