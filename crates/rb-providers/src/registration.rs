//! Program-managed provider registrations and stored keys (issue #82/#83).
//!
//! In-app registration is the primary path: the `/providers` picker registers
//! a catalog entry and the daemon persists it under the **data dir** (never
//! the user config dir, which holds hand-authored Lua):
//!
//! - `state.json`, sections `providers` and `selection`: which catalog
//!   providers the user registered in-app, the auth method chosen, and the
//!   provider and model last activated. Nothing secret.
//! - `secrets.json`, section `providers` (see [`crate::stored`]): the
//!   pasted API key of the "stored key" auth method. Written `0o600`; the key
//!   material never leaves the file and is never logged.
//!
//! At boot these are merged onto the Lua-resolved provider list. A Lua-declared
//! registration always wins over an app registration for the same provider.
//! Per-provider credential keying is deliberate: `zai` and `zai-coding` share
//! `ZAI_API_KEY` in the catalog, but a key valid for one plan is invalid for
//! the other, so stored keys are keyed by *provider identity*, never shared.
//!
//! The types here are snapshots of what the files held at `load`. A change
//! goes through [`RegistrationStore::register`] and the other writers, which
//! read the file again under its lock, so two flows that change `state.json`
//! never undo each other.

use crate::stored::{CredentialsFile, StoredCredential};
use rb_store::JsonFile;
use rb_store::layout::{PROVIDERS, SELECTION, STATE_FILE};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// The auth method recorded for an app-registered provider. Mirrors the usable
/// [`crate::config::AuthMethod`] variants a user can pick in the
/// picker, minus the Lua-only `function`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum PersistedAuth {
    /// Read the key from a named environment variable.
    Env { var: String },
    /// OAuth device/browser flow (login stored in `secrets.json`).
    OAuth,
    /// Use the per-provider key from `secrets.json`.
    Stored,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct RegistrationRecord {
    pub auth: PersistedAuth,
}

/// The last provider/model the user explicitly activated (a `/model`
/// switch or an in-app registration). Program-managed state:
/// records the most recent user intent so it can be restored at the next boot.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct ActiveSelection {
    pub provider: String,
    pub model: String,
}

/// The registration part of `state.json`: app-registered providers keyed by
/// name, plus the last active selection.
#[derive(Clone, Debug, Default)]
pub struct RegistrationStore {
    pub providers: BTreeMap<String, RegistrationRecord>,
    /// Most recent explicitly activated provider/model. Restored at boot when
    /// its provider is still registered (see the boot resolution order in
    /// `Engine::new`).
    pub selection: Option<ActiveSelection>,
}

impl RegistrationStore {
    /// What the state file at `path` holds now. A missing file is an empty
    /// store (first run).
    pub fn load(path: &Path) -> Self {
        let file = JsonFile::at(path, STATE_FILE);
        Self {
            providers: rb_store::decode_records(file.read_at(&[PROVIDERS]), PROVIDERS),
            selection: file.read_at(&[SELECTION]),
        }
    }

    /// Record `provider` as app-registered with `auth`, replacing any prior
    /// record for that name.
    pub fn register(path: &Path, provider: &str, auth: PersistedAuth) -> std::io::Result<()> {
        JsonFile::at(path, STATE_FILE).change_at(
            &[PROVIDERS, provider],
            |slot: &mut Option<RegistrationRecord>| *slot = Some(RegistrationRecord { auth }),
        )
    }

    /// Record the last explicitly activated provider/model.
    pub fn record_selection(path: &Path, provider: &str, model: &str) -> std::io::Result<()> {
        JsonFile::at(path, STATE_FILE).change_at(
            &[SELECTION],
            |slot: &mut Option<ActiveSelection>| {
                *slot = Some(ActiveSelection {
                    provider: provider.to_string(),
                    model: model.to_string(),
                })
            },
        )
    }
}

/// The stored API keys of `secrets.json` as they were at `load`. Secret:
/// `Debug` shows the provider names and never a key.
#[derive(Clone, Default)]
pub struct CredentialStore {
    keys: BTreeMap<String, String>,
}

