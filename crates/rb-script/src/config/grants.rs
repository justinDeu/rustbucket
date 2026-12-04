//! The grants the user decided for plugins (plugins 3.4, A7).
//!
//! A record is per plugin, per grant, per id where the grant takes ids, and
//! says whether the user approved or refused it. Records are kept under the
//! plugin's root (its directory, as `PluginInfo.root` names it), so an
//! approval given to a plugin in one place never carries over to another
//! plugin of the same name somewhere else. Each record keeps the manifest
//! hash and version of the plugin that asked, for the listing. A newer
//! version keeps what was decided and asks only for what is new.
//!
//! A `prompt_replace` approval also keeps the SHA-256 and the text of the
//! replacement file the user saw. A changed file asks again, and the
//! question shows what changed.
//!
//! Bundled plugins have no records: enabling one approves what it declares.

use crate::plugins::GrantApproval;
use rb_schema::plugin::{GrantKind, GrantStatus};
use rb_store::JsonFile;
use rb_store::layout::{GRANTS, STATE_FILE};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// One decision on one grant of one plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantRecord {
    pub grant: GrantKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub approved: bool,
    /// The SHA-256 of `plugin.json` when the user decided.
    pub manifest_hash: String,
    #[serde(default)]
    pub version: String,
    /// For `prompt_replace`: the SHA-256 of the replacement file the user
    /// saw.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_hash: Option<String>,
    /// For `prompt_replace`: the text the user saw, so the next question can
    /// show what changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// RFC 3339.
    pub at: String,
}

/// The decisions on one plugin.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginGrants {
    pub name: String,
    #[serde(default)]
    pub grants: Vec<GrantRecord>,
}

/// The `grants` section of `state.json`, by plugin root. A plugin's record is
/// read on its own, so one that does not read costs only itself and is
/// written back as it was.
type Records = BTreeMap<String, serde_json::Value>;

/// The grants part of the state file. Cheap to build: it holds a path.
#[derive(Debug)]
pub struct GrantStore {
    file: JsonFile,
}

impl GrantStore {
    /// The store in the state file at `path` (`Paths::state_path`).
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self {
            file: JsonFile::at(path, STATE_FILE),
        }
    }

    /// The readable decisions of each plugin. A plugin record that does not
    /// read is skipped, and inside a plugin a single decision that does not
    /// read is.
    fn records(&self) -> BTreeMap<String, PluginGrants> {
        let raw: Records = self.file.read_at(&[GRANTS]);
        raw.into_iter()
            .filter_map(|(root, value)| {
                let name = value.get("name")?.as_str()?.to_string();
                let items = value.get("grants")?.as_array()?.clone();
                let grants = rb_store::decode_records(
                    items
                        .into_iter()
                        .enumerate()
                        .map(|(n, item)| (n.to_string(), item))
                        .collect(),
                    GRANTS,
                )
                .into_values()
                .collect();
                Some((root, PluginGrants { name, grants }))
            })
            .collect()
    }

    fn change<R>(&self, edit: impl FnOnce(&mut Records) -> R) -> std::io::Result<R> {
        self.file.change_at(&[GRANTS], edit)
    }

    /// Every decision, as resolution reads them.
    pub fn approvals(&self) -> Vec<GrantApproval> {
        self.records()
            .into_iter()
            .flat_map(|(root, plugin)| {
                plugin.grants.into_iter().map(move |record| GrantApproval {
                    plugin: plugin.name.clone(),
                    root: Some(root.clone()),
                    grant: record.grant,
                    id: record.id,
                    state: if record.approved {
                        GrantStatus::Approved
                    } else {
                        GrantStatus::Refused
                    },
                    file_hash: record.file_hash,
                })
            })
            .collect()
    }

    /// The decision on `grant` (and `id`) of the plugin at `root`.
    pub fn get(&self, root: &str, grant: GrantKind, id: Option<&str>) -> Option<GrantRecord> {
        self.records()
            .get(root)?
            .grants
            .iter()
            .find(|r| r.grant == grant && r.id.as_deref() == id)
            .cloned()
    }

    /// Record `decisions` for the plugin `name` at `root`. Each replaces an
    /// earlier decision on the same grant and id.
    pub fn record(
        &self,
        root: &str,
        name: &str,
        decisions: Vec<GrantRecord>,
    ) -> std::io::Result<()> {
        self.change(|records| {
            // Work on the plugin's record as JSON, so a decision in it that
            // this build cannot read is written back as it was.
            let mut plugin = match records.remove(root) {
                Some(serde_json::Value::Object(fields)) => fields,
                _ => serde_json::Map::new(),
            };
            plugin.insert("name".into(), name.into());
            let mut grants = match plugin.remove("grants") {
                Some(serde_json::Value::Array(items)) => items,
                _ => Vec::new(),
            };
            for decision in decisions {
                grants.retain(|item| {
                    serde_json::from_value::<GrantRecord>(item.clone()).map_or(true, |r| {
                        !(r.grant == decision.grant && r.id == decision.id)
                    })
                });
                grants.push(serde_json::to_value(decision).unwrap_or(serde_json::Value::Null));
            }
            // Readable decisions in order, the others after them.
            grants.sort_by_cached_key(|item| {
                serde_json::from_value::<GrantRecord>(item.clone())
                    .ok()
                    .map(|r| (r.grant, r.id))
                    .map_or((1, None), |key| (0, Some(key)))
            });
            plugin.insert("grants".into(), grants.into());
            records.insert(root.to_string(), serde_json::Value::Object(plugin));
        })
    }

    /// Every plugin with decisions, by root.
    pub fn list(&self) -> Vec<(String, PluginGrants)> {
        self.records().into_iter().collect()
    }

    /// Forget every decision on the plugins named `name`, or kept under the
    /// root `name`. Returns how many plugins it forgot.
    pub fn forget(&self, name: &str) -> std::io::Result<usize> {
        self.change(|records| {
            let before = records.len();
            records.retain(|root, plugin| {
                plugin.get("name").and_then(serde_json::Value::as_str) != Some(name) && root != name
            });
            before - records.len()
        })
    }
}

