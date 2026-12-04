//! The copy from the data dir of earlier builds into the layout of
//! `rb_store::layout`.
//!
//! Earlier builds grew one file per issue: `auth.json`, `credentials.json`
//! (API keys only), `providers.json`, `mcp-auth.json`, `trust.json`,
//! `grants.json`, `approvals/<hash>.json`, and the caches beside them. The
//! daemon calls [`move_old_files`] before it reads any of them.
//!
//! The copy changes no old file: it neither renames nor deletes one. An older
//! binary may still run against this data dir, or be rolled back to after a
//! handoff, and it needs its files where they were (it reads `auth.json` on
//! every request). Each step copies what an old file holds into `secrets.json`
//! or `state.json`, then records the file under `migrated` in `state.json`. A
//! file that is recorded is never read again, so what the older binary writes
//! to it later is not imported twice and does not undo a change made since.
//!
//! A step merges without replacing, except that of two OAuth logins the one
//! that lasts longer wins. A file that does not parse is skipped and not
//! recorded, so the next start tries again. Nothing is written when the new
//! files do not parse themselves, because writing would set them aside.
//! Two runs at once (the daemon and `rustbucket trust`) copy the same records and
//! reach the same result.
//!

use super::Paths;
use rb_store::JsonFile;
use rb_store::layout::{
    CRED_MCP, CRED_PROVIDERS, GRANTS, MIGRATED, PROJECT_MCP_SERVERS, PROJECT_PERMISSION_RULES,
    PROJECTS, PROVIDERS, SECRETS_FILE, SELECTION, STATE_FILE, TRUST, UNKNOWN_PROJECT_PREFIX,
};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The provider the single OAuth slot of `auth.json` always belonged to, and
/// the one `/providers` signs in.
const AUTH_JSON_PROVIDER: &str = "openai-chatgpt";

/// Caches that are copied to the cache dir. They can be fetched again.
const CACHE_FILES: [&str; 2] = ["registry.json", "codex_models.json"];

/// Which old files a run copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Every old file. The daemon's start.
    All,
    /// Only `trust.json` and `grants.json`: what `rustbucket trust` and `rustbucket plugin grants`
    /// show and change. The logins, registrations and approvals wait for the
    /// daemon's start.
    TrustAndGrants,
}

/// Copy every old file that exists and is not yet recorded. Returns the names
/// of the files it copied, for the log and the tests. A step that fails is
/// logged and left for the next start.
pub fn move_old_files(paths: &Paths) -> Vec<String> {
    move_old_files_in(paths, Scope::All)
}

/// [`move_old_files`] for a part of the old files.
pub fn move_old_files_in(paths: &Paths, scope: Scope) -> Vec<String> {
    // One copier at a time: a second one waits, then finds everything
    // recorded. This lock is not the data files' own, which each write takes.
    let lock = std::fs::create_dir_all(&paths.data_dir).and_then(|()| {
        rb_store::FileLock::take(&paths.data_dir.join(rb_store::layout::MIGRATE_LOCK_FILE))
    });
    let _one_at_a_time = match lock {
        Ok(lock) => lock,
        Err(error) => {
            tracing::warn!(
                target: "rustbucket::store",
                %error,
                "could not lock the copy of the old data files"
            );
            return Vec::new();
        }
    };
    let mover = Mover::new(paths);
    if !mover.secrets.is_sound() || !mover.state.is_sound() {
        tracing::warn!(
            target: "rustbucket::store",
            "secrets.json or state.json does not parse; the old data files are not copied"
        );
        return Vec::new();
    }
    let all = scope == Scope::All;
    let mut copied = Vec::new();
    let mut step = |name: &str, run: std::io::Result<bool>| match run {
        Ok(true) => copied.push(name.to_string()),
        Ok(false) => {}
        Err(error) => tracing::warn!(
            target: "rustbucket::store",
            file = name,
            %error,
            "could not copy an old data file; it is tried again at the next start"
        ),
    };
    if all {
        // Registrations first: auth.json's login names the providers that
        // sign in with OAuth in its log line.
        step(
            "providers.json",
            mover.once("providers.json", Mover::providers),
        );
        step(
            "credentials.json",
            mover.once("credentials.json", Mover::old_api_keys),
        );
        step("auth.json", mover.once("auth.json", Mover::auth));
        step(
            "mcp-auth.json",
            mover.once("mcp-auth.json", Mover::mcp_auth),
        );
    }
    step("trust.json", mover.once("trust.json", Mover::trust));
    step("grants.json", mover.once("grants.json", Mover::grants));
    if all {
        for (name, result) in mover.approvals() {
            step(&name, result);
        }
        for name in CACHE_FILES {
            step(name, mover.cache_file(name));
        }
    }
    if !copied.is_empty() {
        tracing::info!(
            target: "rustbucket::store",
            files = ?copied,
            "copied the old data files into secrets.json and state.json; \
             the originals are left as they were"
        );
    }
    copied
}

