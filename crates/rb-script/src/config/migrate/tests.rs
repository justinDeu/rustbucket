use super::*;
use rb_store::layout::{CRED_PROVIDERS, SECRETS_FILE, STATE_FILE};
use rb_testing::TestDir;
use std::os::unix::fs::PermissionsExt;

struct Fixture {
    _dir: TestDir,
    paths: Paths,
}

impl Fixture {
    fn new() -> Self {
        let dir = TestDir::new();
        let paths = Paths::new(dir.path().join("data"), dir.path().join("config"));
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        Self { _dir: dir, paths }
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.paths.data_dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn data(&self, name: &str) -> PathBuf {
        self.paths.data_dir.join(name)
    }

    fn credentials(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(&self.paths.secrets_path).unwrap()).unwrap()
    }

    /// Every file of the data dir with its bytes, below `approvals/` too,
    /// but for the two new files and their locks.
    fn old_files(&self) -> BTreeMap<String, Vec<u8>> {
        let mut all = BTreeMap::new();
        let mut dirs = vec![self.paths.data_dir.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let name = path
                    .strip_prefix(&self.paths.data_dir)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                if ![SECRETS_FILE, STATE_FILE].contains(&name.as_str())
                    && !name.ends_with(".lock")
                    && !name.starts_with("cache/")
                {
                    all.insert(name, std::fs::read(path).unwrap());
                }
            }
        }
        all
    }

    fn state_missing_or_unrecorded(&self, name: &str) -> bool {
        !self.paths.state_path.exists() || self.state()["migrated"].get(name).is_none()
    }

    fn state(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(&self.paths.state_path).unwrap()).unwrap()
    }
}

const AUTH_JSON: &str = r#"{
  "openai": {
    "type": "oauth",
    "refresh": "refresh-secret",
    "access": "access-secret",
    "expires": 1790000000,
    "accountId": "acct_1",
    "idToken": "id-secret"
  },
  "login_id": "flow-1"
}"#;