impl std::fmt::Debug for CredentialStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialStore")
            .field("providers", &self.keys.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl CredentialStore {
    /// What the credentials file at `path` holds now. A missing file is an
    /// empty store.
    pub fn load(path: &Path) -> Self {
        Self {
            keys: CredentialsFile::at(path).api_keys(),
        }
    }

    /// The stored key for `provider`, if any.
    pub fn get(&self, provider: &str) -> Option<&str> {
        self.keys.get(provider).map(String::as_str)
    }

    /// Store `key` under `provider` in the file at `path`, replacing any
    /// prior key or sign-in of that provider.
    pub fn store_key(path: &Path, provider: &str, key: String) -> std::io::Result<()> {
        CredentialsFile::at(path).set(provider, StoredCredential::ApiKey { key })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn registrations_and_the_selection_round_trip_through_state_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        RegistrationStore::register(&path, "zai", PersistedAuth::Stored).unwrap();
        RegistrationStore::register(
            &path,
            "zai-coding",
            PersistedAuth::Env {
                var: "ZAI_API_KEY".into(),
            },
        )
        .unwrap();
        RegistrationStore::register(&path, "openai-chatgpt", PersistedAuth::OAuth).unwrap();
        RegistrationStore::record_selection(&path, "zai", "glm-5").unwrap();

        let loaded = RegistrationStore::load(&path);
        assert_eq!(loaded.providers.len(), 3);
        assert_eq!(loaded.providers["zai"].auth, PersistedAuth::Stored);
        assert_eq!(
            loaded.providers["openai-chatgpt"].auth,
            PersistedAuth::OAuth
        );
        assert_eq!(
            loaded.selection,
            Some(ActiveSelection {
                provider: "zai".into(),
                model: "glm-5".into()
            })
        );
    }

    #[test]
    fn registering_does_not_undo_what_another_flow_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        std::fs::write(&path, r#"{"trust":{"/w":{"hash":"h"}}}"#).unwrap();
        RegistrationStore::register(&path, "zai", PersistedAuth::Stored).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("\"trust\"") && text.contains("\"hash\""),
            "{text}"
        );
    }

    #[test]
    fn missing_files_load_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let none = dir.path().join("nope.json");
        assert!(RegistrationStore::load(&none).providers.is_empty());
        assert!(CredentialStore::load(&none).keys.is_empty());
        assert!(!none.exists(), "reading creates nothing");
    }

    #[test]
    fn credential_store_isolates_keys_per_provider_and_is_0600() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.json");
        // zai and zai-coding share an env var in the catalog but hold distinct
        // stored keys: provider identity is the storage key.
        CredentialStore::store_key(&path, "zai", "key-for-zai".into()).unwrap();
        CredentialStore::store_key(&path, "zai-coding", "key-for-coding".into()).unwrap();

        let loaded = CredentialStore::load(&path);
        assert_eq!(loaded.get("zai"), Some("key-for-zai"));
        assert_eq!(loaded.get("zai-coding"), Some("key-for-coding"));
        assert_ne!(loaded.get("zai"), loaded.get("zai-coding"));

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "secrets.json must be 0600");
    }

    #[test]
    fn credential_store_debug_never_prints_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.json");
        CredentialStore::store_key(&path, "zai", "s3cr3t-value".into()).unwrap();
        let creds = CredentialStore::load(&path);
        let dbg = format!("{creds:?}");
        assert!(
            !dbg.contains("s3cr3t-value"),
            "secret leaked in Debug: {dbg}"
        );
        assert!(
            dbg.contains("zai"),
            "provider name should still show: {dbg}"
        );
    }

    #[test]
    fn a_key_stored_again_replaces_the_old_one_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.json");
        CredentialStore::store_key(&path, "zai", "k1".into()).unwrap();
        CredentialStore::store_key(&path, "zai", "k2".into()).unwrap();
        assert_eq!(CredentialStore::load(&path).get("zai"), Some("k2"));
        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["secrets.json", "secrets.json.lock"]);
    }
}