/// The hash earlier builds named an approvals file by: SHA-256 of the
/// session's working directory string, cut to 16 hex characters. The move
/// and the first session open in a directory use it to find those files.
pub fn legacy_approval_hash(cwd: &str) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    let digest = Sha256::digest(cwd.as_bytes());
    let mut out = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        write!(&mut out, "{byte:02x}").expect("formatting hex into a String is infallible");
    }
    out
}

struct Mover<'a> {
    paths: &'a Paths,
    secrets: JsonFile,
    state: JsonFile,
}

impl<'a> Mover<'a> {
    fn new(paths: &'a Paths) -> Self {
        Self {
            paths,
            secrets: JsonFile::at(&paths.secrets_path, SECRETS_FILE),
            state: JsonFile::at(&paths.state_path, STATE_FILE),
        }
    }

    fn old(&self, name: &str) -> PathBuf {
        self.paths.data_dir.join(name)
    }

    fn recorded(&self, name: &str) -> bool {
        self.state
            .read_at::<Option<Value>>(&[MIGRATED, name])
            .is_some()
    }

    fn record(&self, name: &str) -> std::io::Result<()> {
        let at = rb_schema::time::rfc3339_now();
        self.state
            .change_at(&[MIGRATED, name], |slot: &mut Option<String>| {
                slot.get_or_insert(at);
            })
    }

    /// Run `copy` on the old file `name` unless it is recorded or missing.
    /// `copy` returns whether it copied, and a copy is recorded.
    fn once(
        &self,
        name: &str,
        copy: impl FnOnce(&Self, Value) -> std::io::Result<bool>,
    ) -> std::io::Result<bool> {
        if self.recorded(name) {
            return Ok(false);
        }
        let Some(old) = read_json(&self.old(name)) else {
            return Ok(false);
        };
        if !copy(self, old)? {
            return Ok(false);
        }
        self.record(name)?;
        Ok(true)
    }

    /// `credentials.json` of the earlier layout: `{ "keys": { provider: key } }`.
    fn old_api_keys(&self, old: Value) -> std::io::Result<bool> {
        let Some(Value::Object(keys)) = old.get("keys") else {
            return Ok(true);
        };
        self.secrets.change_at(
            &[CRED_PROVIDERS],
            |providers: &mut BTreeMap<String, Value>| {
                for (name, key) in keys {
                    if key.is_string() {
                        providers
                            .entry(name.clone())
                            .or_insert_with(|| json!({ "type": "api_key", "key": key }));
                    }
                }
            },
        )?;
        Ok(true)
    }

    /// `auth.json`: `{ "openai": { type, refresh, access, expires, accountId,
    /// idToken }, "login_id": ".." }`. The login goes to `openai-chatgpt`
    /// only: see the comment where it is written.
    fn auth(&self, old: Value) -> std::io::Result<bool> {
        let Some(openai) = old.get("openai").and_then(Value::as_object) else {
            return Ok(true);
        };
        let mut login: Map<String, Value> = openai.clone();
        login.insert("type".into(), "oauth".into());
        if let Some(id) = old.get("login_id").filter(|v| v.is_string()) {
            login.insert("login_id".into(), id.clone());
        }
        // Read it as the new shape would, so a record the new code could not
        // read is not copied as if it worked.
        let stored: rb_providers::stored::StoredCredential =
            serde_json::from_value(Value::Object(login))
                .map_err(|error| std::io::Error::other(format!("auth.json: {error}")))?;
        let login = serde_json::to_value(&stored).map_err(std::io::Error::other)?;
        // One refresh token in one slot. A refresh rotates it, so a copy in a
        // second slot would hold a spent token, and reusing a spent token may
        // revoke the whole family, the older build's login included.
        let target = AUTH_JSON_PROVIDER;
        self.secrets
            .change_at(&[CRED_PROVIDERS, target], |slot: &mut Option<Value>| {
                let expires = |login: &Value| login["expires"].as_u64().unwrap_or(0);
                match slot {
                    None => *slot = Some(login.clone()),
                    // The login that lasts longer is the newer one.
                    Some(have) if have["type"] == "oauth" && expires(&login) > expires(have) => {
                        *slot = Some(login.clone());
                    }
                    Some(_) => {}
                }
            })?;
        for name in oauth_registered(&self.state) {
            if name != target {
                tracing::info!(
                    target: "rustbucket::store",
                    provider = name,
                    "provider {name} signs in with OAuth and has no login; the ChatGPT login \
                     of auth.json is copied to {target} only, so {name} needs a new sign-in \
                     from /providers"
                );
            }
        }
        Ok(true)
    }