#[test]
fn the_chatgpt_login_is_copied_under_its_provider_name_and_the_original_stays() {
    let f = Fixture::new();
    f.write("auth.json", AUTH_JSON);
    assert_eq!(move_old_files(&f.paths), ["auth.json"]);

    let login = &f.credentials()["providers"]["openai-chatgpt"];
    assert_eq!(login["type"], "oauth");
    assert_eq!(login["access"], "access-secret");
    assert_eq!(login["refresh"], "refresh-secret");
    assert_eq!(login["expires"], 1790000000u64);
    assert_eq!(login["account_id"], "acct_1");
    assert_eq!(login["id_token"], "id-secret");
    assert_eq!(login["login_id"], "flow-1");

    assert_eq!(
        std::fs::read_to_string(f.data("auth.json")).unwrap(),
        AUTH_JSON,
        "the original is left byte for byte, where an older binary reads it"
    );
    let mode = std::fs::metadata(&f.paths.secrets_path)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn the_moved_login_is_one_the_oauth_store_reads() {
    let f = Fixture::new();
    f.write("auth.json", AUTH_JSON);
    move_old_files(&f.paths);
    let stored = rb_providers::stored::CredentialsFile::at(&f.paths.secrets_path)
        .oauth("openai-chatgpt")
        .expect("a login");
    assert_eq!(stored.refresh, "refresh-secret");
    assert_eq!(stored.account_id.as_deref(), Some("acct_1"));
}

#[test]
fn api_keys_of_the_old_credentials_file_become_typed_records() {
    let f = Fixture::new();
    let old = r#"{"keys":{"zai":"key-zai","zai-coding":"key-coding"}}"#;
    f.write("credentials.json", old);
    assert_eq!(move_old_files(&f.paths), ["credentials.json"]);

    let providers = &f.credentials()["providers"];
    assert_eq!(
        providers["zai"],
        json!({"type": "api_key", "key": "key-zai"})
    );
    assert_eq!(
        providers["zai-coding"],
        json!({"type": "api_key", "key": "key-coding"})
    );
    assert!(f.credentials().get("keys").is_none());
    assert_eq!(
        std::fs::read_to_string(f.data("credentials.json")).unwrap(),
        old,
        "the old file is not rewritten"
    );
}

#[test]
fn keys_and_the_login_end_up_in_the_same_file() {
    let f = Fixture::new();
    f.write("credentials.json", r#"{"keys":{"zai":"k"}}"#);
    f.write("auth.json", AUTH_JSON);
    move_old_files(&f.paths);
    let providers = &f.credentials()["providers"];
    assert_eq!(providers["zai"]["type"], "api_key");
    assert_eq!(providers["openai-chatgpt"]["type"], "oauth");
}

#[test]
fn mcp_logins_move_under_mcp_by_server_url() {
    let f = Fixture::new();
    f.write(
        "mcp-auth.json",
        r#"{"https://a/mcp":{"client_id":"c1","token_response":{"access_token":"t"}}}"#,
    );
    assert_eq!(move_old_files(&f.paths), ["mcp-auth.json"]);
    let login = &f.credentials()["mcp"]["https://a/mcp"];
    assert_eq!(login["type"], "oauth");
    assert_eq!(login["client_id"], "c1");
    assert!(f.data("mcp-auth.json").exists());
}

#[test]
fn registrations_and_the_selection_move_into_state() {
    let f = Fixture::new();
    f.write(
        "providers.json",
        r#"{"providers":{"zai":{"auth":{"method":"stored"}}},
            "selection":{"provider":"zai","model":"glm-5"}}"#,
    );
    assert_eq!(move_old_files(&f.paths), ["providers.json"]);
    let state = f.state();
    assert_eq!(state["providers"]["zai"]["auth"]["method"], "stored");
    assert_eq!(state["selection"]["model"], "glm-5");
    // The registration store reads what the move wrote. The selection moves
    // on to settings.json when the providers boot.
    let store = rb_providers::registration::RegistrationStore::load(
        &f.paths.state_path,
        &f.paths.settings_path(),
    );
    assert!(store.providers.contains_key("zai"));
}

#[test]
fn trust_records_and_project_server_approvals_move() {
    let f = Fixture::new();
    let project = f.paths.data_dir.join("proj");
    std::fs::create_dir_all(project.join(".rustbucket")).unwrap();
    std::fs::create_dir_all(project.join("sub")).unwrap();
    let old = json!({
        "workspaces": {"/w/app": {"hash": "h", "files": [".rustbucket/init.lua"], "trusted_at": "t"}},
        "mcp_servers": {project.join("sub").to_str().unwrap(): {"db": "stdio:db"}}
    });
    f.write("trust.json", &old.to_string());
    assert_eq!(move_old_files(&f.paths), ["trust.json"]);

    let state = f.state();
    assert_eq!(state["trust"]["/w/app"]["hash"], "h");
    // The approval was given from a subdirectory, so it lands on the project.
    assert_eq!(
        state["projects"][project.to_str().unwrap()]["mcp_servers"]["db"],
        "stdio:db"
    );
    let store = crate::config::trust::TrustStore::at(&f.paths.state_path);
    assert!(store.is_trusted(Path::new("/w/app"), "h"));
    assert!(store.mcp_server_approved(&project, "db", "stdio:db"));
}

#[test]
fn grant_answers_move_and_the_grant_store_reads_them() {
    let f = Fixture::new();
    f.write(
        "grants.json",
        r#"{"plugins":{"/u/plugins/x":{"name":"x","grants":[
            {"grant":"wake","approved":true,"manifest_hash":"m","version":"1","at":"t"}]}}}"#,
    );
    assert_eq!(move_old_files(&f.paths), ["grants.json"]);
    let store = crate::config::grants::GrantStore::at(&f.paths.state_path);
    assert_eq!(store.list().len(), 1);
    assert_eq!(store.approvals().len(), 1);
}

