//! `rustbucket ps` and `rustbucket detach` against a real daemon: the live
//! sessions with their clients, and detaching one of them.

use crate::harness::{Env, Holder, Script};
use serde_json::{Value, json};

fn live(out: &crate::harness::Output) -> Vec<Value> {
    out.json().as_array().expect("a list").clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ps_says_nothing_is_live_without_a_daemon_and_starts_none() {
    let env = Env::new(Script::new().text("hi")).await;
    let out = env.rb(&["ps"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert_eq!(out.stdout, "No live sessions.\n");
    let out = env.rb(&["ps", "--json"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert!(live(&out).is_empty());
    assert!(
        !env.data_dir.join("rustbucket.sock").exists(),
        "no daemon was started"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ps_lists_a_live_session_with_its_clients_as_text_and_json() {
    let env = Env::new(Script::new().text("hi")).await;
    let daemon = env.serve().await;
    let (_owner, id) = Holder::open(&env, None).await;
    let mut viewer = Holder::connect_as(&env, Some("tui")).await;
    viewer
        .send(json!({"AttachSession": {"session_id": id}}))
        .await;
    viewer.until("AttachAccepted").await;

    let json = live(&env.rb(&["ps", "--json"]).await);
    assert_eq!(json.len(), 1, "{json:?}");
    assert_eq!(json[0]["id"], id);
    assert_eq!(json[0]["mode"], "regular");
    assert_eq!(json[0]["turn"], false);
    let clients = json[0]["clients"].as_array().expect("clients");
    assert_eq!(clients.len(), 2, "{clients:?}");
    assert_eq!(clients[0]["name"], "e2e");
    assert_eq!(clients[0]["owns_input"], true);
    assert_eq!(clients[1]["kind"], "tui");
    assert_eq!(clients[1]["owns_input"], false);

    let text = env.rb(&["ps"]).await;
    assert_eq!(text.code, Some(0), "stderr: {}", text.stderr);
    assert!(text.stdout.starts_with(&id[..8]), "{}", text.stdout);
    assert!(text.stdout.contains("  client "), "{}", text.stdout);
    assert_eq!(
        text.stdout
            .lines()
            .filter(|line| line.starts_with("  client "))
            .count(),
        2,
        "{}",
        text.stdout
    );
    assert!(text.stdout.contains("input"), "{}", text.stdout);

    // Only the directory the session runs in matches.
    let here = env.work_dir.to_string_lossy().into_owned();
    assert_eq!(
        live(&env.rb(&["ps", "--json", "--dir", &here]).await).len(),
        1
    );
    assert!(live(&env.rb(&["ps", "--json", "--dir", "/nowhere/at/all"]).await).is_empty());
    env.stop_with_clients(daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_tells_the_client_who_did_it_and_follows_the_lifetime_rule() {
    let env = Env::new(Script::new().text("hi")).await;
    let daemon = env.serve().await;
    let (mut owner, id) = Holder::open(&env, None).await;
    let mut viewer = Holder::connect_as(&env, Some("tui")).await;
    viewer
        .send(json!({"AttachSession": {"session_id": id}}))
        .await;
    viewer.until("AttachAccepted").await;
    let clients = live(&env.rb(&["ps", "--json"]).await)[0]["clients"].clone();
    let owner_id = clients[0]["id"].as_u64().expect("an id").to_string();
    let viewer_id = clients[1]["id"].as_u64().expect("an id").to_string();

    // A client the session has not is refused.
    let out = env.rb(&["detach", &id, "--client", "99999999"]).await;
    assert_ne!(out.code, Some(0));
    assert!(out.stderr.contains("has no client"), "{}", out.stderr);

    // The viewer is told, and the owner still holds the session.
    let out = env.rb(&["detach", &id[..8], "--client", &viewer_id]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert!(out.stdout.starts_with("detached "), "{}", out.stdout);
    let by = viewer.until("Detached").await;
    assert_eq!(by["session_id"], id);
    assert_eq!(by["by"]["name"], "rustbucket-cli");
    assert!(by["by"]["pid"].is_number());
    assert_eq!(
        live(&env.rb(&["ps", "--json"]).await)[0]["clients"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(owner.status(&id).await.0, "still live");

    // The command holds nothing, so detaching the last client ends it.
    let out = env.rb(&["detach", &id, "--client", &owner_id]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    owner.until("Detached").await;
    assert!(live(&env.rb(&["ps", "--json"]).await).is_empty());
    env.stop_with_clients(daemon).await;
}
