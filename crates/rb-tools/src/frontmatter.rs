//! The front matter of the Markdown files plugins ship (`agents/*.md`,
//! `commands/*.md`): a block of `key: value` lines between `---` lines, then
//! the body.
//!
//! The subset is the one skills read: scalars (quoted or bare), booleans,
//! inline lists (`[a, b]`) and block lists (`- a` lines under the key). A
//! scalar that holds a colon needs quotes, as in YAML.

use anyhow::{Result, anyhow, bail};
use std::collections::BTreeMap;

/// One value of a front matter field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Text(String),
    Bool(bool),
    List(Vec<String>),
}

/// A Markdown file split into its fields and its body.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Document {
    pub fields: BTreeMap<String, Value>,
    pub body: String,
}

impl Document {
    /// A text field. A key with no value, and a list, read as absent.
    pub fn text(&self, key: &str) -> Option<&str> {
        match self.fields.get(key) {
            Some(Value::Text(text)) if !text.is_empty() => Some(text),
            _ => None,
        }
    }

    /// A list field. A text field is a list of its comma separated parts, as
    /// Claude Code's agent files write their tools.
    pub fn list(&self, key: &str) -> Option<Vec<String>> {
        match self.fields.get(key)? {
            Value::List(items) => Some(items.clone()),
            Value::Text(text) if !text.is_empty() => Some(
                text.split(',')
                    .map(|part| part.trim().to_string())
                    .filter(|part| !part.is_empty())
                    .collect(),
            ),
            _ => None,
        }
    }

    pub fn flag(&self, key: &str) -> Option<bool> {
        match self.fields.get(key) {
            Some(Value::Bool(flag)) => Some(*flag),
            _ => None,
        }
    }

    /// The keys that are not in `known`, for a diagnostic.
    pub fn unknown_keys<'a>(&'a self, known: &[&str]) -> Vec<&'a str> {
        self.fields
            .keys()
            .map(String::as_str)
            .filter(|key| !known.contains(key))
            .collect()
    }
}

/// Split and read a Markdown file. A file with no front matter is all body.
pub fn parse(raw: &str) -> Result<Document> {
    if !raw.trim_start().starts_with("---") {
        return Ok(Document {
            fields: BTreeMap::new(),
            body: raw.to_string(),
        });
    }
    let (front, body) = crate::skills::split_frontmatter(raw)
        .map_err(|e| anyhow!("{}", e.to_string().replace("SKILL.md", "the file")))?;
    Ok(Document {
        fields: fields(front)?,
        body: body.to_string(),
    })
}

fn fields(text: &str) -> Result<BTreeMap<String, Value>> {
    let mut out = BTreeMap::new();
    let mut open_list: Option<String> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if indented && let Some(item) = trimmed.strip_prefix("- ") {
            let Some(key) = &open_list else {
                bail!("a list item with no key: {trimmed:?}");
            };
            match out.get_mut(key) {
                Some(Value::List(items)) => items.push(unquote(item)),
                Some(slot @ Value::Text(_)) => *slot = Value::List(vec![unquote(item)]),
                _ => bail!("a list item under {key:?}, which has a value of its own"),
            }
            continue;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            bail!("not a `key: value` line: {trimmed:?}");
        };
        let key = key.trim().to_string();
        let value = value.trim();
        open_list = None;
        let parsed = if value.is_empty() {
            // A list follows, or the key has no value.
            open_list = Some(key.clone());
            Value::Text(String::new())
        } else if let Some(inner) = value
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            Value::List(
                inner
                    .split(',')
                    .map(unquote)
                    .filter(|item| !item.is_empty())
                    .collect(),
            )
        } else {
            match value {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                other => Value::Text(unquote(other)),
            }
        };
        if out.insert(key.clone(), parsed).is_some() {
            bail!("the key {key:?} appears twice");
        }
    }
    Ok(out)
}

fn unquote(text: &str) -> String {
    let text = text.trim();
    for quote in ['"', '\''] {
        if text.len() >= 2 && text.starts_with(quote) && text.ends_with(quote) {
            return text[1..text.len() - 1].to_string();
        }
    }
    text.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_scalars_lists_and_flags() {
        let doc = parse(
            "---\nname: scout\ndescription: \"Reads: code\"\ntools: [read_file, grep]\n\
             hidden: true\nargs:\n  - a\n  - 'b c'\n---\n\nBody $ARGUMENTS\n",
        )
        .unwrap();
        assert_eq!(doc.text("name"), Some("scout"));
        assert_eq!(doc.text("description"), Some("Reads: code"));
        assert_eq!(doc.list("tools").unwrap(), ["read_file", "grep"]);
        assert_eq!(doc.flag("hidden"), Some(true));
        assert_eq!(doc.list("args").unwrap(), ["a", "b c"]);
        assert_eq!(doc.body, "Body $ARGUMENTS\n");
    }

    #[test]
    fn a_comma_separated_text_is_a_list() {
        let doc = parse("---\ntools: read_file, grep\n---\nx").unwrap();
        assert_eq!(doc.list("tools").unwrap(), ["read_file", "grep"]);
    }

    #[test]
    fn a_file_without_front_matter_is_all_body() {
        let doc = parse("just text\n").unwrap();
        assert!(doc.fields.is_empty());
        assert_eq!(doc.body, "just text\n");
    }

    #[test]
    fn a_repeated_key_and_an_unclosed_block_are_errors() {
        assert!(parse("---\na: 1\na: 2\n---\nx").is_err());
        assert!(parse("---\na: 1\nbody").is_err());
        assert!(parse("---\nnot a line\n---\nx").is_err());
    }

    #[test]
    fn unknown_keys_are_listed() {
        let doc = parse("---\nname: a\nmodle: b\n---\nx").unwrap();
        assert_eq!(doc.unknown_keys(&["name", "model"]), ["modle"]);
    }
}