#[test]
fn approvals_go_to_a_known_project_or_wait_under_their_hash() {
    let f = Fixture::new();
    let rule = |tool: &str| json!({"matcher": {"tool": tool}, "effect": "allow"});
    // One file is for a directory the state knows (a trusted workspace).
    f.write(
        "trust.json",
        r#"{"workspaces":{"/w/app":{"hash":"h","trusted_at":"t"}}}"#,
    );
    f.write(
        &format!("approvals/{}.json", legacy_approval_hash("/w/app")),
        &json!([rule("bash"), rule("bash"), rule("edit")]).to_string(),
    );
    // The other is for a directory nothing names.
    let stranger = legacy_approval_hash("/somewhere/else");
    f.write(
        &format!("approvals/{stranger}.json"),
        &json!([rule("write")]).to_string(),
    );
    let moved = move_old_files(&f.paths);
    assert!(
        moved
            .iter()
            .any(|name| name == &format!("approvals/{stranger}.json")),
        "{moved:?}"
    );

    let state = f.state();
    let known = state["projects"]["/w/app"]["permission_rules"]
        .as_array()
        .unwrap();
    assert_eq!(known.len(), 2, "the duplicate is dropped: {known:?}");
    let waiting = &state["projects"][format!("unknown:{stranger}")]["permission_rules"];
    assert_eq!(waiting.as_array().unwrap().len(), 1);
    assert!(f.data(&format!("approvals/{stranger}.json")).exists());

    // The first session in that directory claims the waiting rules.
    assert!(claim_unknown_rules(
        &f.paths.state_path,
        "/somewhere/else",
        "/somewhere"
    ));
    let state = f.state();
    assert!(
        state["projects"]
            .get(format!("unknown:{stranger}"))
            .is_none()
    );
    assert_eq!(
        state["projects"]["/somewhere"]["permission_rules"][0]["matcher"]["tool"],
        "write"
    );
    assert!(!claim_unknown_rules(
        &f.paths.state_path,
        "/somewhere/else",
        "/somewhere"
    ));
}

#[test]
fn the_caches_go_to_the_cache_dir() {
    let f = Fixture::new();
    f.write("registry.json", "{\"a\":1}");
    f.write("codex_models.json", "{}");
    let moved = move_old_files(&f.paths);
    assert_eq!(moved, ["registry.json", "codex_models.json"]);
    assert_eq!(
        std::fs::read_to_string(f.paths.cache_dir.join("registry.json")).unwrap(),
        "{\"a\":1}"
    );
    assert!(f.data("registry.json").exists(), "the old cache stays");
}