    /// `mcp-auth.json`: `{ url: credentials }`.
    fn mcp_auth(&self, old: Value) -> std::io::Result<bool> {
        let Value::Object(old) = old else {
            return Ok(true);
        };
        self.secrets
            .change_at(&[CRED_MCP], |mcp: &mut BTreeMap<String, Value>| {
                for (url, mut login) in old {
                    if let Value::Object(fields) = &mut login {
                        fields.insert("type".into(), "oauth".into());
                    }
                    mcp.entry(url).or_insert(login);
                }
            })?;
        Ok(true)
    }

    /// `providers.json`: `{ providers: { name: { auth } }, selection }`.
    fn providers(&self, old: Value) -> std::io::Result<bool> {
        if let Some(Value::Object(old)) = old.get(PROVIDERS).cloned() {
            self.state
                .change_at(&[PROVIDERS], |all: &mut BTreeMap<String, Value>| {
                    for (name, record) in old {
                        all.entry(name).or_insert(record);
                    }
                })?;
        }
        if let Some(selection) = old.get(SELECTION).filter(|v| v.is_object()).cloned() {
            self.state
                .change_at(&[SELECTION], |slot: &mut Option<Value>| {
                    slot.get_or_insert(selection);
                })?;
        }
        Ok(true)
    }

    /// `trust.json`: `{ workspaces: { dir: record }, mcp_servers: { dir: { name: fingerprint } } }`.
    fn trust(&self, old: Value) -> std::io::Result<bool> {
        if let Some(Value::Object(workspaces)) = old.get("workspaces").cloned() {
            self.state
                .change_at(&[TRUST], |all: &mut BTreeMap<String, Value>| {
                    for (dir, record) in workspaces {
                        all.entry(dir).or_insert(record);
                    }
                })?;
        }
        if let Some(Value::Object(projects)) = old.get("mcp_servers").cloned() {
            for (dir, servers) in projects {
                let Value::Object(servers) = servers else {
                    continue;
                };
                let root = rb_tools::workspace::project_state_key(Path::new(&dir));
                let root = root.to_string_lossy();
                self.state.change_at(
                    &[PROJECTS, &root, PROJECT_MCP_SERVERS],
                    |all: &mut BTreeMap<String, Value>| {
                        for (name, fingerprint) in servers {
                            all.entry(name).or_insert(fingerprint);
                        }
                    },
                )?;
            }
        }
        Ok(true)
    }

    /// `grants.json`: `{ plugins: { root: { name, grants } } }`.
    fn grants(&self, old: Value) -> std::io::Result<bool> {
        if let Some(Value::Object(plugins)) = old.get("plugins").cloned() {
            self.state
                .change_at(&[GRANTS], |all: &mut BTreeMap<String, Value>| {
                    for (root, plugin) in plugins {
                        all.entry(root).or_insert(plugin);
                    }
                })?;
        }
        Ok(true)
    }

