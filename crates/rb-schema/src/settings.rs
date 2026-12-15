//! The user's `settings.json` in the config directory: what the UI saves
//! (`/settings`, `/theme`, the model picker). The user's `init.lua` is the
//! base, the file's values apply over it, and a project's files apply after
//! both, so a change made in the UI lasts across restarts without anything
//! writing the user's Lua.
//!
//! ```json
//! {
//!   "opt": { "themes": { "default": "nord" },
//!            "permissions": { "modes": { "auto": { "reviewer": { "provider": "anthropic" } } } } },
//!   "model": { "provider": "anthropic", "model": "claude-sonnet-4-5" }
//! }
//! ```
//!
//! `opt` is a sparse tree of `rb.opt` paths. Each VM applies the paths of
//! the options it registers and leaves the rest to the other VM. `model` is
//! the provider and model new sessions start with.

use serde_json::{Map, Value};

/// The file's name in the config directory.
pub const FILE: &str = "settings.json";
/// The source a patch of the file carries, where a file's patch names its
/// `file:line`.
pub const SOURCE: &str = "settings.json";
/// The section of `rb.opt` values.
pub const OPT: &str = "opt";
/// User plugin overrides, keyed by plugin name. Only enabled and opts are data.
pub const PLUGINS: &str = "plugins";
/// The section of the provider and model new sessions start with.
pub const MODEL: &str = "model";

/// The value at the dotted `path` of `tree`, `None` when the path is not
/// there or holds null.
pub fn value_at<'a>(tree: &'a Value, path: &str) -> Option<&'a Value> {
    let mut at = tree;
    for part in path.split('.') {
        at = at.get(part)?;
    }
    (!at.is_null()).then_some(at)
}

/// Set the dotted `path` of `tree` to `value`, making the objects on the
/// way. A part that holds no object is replaced by one.
pub fn set_at(tree: &mut Value, path: &str, value: Value) {
    let mut at = tree;
    for part in path.split('.') {
        if !at.is_object() {
            *at = Value::Object(Map::new());
        }
        at = at
            .as_object_mut()
            .expect("made an object above")
            .entry(part.to_string())
            .or_insert(Value::Null);
    }
    *at = value;
}

/// Remove the dotted `path` of `tree`, and every object the removal leaves
/// empty on the way up. Whether anything was there.
pub fn remove_at(tree: &mut Value, path: &str) -> bool {
    fn remove(at: &mut Value, parts: &[&str]) -> bool {
        let Some(map) = at.as_object_mut() else {
            return false;
        };
        let [first, rest @ ..] = parts else {
            return false;
        };
        if rest.is_empty() {
            return map.remove(*first).is_some();
        }
        let Some(child) = map.get_mut(*first) else {
            return false;
        };
        let removed = remove(child, rest);
        if child.as_object().is_some_and(Map::is_empty) {
            map.remove(*first);
        }
        removed
    }
    remove(tree, &path.split('.').collect::<Vec<_>>())
}

/// Every leaf of `tree` with its dotted path: a value that is not an
/// object, or an empty object. Null leaves are left out.
pub fn leaves(tree: &Value) -> Vec<(String, &Value)> {
    fn walk<'a>(prefix: &str, at: &'a Value, out: &mut Vec<(String, &'a Value)>) {
        match at {
            Value::Object(map) if !map.is_empty() => {
                for (key, value) in map {
                    let path = if prefix.is_empty() {
                        key.clone()
                    } else {
                        format!("{prefix}.{key}")
                    };
                    walk(&path, value, out);
                }
            }
            Value::Null => {}
            leaf => {
                if !prefix.is_empty() {
                    out.push((prefix.to_string(), leaf));
                }
            }
        }
    }
    let mut out = Vec::new();
    walk("", tree, &mut out);
    out
}

/// The value a patch of the option at `root` sets at the dotted `leaf`,
/// when the patch reaches it: the patch's own value for the root itself, or
/// the field inside it.
pub fn patch_value_at<'a>(root: &str, patch: &'a Value, leaf: &str) -> Option<&'a Value> {
    if leaf == root {
        return (!patch.is_null()).then_some(patch);
    }
    let inside = leaf.strip_prefix(root)?.strip_prefix('.')?;
    value_at(patch, inside)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn set_and_remove_keep_the_tree_sparse() {
        let mut tree = json!({});
        set_at(
            &mut tree,
            "permissions.modes.auto.reviewer.model",
            json!("m"),
        );
        set_at(&mut tree, "themes.default", json!("nord"));
        assert_eq!(
            value_at(&tree, "permissions.modes.auto.reviewer.model"),
            Some(&json!("m"))
        );
        assert!(remove_at(
            &mut tree,
            "permissions.modes.auto.reviewer.model"
        ));
        assert_eq!(tree, json!({ "themes": { "default": "nord" } }));
        assert!(!remove_at(&mut tree, "themes.other"));
        assert!(!remove_at(&mut tree, "themes.default.deeper"));
    }

    #[test]
    fn leaves_name_every_value_by_its_path() {
        let tree = json!({ "a": { "b": 1, "c": { "d": [1] }, "n": null }, "e": {} });
        let mut found: Vec<_> = leaves(&tree)
            .into_iter()
            .map(|(p, v)| (p, v.clone()))
            .collect();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            found,
            vec![
                ("a.b".to_string(), json!(1)),
                ("a.c.d".to_string(), json!([1])),
                ("e".to_string(), json!({})),
            ]
        );
    }

    #[test]
    fn a_patch_reaches_a_leaf_under_its_root_only() {
        let patch = json!({ "modes": { "auto": { "reviewer": { "model": "m" } } } });
        assert_eq!(
            patch_value_at(
                "permissions",
                &patch,
                "permissions.modes.auto.reviewer.model"
            ),
            Some(&json!("m"))
        );
        assert_eq!(
            patch_value_at("permissions", &patch, "permissions.default_mode"),
            None
        );
        assert_eq!(patch_value_at("perm", &patch, "permissions.modes"), None);
        assert_eq!(
            patch_value_at("themes.default", &json!("nord"), "themes.default"),
            Some(&json!("nord"))
        );
    }
}