/// The SHA-256 of a plugin's manifest, `None` for a plugin with no
/// `plugin.json` on disk.
pub fn manifest_hash(dir: Option<&std::path::Path>) -> String {
    use sha2::{Digest, Sha256};
    let bytes = dir
        .and_then(|dir| std::fs::read(dir.join("plugin.json")).ok())
        .unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: &str = "2026-10-05T12:00:00.000Z";

    fn record(grant: GrantKind, id: Option<&str>, approved: bool) -> GrantRecord {
        GrantRecord {
            grant,
            id: id.map(str::to_string),
            approved,
            manifest_hash: "m".to_string(),
            version: "1.0.0".to_string(),
            file_hash: None,
            text: None,
            at: NOW.to_string(),
        }
    }

    #[test]
    fn decisions_are_kept_per_root_and_replace_earlier_ones() {
        let dir = rb_testing::TestDir::new();
        let store = GrantStore::at(dir.path().join("data/state.json"));
        assert!(store.approvals().is_empty());
        store
            .record(
                "/u/plugins/x",
                "x",
                vec![
                    record(GrantKind::ToolReplace, Some("web_fetch"), true),
                    record(GrantKind::Wake, None, false),
                ],
            )
            .unwrap();
        store
            .record(
                "/u/plugins/x",
                "x",
                vec![record(GrantKind::Wake, None, true)],
            )
            .unwrap();
        let approvals = GrantStore::at(dir.path().join("data/state.json")).approvals();
        assert_eq!(approvals.len(), 2, "{approvals:?}");
        assert!(
            approvals
                .iter()
                .all(|a| a.root.as_deref() == Some("/u/plugins/x"))
        );
        assert!(approvals.iter().all(|a| a.state == GrantStatus::Approved));
        assert!(
            store
                .get("/u/plugins/x", GrantKind::Wake, None)
                .unwrap()
                .approved
        );
        assert!(store.get("/elsewhere/x", GrantKind::Wake, None).is_none());
        assert_eq!(store.forget("x").unwrap(), 1);
        assert!(store.approvals().is_empty());
    }

    #[test]
    fn grants_and_trust_share_one_file_and_neither_undoes_the_other() {
        let dir = rb_testing::TestDir::new();
        let path = dir.path().join("state.json");
        let grants = GrantStore::at(&path);
        let trust = super::super::trust::TrustStore::at(&path);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for i in 0..20 {
                    grants
                        .record(
                            &format!("/p/{i}"),
                            "p",
                            vec![record(GrantKind::Wake, None, true)],
                        )
                        .unwrap();
                }
            });
            scope.spawn(|| {
                for i in 0..20 {
                    trust
                        .trust(
                            std::path::Path::new(&format!("/w/{i}")),
                            "h",
                            Vec::new(),
                            NOW,
                        )
                        .unwrap();
                }
            });
        });
        assert_eq!(grants.list().len(), 20);
        assert_eq!(trust.list().len(), 20);
    }

    #[test]
    fn a_plugin_record_that_does_not_read_survives_a_write() {
        let dir = rb_testing::TestDir::new();
        let path = dir.path().join("state.json");
        std::fs::write(&path, r#"{"grants":{"/odd":{"name":"odd","grants":"?"}}}"#).unwrap();
        let store = GrantStore::at(&path);
        assert!(store.list().is_empty(), "skipped");
        store
            .record("/u/x", "x", vec![record(GrantKind::Wake, None, true)])
            .unwrap();
        let state: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(state["grants"]["/odd"]["grants"], "?");
        assert_eq!(store.forget("x").unwrap(), 1);
        let state: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(state["grants"]["/odd"]["name"], "odd");
    }

    #[test]
    fn one_decision_that_does_not_read_survives_a_write() {
        let dir = rb_testing::TestDir::new();
        let path = dir.path().join("state.json");
        std::fs::write(
            &path,
            r#"{"grants":{"/u/x":{"name":"x","grants":[{"grant":"from_the_future","approved":true}]}}}"#,
        )
        .unwrap();
        let store = GrantStore::at(&path);
        assert!(
            store.list()[0].1.grants.is_empty(),
            "the odd decision is skipped"
        );
        store
            .record("/u/x", "x", vec![record(GrantKind::Wake, None, true)])
            .unwrap();
        assert_eq!(store.list()[0].1.grants.len(), 1);
        let state: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let kept = state["grants"]["/u/x"]["grants"].as_array().unwrap();
        assert_eq!(kept.len(), 2, "{state}");
        assert!(kept.iter().any(|g| g["grant"] == "from_the_future"));
    }
}
