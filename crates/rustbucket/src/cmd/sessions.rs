//! `rustbucket sessions ls`, `rm` and `export`.
//!
//! All three work on the session files directly, so they run with no daemon
//! and never start one. When a daemon is running, `rm` asks it to do the
//! delete, because it may have the session open and knows whether a turn
//! runs in it.

use crate::cli::SessionsAction;
use anyhow::{Context, Result, anyhow, bail};
use rb_agent::session::export;
use rb_agent::session::index::{IndexEntry, SessionFilter};
use rb_agent::session::store::SessionStore;
use rb_agent::session::text::collapse;
use rb_client::client::DaemonClient;
use rb_engine::config::AppConfig;
use rb_ipc::{ClientRequest, ServerEvent};
use rb_schema::session::{ExportFormat, SessionTitle};
use serde::Serialize;
use std::path::Path;
use std::time::Duration;

/// How long `rm` waits for a daemon to answer.
const DAEMON_REPLY_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn run(config: &AppConfig, action: &SessionsAction) -> Result<()> {
    let store = config.paths.session_store();
    match action {
        SessionsAction::Ls {
            json,
            all,
            dir,
            query,
        } => {
            let filter = SessionFilter {
                text: query.clone(),
                ..SessionFilter::default()
            };
            let entries = select(store.search(&filter).await?, *all, dir.as_deref());
            let out = if *json {
                render_json(&entries)?
            } else {
                render_table(
                    &entries,
                    rb_agent::session::now_unix(),
                    std::env::var("HOME").ok(),
                )
            };
            print!("{out}");
            Ok(())
        }
        SessionsAction::Rm { ids } => {
            let mut failures = 0;
            for typed in ids {
                match remove_one(config, &store, typed).await {
                    Ok(line) => println!("{line}"),
                    Err(e) => {
                        eprintln!("{typed}: {e}");
                        failures += 1;
                    }
                }
            }
            if failures > 0 {
                bail!("{failures} of {} sessions were not deleted", ids.len());
            }
            Ok(())
        }
        SessionsAction::Export { id, format, output } => {
            let written =
                export_one(config, &store, id, (*format).into(), output.as_deref()).await?;
            if let Some(path) = written {
                println!("{}", path.display());
            }
            Ok(())
        }
    }
}

/// Write one session. Returns the file written, or `None` when the export
/// went to standard output.
async fn export_one(
    config: &AppConfig,
    store: &SessionStore,
    typed: &str,
    format: ExportFormat,
    output: Option<&str>,
) -> Result<Option<std::path::PathBuf>> {
    let entry = store.resolve(typed).await?;
    // Read without taking the session's lock: a daemon may be writing it.
    let record = store.peek(&entry.id).await?;
    let text = match format {
        ExportFormat::Jsonl => export::to_jsonl(&record),
        ExportFormat::Markdown => rb_engine::export::render_markdown(
            &crate::run::bundled_plugins(),
            Some(&config.paths.config_dir),
            &record,
        )?,
    };
    if output == Some("-") {
        print!("{text}");
        return Ok(None);
    }
    // A path typed in a shell means the shell's directory. The session's
    // working directory is the base for a path that came over IPC.
    let output = output.map(shell_path).transpose()?;
    let path = export::write_export(
        &record,
        format,
        &config.paths.exports_dir,
        output.as_deref(),
        &text,
    )
    .await?;
    Ok(Some(path))
}

/// `path` made absolute against the shell's directory.
fn shell_path(path: &str) -> Result<String> {
    let absolute = std::path::absolute(path)
        .with_context(|| format!("cannot resolve the output path {path}"))?;
    Ok(absolute.to_string_lossy().into_owned())
}