    /// `approvals/<hash>.json`: a list of permission rules for the session
    /// directory whose raw string hashes to `<hash>`. The file does not
    /// record that directory. A hash that matches a directory the state
    /// already knows (a trusted workspace, an MCP project) goes to that
    /// directory's project. Any other goes under `unknown:<hash>`, and the
    /// first session opened in a directory with that hash claims it
    /// ([`claim_unknown_rules`]). Each file is recorded by its own name.
    fn approvals(&self) -> Vec<(String, std::io::Result<bool>)> {
        let Ok(entries) = std::fs::read_dir(self.old("approvals")) else {
            return Vec::new();
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        files.sort();
        if files.is_empty() {
            return Vec::new();
        }
        let known = self.known_directories();
        files
            .into_iter()
            .map(|path| {
                let file = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let name = format!("approvals/{file}");
                let hash = path
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let result = self.once(&name, |mover, old| {
                    let Value::Array(rules) = old else {
                        tracing::warn!(
                            target: "rustbucket::store",
                            file = name,
                            "an approvals file is not a list of rules; it is skipped"
                        );
                        return Ok(false);
                    };
                    let key = match known.iter().find(|dir| legacy_approval_hash(dir) == hash) {
                        Some(dir) => rb_tools::workspace::project_state_key(Path::new(dir))
                            .to_string_lossy()
                            .into_owned(),
                        None => {
                            tracing::info!(
                                target: "rustbucket::store",
                                hash,
                                "an approvals file does not say which directory it is for; its \
                                 rules wait under projects.{UNKNOWN_PROJECT_PREFIX}<hash> until \
                                 a session opens there"
                            );
                            format!("{UNKNOWN_PROJECT_PREFIX}{hash}")
                        }
                    };
                    add_rules(&mover.state, &key, rules)?;
                    Ok(true)
                });
                (name, result)
            })
            .collect()
    }

    /// Directories the state names, as the strings sessions used.
    fn known_directories(&self) -> Vec<String> {
        let trust: BTreeMap<String, Value> = self.state.read_at(&[TRUST]);
        let projects: BTreeMap<String, Value> = self.state.read_at(&[PROJECTS]);
        trust.into_keys().chain(projects.into_keys()).collect()
    }

    /// A cache is copied to the cache dir unless one is there already. It is
    /// not parsed: it is only a cache.
    fn cache_file(&self, name: &str) -> std::io::Result<bool> {
        let old = self.old(name);
        if self.recorded(name) || !old.is_file() {
            return Ok(false);
        }
        let new = self.paths.cache_dir.join(name);
        if !new.exists() {
            std::fs::create_dir_all(&self.paths.cache_dir)?;
            std::fs::copy(&old, &new)?;
        }
        self.record(name)?;
        Ok(true)
    }
}

/// The providers `state.json` registers with the OAuth method.
fn oauth_registered(state: &JsonFile) -> Vec<String> {
    use rb_providers::registration::{PersistedAuth, RegistrationRecord};
    let records: BTreeMap<String, RegistrationRecord> =
        rb_store::decode_records(state.read_at(&[PROVIDERS]), PROVIDERS);
    records
        .into_iter()
        .filter(|(_, record)| record.auth == PersistedAuth::OAuth)
        .map(|(name, _)| name)
        .collect()
}

/// Add `rules` to the project `key`, skipping a rule it has with the same
/// matcher and effect.
fn add_rules(state: &JsonFile, key: &str, rules: Vec<Value>) -> std::io::Result<()> {
    state.change_at(
        &[PROJECTS, key, PROJECT_PERMISSION_RULES],
        |have: &mut Vec<Value>| {
            for rule in rules {
                let same = |other: &Value| {
                    other.get("matcher") == rule.get("matcher")
                        && other.get("effect") == rule.get("effect")
                };
                if !have.iter().any(same) {
                    have.push(rule);
                }
            }
        },
    )
}

/// Move the rules a move kept under `unknown:<hash of cwd>` into the project
/// `root`, now that a session has told which directory the hash was of.
/// Returns whether there were any.
pub fn claim_unknown_rules(state_path: &Path, cwd: &str, root: &str) -> bool {
    let key = format!("{UNKNOWN_PROJECT_PREFIX}{}", legacy_approval_hash(cwd));
    let state = JsonFile::at(state_path, STATE_FILE);
    let waiting: Vec<Value> = state.read_at(&[PROJECTS, &key, PROJECT_PERMISSION_RULES]);
    if waiting.is_empty() {
        return false;
    }
    let claimed = add_rules(&state, root, waiting)
        .and_then(|()| state.change_at(&[PROJECTS, &key], |gone: &mut Option<Value>| *gone = None));
    match claimed {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(target: "rustbucket::store", %error, "could not claim the old approvals");
            false
        }
    }
}

fn read_json(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str(&text) {
        Ok(value) => Some(value),
        Err(error) => {
            tracing::warn!(
                target: "rustbucket::store",
                path = %path.display(),
                %error,
                "an old data file does not parse; it stays where it is"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests;
