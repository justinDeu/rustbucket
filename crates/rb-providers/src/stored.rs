//! `secrets.json`: every secret the program stores for a provider, in one
//! file of mode 0600, whatever the way of signing in.
//!
//! ```json
//! { "providers": {
//!     "openai-chatgpt": { "type": "oauth", "access": "..", "refresh": "..",
//!                         "expires": 1790000000, "account_id": "..", "id_token": ".." },
//!     "zai-coding":     { "type": "api_key", "key": ".." } } }
//! ```
//!
//! A login is keyed by the provider's name, so any provider with an OAuth
//! flow stores one. A key is keyed by provider identity too: `zai` and
//! `zai-coding` read the same environment variable, but a key for one plan is
//! no key for the other, so they never share a record. The `mcp` section of
//! the same file belongs to `rb-mcp`.
//!
//! No type here prints key material: `Debug` shows the shape and never the
//! secret, so a stray `{:?}` cannot leak one into a log.

use crate::auth::OAuthRecord;
use rb_store::JsonFile;
use rb_store::layout::{CRED_ENV, CRED_PROVIDERS, SECRETS_FILE};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// The OAuth login of one provider, as the file holds it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredOAuth {
    pub access: String,
    pub refresh: String,
    /// Unix seconds.
    pub expires: u64,
    // The aliases read the camelCase `auth.json` of earlier builds, which the
    // one-time move copies over.
    #[serde(default, alias = "accountId", skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, alias = "idToken", skip_serializing_if = "Option::is_none")]
    pub id_token: Option<String>,
    /// Names the browser sign-in that wrote this record, so a second process
    /// that waited on that sign-in can tell it completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_id: Option<String>,
}

impl std::fmt::Debug for StoredOAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredOAuth")
            .field("expires", &self.expires)
            .field("account_id", &self.account_id)
            .finish_non_exhaustive()
    }
}

impl From<&StoredOAuth> for OAuthRecord {
    fn from(stored: &StoredOAuth) -> Self {
        Self {
            refresh: stored.refresh.clone(),
            access: stored.access.clone(),
            expires: stored.expires,
            account_id: stored.account_id.clone(),
            id_token: stored.id_token.clone(),
        }
    }
}

/// What the file holds for one provider.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum StoredCredential {
    #[serde(rename = "oauth")]
    OAuth(StoredOAuth),
    #[serde(rename = "api_key")]
    ApiKey { key: String },
}

impl std::fmt::Debug for StoredCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OAuth(oauth) => f.debug_tuple("OAuth").field(oauth).finish(),
            Self::ApiKey { .. } => f.write_str("ApiKey"),
        }
    }
}

/// `secrets.json`, the provider part. Cheap to build: it holds a path.
#[derive(Clone, Debug)]
pub struct CredentialsFile(JsonFile);

impl CredentialsFile {
    pub fn at(path: impl Into<std::path::PathBuf>) -> Self {
        Self(JsonFile::at(path, SECRETS_FILE))
    }

    /// The file object for sections other than `providers`.
    pub fn file(&self) -> &JsonFile {
        &self.0
    }

    pub fn path(&self) -> &Path {
        self.0.path()
    }

    pub fn get(&self, provider: &str) -> Option<StoredCredential> {
        self.0.read_at(&[CRED_PROVIDERS, provider])
    }

    /// The OAuth login of `provider`, `None` when it has none or holds a key.
    pub fn oauth(&self, provider: &str) -> Option<StoredOAuth> {
        match self.get(provider)? {
            StoredCredential::OAuth(oauth) => Some(oauth),
            StoredCredential::ApiKey { .. } => None,
        }
    }

    /// Replace what is stored for `provider`.
    pub fn set(&self, provider: &str, credential: StoredCredential) -> std::io::Result<()> {
        self.update(provider, |slot| *slot = Some(credential))
    }

    /// Read what is stored for `provider`, apply `edit` and write it back,
    /// with no other writer in between.
    pub fn update<R>(
        &self,
        provider: &str,
        edit: impl FnOnce(&mut Option<StoredCredential>) -> R,
    ) -> std::io::Result<R> {
        self.0.change_at(&[CRED_PROVIDERS, provider], edit)
    }

    /// Every stored API key, by provider.
    pub fn api_keys(&self) -> BTreeMap<String, String> {
        let all: BTreeMap<String, StoredCredential> =
            rb_store::decode_records(self.0.read_at(&[CRED_PROVIDERS]), CRED_PROVIDERS);
        all.into_iter()
            .filter_map(|(name, credential)| match credential {
                StoredCredential::ApiKey { key } => Some((name, key)),
                StoredCredential::OAuth(_) => None,
            })
            .collect()
    }

    /// The keys stored for environment variables, by variable.
    pub fn env_keys(&self) -> BTreeMap<String, String> {
        rb_store::decode_records(self.0.read_at(&[CRED_ENV]), CRED_ENV)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_shows_no_secret() {
        let key = StoredCredential::ApiKey {
            key: "sk-secret".into(),
        };
        let oauth = StoredCredential::OAuth(StoredOAuth {
            access: "access-secret".into(),
            refresh: "refresh-secret".into(),
            expires: 5,
            account_id: Some("acct".into()),
            id_token: Some("id-secret".into()),
            login_id: None,
        });
        let shown = format!("{key:?} {oauth:?}");
        for secret in ["sk-secret", "access-secret", "refresh-secret", "id-secret"] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }

    #[test]
    fn the_two_kinds_round_trip_by_their_type_tag() {
        let dir = tempfile::tempdir().unwrap();
        let file = CredentialsFile::at(dir.path().join("secrets.json"));
        file.set("zai", StoredCredential::ApiKey { key: "k".into() })
            .unwrap();
        file.set(
            "openai-chatgpt",
            StoredCredential::OAuth(StoredOAuth {
                access: "a".into(),
                refresh: "r".into(),
                expires: 9,
                account_id: Some("acct".into()),
                id_token: None,
                login_id: None,
            }),
        )
        .unwrap();
        let text = std::fs::read_to_string(file.path()).unwrap();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(json["providers"]["zai"]["type"], "api_key");
        assert_eq!(json["providers"]["zai"]["key"], "k");
        assert_eq!(json["providers"]["openai-chatgpt"]["type"], "oauth");
        assert_eq!(json["providers"]["openai-chatgpt"]["account_id"], "acct");
        assert_eq!(file.api_keys().len(), 1);
        assert_eq!(file.oauth("openai-chatgpt").unwrap().refresh, "r");
        assert!(file.oauth("zai").is_none());
    }

    #[test]
    fn the_old_camel_case_names_still_read() {
        let stored: StoredOAuth = serde_json::from_str(
            r#"{"access":"a","refresh":"r","expires":1,"accountId":"x","idToken":"y"}"#,
        )
        .unwrap();
        assert_eq!(stored.account_id.as_deref(), Some("x"));
        assert_eq!(stored.id_token.as_deref(), Some("y"));
    }
}