/// The sessions `ls` shows: top-level sessions that have messages, or every
/// one with `all`, narrowed to one working directory with `dir`.
pub fn select(entries: Vec<IndexEntry>, all: bool, dir: Option<&Path>) -> Vec<IndexEntry> {
    // Entries hold absolute paths, so `--dir .` has to become one.
    let dir = dir.map(|d| {
        let absolute = d
            .canonicalize()
            .or_else(|_| std::path::absolute(d))
            .unwrap_or_else(|_| d.to_path_buf());
        absolute.to_string_lossy().trim_end_matches('/').to_string()
    });
    entries
        .into_iter()
        .filter(|e| all || (e.parent_id.is_none() && e.message_count > 0))
        .filter(|e| {
            dir.as_deref().is_none_or(|d| {
                e.working_dir.as_deref().map(|w| w.trim_end_matches('/')) == Some(d)
            })
        })
        .collect()
}

/// The fields of `--json`. A separate type, so the index can change
/// without changing what scripts read.
#[derive(Serialize)]
struct JsonEntry<'a> {
    id: &'a str,
    title: Option<&'a SessionTitle>,
    /// The first user message on one line, cut to 200 characters.
    first_prompt: &'a str,
    preview: &'a str,
    message_count: usize,
    created_at: u64,
    updated_at: u64,
    working_dir: Option<&'a str>,
    provider_name: &'a str,
    model_name: &'a str,
    parent_id: Option<&'a str>,
    /// The session this one was forked from.
    forked_from: Option<&'a str>,
}

pub fn render_json(entries: &[IndexEntry]) -> Result<String> {
    let rows: Vec<JsonEntry<'_>> = entries
        .iter()
        .map(|e| JsonEntry {
            id: &e.id,
            title: e.title.as_ref(),
            first_prompt: &e.first_prompt,
            preview: &e.preview,
            message_count: e.message_count,
            created_at: e.created_at,
            updated_at: e.updated_at,
            working_dir: e.working_dir.as_deref(),
            provider_name: &e.provider_name,
            model_name: &e.model_name,
            parent_id: e.parent_id.as_deref(),
            forked_from: e.forked_from.as_deref(),
        })
        .collect();
    Ok(serde_json::to_string_pretty(&rows)? + "\n")
}

pub(crate) fn age(now: u64, then: u64) -> String {
    match now.saturating_sub(then) {
        s if s < 60 => "just now".to_string(),
        s if s < 3600 => format!("{}m ago", s / 60),
        s if s < 86_400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86_400),
    }
}

pub(crate) fn home_relative(path: &str, home: Option<&str>) -> String {
    match home {
        Some(home) if !home.is_empty() => match path.strip_prefix(home) {
            Some("") => "~".to_string(),
            Some(rest) if rest.starts_with('/') => format!("~{rest}"),
            _ => path.to_string(),
        },
        _ => path.to_string(),
    }
}

/// Cut `text` to `max` characters from the left, since the end of a path is
/// the part that tells projects apart.
pub(crate) fn keep_tail(text: &str, max: usize) -> String {
    let len = text.chars().count();
    if len <= max {
        return text.to_string();
    }
    let tail: String = text.chars().skip(len - (max - 1)).collect();
    format!("…{tail}")
}