#[test]
fn a_second_run_copies_nothing_and_changes_nothing() {
    let f = Fixture::new();
    f.write("auth.json", AUTH_JSON);
    f.write(
        "providers.json",
        r#"{"providers":{"zai":{"auth":{"method":"stored"}}}}"#,
    );
    f.write(
        "trust.json",
        r#"{"workspaces":{"/w":{"hash":"h","trusted_at":"t"}}}"#,
    );
    f.write("grants.json", r#"{"plugins":{}}"#);
    assert_eq!(move_old_files(&f.paths).len(), 4);
    let (credentials, state) = (f.credentials(), f.state());
    assert!(move_old_files(&f.paths).is_empty());
    assert_eq!(f.credentials(), credentials);
    assert_eq!(f.state(), state);
}

#[test]
fn what_the_new_files_already_hold_wins_over_the_old_files() {
    let f = Fixture::new();
    // A command ran before the daemon and wrote the new files.
    let state = JsonFile::at(&f.paths.state_path, STATE_FILE);
    state
        .change_at(&[TRUST, "/w"], |slot: &mut Option<Value>| {
            *slot = Some(json!({"hash": "new", "trusted_at": "t2"}))
        })
        .unwrap();
    f.write(
        "trust.json",
        r#"{"workspaces":{"/w":{"hash":"old","trusted_at":"t1"}}}"#,
    );
    move_old_files(&f.paths);
    assert_eq!(f.state()["trust"]["/w"]["hash"], "new");
}

#[test]
fn an_old_file_that_does_not_parse_is_skipped_and_tried_again() {
    let f = Fixture::new();
    f.write("auth.json", "{ not json");
    assert!(move_old_files(&f.paths).is_empty());
    assert_eq!(
        std::fs::read_to_string(f.data("auth.json")).unwrap(),
        "{ not json"
    );
    assert!(f.state_missing_or_unrecorded("auth.json"));
    // Repaired, it is copied at the next start.
    f.write("auth.json", AUTH_JSON);
    assert_eq!(move_old_files(&f.paths), ["auth.json"]);
}

#[test]
fn a_fresh_data_dir_has_nothing_to_copy_and_gains_no_files() {
    let f = Fixture::new();
    assert!(move_old_files(&f.paths).is_empty());
    assert!(!f.paths.secrets_path.exists());
    assert!(!f.paths.state_path.exists());
}

/// The hash names the rules an approvals file kept for a directory. A change
/// of it would orphan every rule the move could not place, so it is pinned.
#[test]
fn the_legacy_approval_hash_is_pinned() {
    // SHA-256("/home/user/myproject")[..8 bytes]
    assert_eq!(
        legacy_approval_hash("/home/user/myproject"),
        "f227ecb49a49cd6d"
    );
    assert_eq!(legacy_approval_hash("default").len(), 16);
    assert_ne!(
        legacy_approval_hash("/home/user/myproject"),
        legacy_approval_hash("/home/user/other-project"),
    );
}

#[test]
fn the_move_changes_no_old_file() {
    let f = Fixture::new();
    f.write("auth.json", AUTH_JSON);
    f.write("credentials.json", r#"{"keys":{"zai":"k"}}"#);
    f.write("mcp-auth.json", r#"{"https://a/mcp":{"client_id":"c"}}"#);
    f.write(
        "providers.json",
        r#"{"providers":{"zai":{"auth":{"method":"stored"}}}}"#,
    );
    f.write("trust.json", r#"{"workspaces":{}}"#);
    f.write("grants.json", r#"{"plugins":{}}"#);
    f.write("approvals/abc.json", "[]");
    f.write("registry.json", "{}");
    let before = f.old_files();
    assert_eq!(before.len(), 8);
    assert!(!move_old_files(&f.paths).is_empty());
    assert_eq!(f.old_files(), before, "same names, same bytes");
}

#[test]
fn a_file_that_is_recorded_is_not_read_again_even_if_it_changed() {
    let f = Fixture::new();
    f.write(
        "trust.json",
        r#"{"workspaces":{"/w":{"hash":"a","trusted_at":"t"}}}"#,
    );
    f.write("credentials.json", r#"{"keys":{"zai":"first"}}"#);
    assert_eq!(move_old_files(&f.paths).len(), 2);
    assert!(f.state()["migrated"]["trust.json"].is_string());
    // An older binary writes to its files afterwards, and the owner revokes.
    f.write(
        "trust.json",
        r#"{"workspaces":{"/w2":{"hash":"b","trusted_at":"t"}}}"#,
    );
    f.write(
        "credentials.json",
        r#"{"keys":{"zai":"second","other":"x"}}"#,
    );
    JsonFile::at(&f.paths.state_path, STATE_FILE)
        .change_at(&[TRUST, "/w"], |slot: &mut Option<Value>| *slot = None)
        .unwrap();
    assert!(move_old_files(&f.paths).is_empty());
    assert!(f.state()["trust"].get("/w").is_none(), "the revoke stands");
    assert!(f.state()["trust"].get("/w2").is_none());
    let providers = &f.credentials()["providers"];
    assert_eq!(providers["zai"]["key"], "first");
    assert!(providers.get("other").is_none());
}

#[test]
fn an_old_binary_saving_keys_after_the_move_leaves_the_secrets_file_alone() {
    let f = Fixture::new();
    f.write("auth.json", AUTH_JSON);
    f.write("mcp-auth.json", r#"{"https://a/mcp":{"client_id":"c"}}"#);
    move_old_files(&f.paths);
    let secrets = std::fs::read(&f.paths.secrets_path).unwrap();
    // The old CredentialStore::save is a whole-file write of `{ keys }` to
    // credentials.json, with no lock.
    f.write(
        "credentials.json",
        r#"{"keys":{"zai":"pasted-in-old-build"}}"#,
    );
    assert_eq!(std::fs::read(&f.paths.secrets_path).unwrap(), secrets);
    assert_eq!(
        f.credentials()["providers"]["openai-chatgpt"]["type"],
        "oauth"
    );
    assert!(f.credentials()["mcp"].get("https://a/mcp").is_some());
}

#[test]
fn the_login_with_the_later_expiry_wins() {
    let f = Fixture::new();
    let login = |access: &str, expires: u64| json!({"type": "oauth", "access": access, "refresh": "r", "expires": expires});
    // A login already in the secrets file, newer than auth.json's.
    JsonFile::at(&f.paths.secrets_path, SECRETS_FILE)
        .change_at(
            &[CRED_PROVIDERS, "openai-chatgpt"],
            |slot: &mut Option<Value>| *slot = Some(login("newer", 1_900_000_000)),
        )
        .unwrap();
    f.write("auth.json", AUTH_JSON);
    move_old_files(&f.paths);
    assert_eq!(
        f.credentials()["providers"]["openai-chatgpt"]["access"],
        "newer"
    );

    // And one older than auth.json's is replaced by it.
    let g = Fixture::new();
    JsonFile::at(&g.paths.secrets_path, SECRETS_FILE)
        .change_at(
            &[CRED_PROVIDERS, "openai-chatgpt"],
            |slot: &mut Option<Value>| *slot = Some(login("older", 1_000)),
        )
        .unwrap();
    g.write("auth.json", AUTH_JSON);
    move_old_files(&g.paths);
    assert_eq!(
        g.credentials()["providers"]["openai-chatgpt"]["access"],
        "access-secret"
    );
}

#[test]
fn an_api_key_in_the_slot_is_not_replaced_by_the_old_login() {
    let f = Fixture::new();
    JsonFile::at(&f.paths.secrets_path, SECRETS_FILE)
        .change_at(
            &[CRED_PROVIDERS, "openai-chatgpt"],
            |slot: &mut Option<Value>| *slot = Some(json!({"type": "api_key", "key": "k"})),
        )
        .unwrap();
    f.write("auth.json", AUTH_JSON);
    move_old_files(&f.paths);
    assert_eq!(f.credentials()["providers"]["openai-chatgpt"]["key"], "k");
}

#[test]
fn the_login_is_copied_to_openai_chatgpt_only() {
    use rb_providers::registration::{PersistedAuth, RegistrationStore};
    let f = Fixture::new();
    // Registrations as the real writer serializes them.
    RegistrationStore::register(&f.paths.state_path, "my-chatgpt", PersistedAuth::OAuth).unwrap();
    RegistrationStore::register(&f.paths.state_path, "zai", PersistedAuth::Stored).unwrap();
    f.write("auth.json", AUTH_JSON);
    move_old_files(&f.paths);
    let providers = &f.credentials()["providers"];
    assert_eq!(providers["openai-chatgpt"]["access"], "access-secret");
    assert!(
        providers.get("my-chatgpt").is_none(),
        "one refresh token, one slot"
    );
    assert!(providers.get("zai").is_none());
}

#[test]
fn the_oauth_registrations_are_found_by_decoding_them() {
    use rb_providers::registration::{PersistedAuth, RegistrationStore};
    let f = Fixture::new();
    RegistrationStore::register(&f.paths.state_path, "a", PersistedAuth::OAuth).unwrap();
    RegistrationStore::register(&f.paths.state_path, "b", PersistedAuth::Stored).unwrap();
    RegistrationStore::register(
        &f.paths.state_path,
        "c",
        PersistedAuth::Env { var: "X".into() },
    )
    .unwrap();
    let state = JsonFile::at(&f.paths.state_path, STATE_FILE);
    assert_eq!(oauth_registered(&state), ["a"]);
}

#[test]
fn rb_trust_and_rb_grants_copy_only_trust_and_grants() {
    let f = Fixture::new();
    f.write("auth.json", AUTH_JSON);
    f.write(
        "providers.json",
        r#"{"providers":{"zai":{"auth":{"method":"stored"}}}}"#,
    );
    f.write(
        "trust.json",
        r#"{"workspaces":{"/w":{"hash":"h","trusted_at":"t"}}}"#,
    );
    f.write("grants.json", r#"{"plugins":{}}"#);
    f.write("approvals/abc.json", "[]");
    f.write("registry.json", "{}");
    let copied = move_old_files_in(&f.paths, Scope::TrustAndGrants);
    assert_eq!(copied, ["trust.json", "grants.json"]);
    assert!(!f.paths.secrets_path.exists(), "no login copied");
    assert!(f.state()["migrated"].get("auth.json").is_none());
    assert!(f.state()["migrated"].get("providers.json").is_none());
    // The daemon's start copies the rest.
    let rest = move_old_files(&f.paths);
    assert!(rest.contains(&"auth.json".to_string()), "{rest:?}");
    assert!(rest.contains(&"providers.json".to_string()));
    assert!(!rest.contains(&"trust.json".to_string()));
}

#[test]
fn old_approvals_for_a_directory_under_a_home_dot_rustbucket_stay_with_that_directory() {
    // The key rule is `project_state_key`; the move applies it to the
    // directories it knows. With HOME elsewhere the rule gives the project
    // root, so this checks the wiring on a directory with its own `.rustbucket`.
    let f = Fixture::new();
    let project = f.paths.data_dir.join("proj");
    std::fs::create_dir_all(project.join(".rustbucket")).unwrap();
    std::fs::create_dir_all(project.join("sub")).unwrap();
    let cwd = project.join("sub");
    let cwd = cwd.to_str().unwrap();
    f.write(
        "trust.json",
        &json!({"workspaces": {cwd: {"hash": "h", "trusted_at": "t"}}}).to_string(),
    );
    f.write(
        &format!("approvals/{}.json", legacy_approval_hash(cwd)),
        r#"[{"matcher":{"tool":"bash"},"effect":"allow"}]"#,
    );
    move_old_files(&f.paths);
    let state = f.state();
    assert_eq!(
        state["projects"][project.to_str().unwrap()]["permission_rules"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "{state}"
    );
}

#[test]
fn a_corrupt_old_credentials_file_is_skipped_and_the_secrets_file_is_unharmed() {
    let f = Fixture::new();
    f.write("auth.json", AUTH_JSON);
    f.write("credentials.json", "{ corrupt");
    let copied = move_old_files(&f.paths);
    assert_eq!(copied, ["auth.json"]);
    assert_eq!(
        f.credentials()["providers"]["openai-chatgpt"]["type"],
        "oauth"
    );
    assert_eq!(
        std::fs::read_to_string(f.data("credentials.json")).unwrap(),
        "{ corrupt"
    );
    assert!(f.state_missing_or_unrecorded("credentials.json"));
    assert!(f.old_files().keys().all(|name| !name.ends_with(".bad")));
}

#[test]
fn nothing_is_written_when_a_new_file_does_not_parse() {
    let f = Fixture::new();
    f.write("auth.json", AUTH_JSON);
    f.write("secrets.json", "{ broken by hand");
    assert!(move_old_files(&f.paths).is_empty());
    assert_eq!(
        std::fs::read_to_string(&f.paths.secrets_path).unwrap(),
        "{ broken by hand"
    );
    assert!(
        f.old_files().keys().all(|name| !name.ends_with(".bad")),
        "{:?}",
        f.old_files().keys()
    );
    assert!(!f.data("secrets.json.bad").exists());
    assert!(!f.paths.state_path.exists());
}

#[test]
fn two_runs_at_once_reach_one_result() {
    let f = Fixture::new();
    f.write("auth.json", AUTH_JSON);
    f.write("credentials.json", r#"{"keys":{"zai":"k"}}"#);
    f.write(
        "trust.json",
        r#"{"workspaces":{"/w":{"hash":"h","trusted_at":"t"}}}"#,
    );
    f.write("grants.json", r#"{"plugins":{}}"#);
    f.write(
        "approvals/abc.json",
        r#"[{"matcher":{"tool":"bash"},"effect":"allow"}]"#,
    );
    let runs: Vec<_> = (0..4)
        .map(|_| {
            let paths = f.paths.clone();
            std::thread::spawn(move || move_old_files(&paths))
        })
        .collect();
    for run in runs {
        run.join().unwrap();
    }
    let providers = &f.credentials()["providers"];
    assert_eq!(providers["openai-chatgpt"]["access"], "access-secret");
    assert_eq!(providers["zai"]["key"], "k");
    let state = f.state();
    assert_eq!(state["trust"]["/w"]["hash"], "h");
    let rules = state["projects"]["unknown:abc"]["permission_rules"]
        .as_array()
        .unwrap();
    assert_eq!(rules.len(), 1, "no rule twice: {state}");
    assert_eq!(state["migrated"].as_object().unwrap().len(), 5);
}