pub fn render_table(entries: &[IndexEntry], now: u64, home: Option<String>) -> String {
    if entries.is_empty() {
        return "No sessions.\n".to_string();
    }
    let rows: Vec<[String; 5]> = entries
        .iter()
        .map(|e| {
            [
                e.id.chars().take(8).collect(),
                age(now, e.updated_at),
                e.message_count.to_string(),
                keep_tail(
                    &home_relative(e.working_dir.as_deref().unwrap_or("-"), home.as_deref()),
                    40,
                ),
                collapse(&e.display_title(), 60),
            ]
        })
        .collect();
    let header = ["ID", "UPDATED", "MSGS", "DIRECTORY", "TITLE"];
    let mut widths = header.map(str::len);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    for row in std::iter::once(header.map(str::to_string)).chain(rows) {
        let mut line = String::new();
        for (i, cell) in row.iter().enumerate() {
            let pad = widths[i] - cell.chars().count();
            if i == 2 {
                // Counts line up on the right.
                line.push_str(&" ".repeat(pad));
                line.push_str(cell);
            } else if i + 1 < row.len() {
                line.push_str(cell);
                line.push_str(&" ".repeat(pad));
            } else {
                line.push_str(cell);
            }
            if i + 1 < row.len() {
                line.push_str("  ");
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

async fn remove_one(config: &AppConfig, store: &SessionStore, typed: &str) -> Result<String> {
    let entry = store.resolve(typed).await?;
    let title = entry.display_title();
    let id = entry.id;
    let short: String = id.chars().take(8).collect();

    // A daemon that is up decides: it may have the session open.
    if config.socket_path.exists()
        && let Ok(client) =
            crate::run::connect_checked(&config.socket_path, rb_ipc::ClientKind::Client).await
    {
        delete_through_daemon(&client, &id).await?;
        return Ok(format!("deleted {short} ({title})"));
    }

    // The agents it spawned go with it.
    let mut family = store.descendants(&id).await?;
    family.push(id);
    // A session's directory holds its log, tool output and plan.
    for member in &family {
        store.delete(member).await?;
    }
    Ok(format!("deleted {short} ({title})"))
}

async fn delete_through_daemon(client: &DaemonClient, id: &str) -> Result<()> {
    client
        .send(ClientRequest::DeleteSession {
            session_id: id.to_string(),
        })
        .await?;
    let wait = async {
        while let Some(event) = client.next_event().await {
            match event {
                ServerEvent::SessionDeleted { session_id } if session_id == id => return Ok(()),
                ServerEvent::Error { message, .. } => return Err(anyhow!(message)),
                _ => {}
            }
        }
        Err(anyhow!("the daemon closed the connection"))
    };
    tokio::time::timeout(DAEMON_REPLY_TIMEOUT, wait)
        .await
        .map_err(|_| anyhow!("the daemon did not answer"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_agent::session::SessionRecord;
    use rb_schema::transcript::TranscriptMessage;

    fn entry(id: &str, title: &str, dir: &str, updated_at: u64) -> IndexEntry {
        let mut record = SessionRecord::new("p", "m", dir);
        record.id = id.to_string();
        record.updated_at = updated_at;
        record.messages.push(TranscriptMessage::user_text(title));
        record
            .messages
            .push(TranscriptMessage::assistant_text("done"));
        IndexEntry::from_record(&record, None, Default::default())
    }

    #[test]
    fn the_table_has_aligned_columns() {
        let entries = vec![
            entry(
                "0123456789abcdef",
                "Fix the flaky test",
                "/home/me/shop",
                10_000 - 7200,
            ),
            entry("fedcba9876543210", "Plan", "/srv/other", 10_000 - 30),
        ];
        let table = render_table(&entries, 10_000, Some("/home/me".to_string()));
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "ID        UPDATED   MSGS  DIRECTORY   TITLE");
        assert_eq!(
            lines[1],
            "01234567  2h ago       2  ~/shop      Fix the flaky test"
        );
        assert_eq!(lines[2], "fedcba98  just now     2  /srv/other  Plan");
        assert!(lines.iter().all(|l| !l.ends_with(' ')));
    }

    #[test]
    fn json_has_stable_field_names() {
        let entries = vec![entry("abc", "Hello there", "/w", 55)];
        let json: serde_json::Value =
            serde_json::from_str(&render_json(&entries).unwrap()).unwrap();
        let row = &json[0];
        assert_eq!(row["id"], "abc");
        assert_eq!(row["title"], serde_json::Value::Null);
        assert_eq!(row["first_prompt"], "Hello there");
        assert_eq!(row["preview"], "done");
        assert_eq!(row["message_count"], 2);
        assert_eq!(row["updated_at"], 55);
        assert_eq!(row["working_dir"], "/w");
        assert_eq!(row["parent_id"], serde_json::Value::Null);
        assert_eq!(row["forked_from"], serde_json::Value::Null);
        assert!(row.get("stamp").is_none());
        assert_eq!(render_json(&[]).unwrap().trim(), "[]");
    }

    #[test]
    fn json_carries_the_title_with_its_source() {
        let mut named = entry("abc", "Hello there", "/w", 55);
        named.title = Some(SessionTitle::auto("Greeting"));
        let json: serde_json::Value =
            serde_json::from_str(&render_json(&[named]).unwrap()).unwrap();
        assert_eq!(json[0]["title"]["text"], "Greeting");
        assert_eq!(json[0]["title"]["source"], "auto");
    }

    #[test]
    fn the_table_shows_the_title_before_the_first_prompt() {
        let mut named = entry("abcdefgh", "Hello there", "/w", 55);
        named.title = Some(SessionTitle::user("Release prep"));
        let table = render_table(
            &[named, entry("hgfedcba", "Plain one", "/w", 55)],
            100,
            None,
        );
        assert!(table.contains("Release prep"), "{table}");
        assert!(table.contains("Plain one"), "{table}");
        assert!(!table.contains("Hello there"), "{table}");
    }

    #[test]
    fn select_hides_children_and_empty_sessions_and_narrows_by_directory() {
        let mut child = entry("child", "sub task", "/w", 3);
        child.parent_id = Some("lead".to_string());
        let mut empty = entry("empty", "", "/w", 1);
        empty.message_count = 0;
        let entries = vec![
            entry("lead", "main", "/w", 4),
            child,
            entry("other", "elsewhere", "/x", 2),
            empty,
        ];
        let ids = |v: Vec<IndexEntry>| v.into_iter().map(|e| e.id).collect::<Vec<_>>();
        assert_eq!(
            ids(select(entries.clone(), false, None)),
            vec!["lead", "other"]
        );
        assert_eq!(
            ids(select(entries.clone(), true, None)),
            vec!["lead", "child", "other", "empty"]
        );
        assert_eq!(
            ids(select(entries.clone(), false, Some(Path::new("/w/")))),
            vec!["lead"]
        );
        assert_eq!(
            ids(select(entries, true, Some(Path::new("/w")))),
            vec!["lead", "child", "empty"]
        );
    }

    #[test]
    fn a_relative_dir_means_the_directory_it_names() {
        let here = std::env::current_dir().unwrap();
        let entries = vec![
            entry("here", "x", &here.to_string_lossy(), 2),
            entry("away", "y", "/somewhere/else", 1),
        ];
        let ids = |v: Vec<IndexEntry>| v.into_iter().map(|e| e.id).collect::<Vec<_>>();
        assert_eq!(
            ids(select(entries.clone(), false, Some(Path::new(".")))),
            vec!["here"]
        );
        assert_eq!(
            ids(select(entries, false, Some(Path::new("./")))),
            vec!["here"]
        );
    }

    #[test]
    fn a_long_directory_keeps_its_tail() {
        assert_eq!(keep_tail("/a/b/c", 40), "/a/b/c");
        let cut = keep_tail("/very/long/prefix/that/goes/on/and/on/to/the/project", 20);
        assert_eq!(cut.chars().count(), 20);
        assert!(
            cut.starts_with('…') && cut.ends_with("/the/project"),
            "{cut}"
        );
    }

    #[test]
    fn home_is_collapsed_only_on_a_path_boundary() {
        assert_eq!(home_relative("/home/me", Some("/home/me")), "~");
        assert_eq!(home_relative("/home/me/x", Some("/home/me")), "~/x");
        assert_eq!(
            home_relative("/home/media", Some("/home/me")),
            "/home/media"
        );
        assert_eq!(home_relative("/x", None), "/x");
    }
}
