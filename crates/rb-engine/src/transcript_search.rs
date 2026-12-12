//! Search saved conversation text without indexing a second copy. The log
//! reader applies resets before matching so old prompts cannot return as hits.

use crate::Engine;
use anyhow::{Result, bail, ensure};
use rb_agent::session::store::{SearchLog, SessionStore};
use rb_agent::session::{layout, rewind, text};
use rb_ipc::{SearchCursor, SearchHit, ServerEvent};
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};

const MAX_SESSIONS: usize = 64;
const MAX_BYTES: u64 = 32 * 1024 * 1024;
const MAX_HITS: usize = 30;
const QUERY_CHARS: usize = 128;
// Bound memory across every connection, including searches whose clients
// have closed their windows. Do not queue work on behalf of a stale query.
static SCANS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

impl Engine {
    /// One page, newest sessions first. No session or turn locks are held
    /// while reading, including for a session currently running a tool.
    pub async fn search_sessions(
        &self,
        request_id: u64,
        query: &str,
        directory: Option<&str>,
        include_tools: bool,
        cursor: Option<SearchCursor>,
    ) -> Result<Vec<ServerEvent>> {
        let query = query.trim();
        ensure!(!query.is_empty(), "enter some text to search for");
        ensure!(
            query.chars().count() <= QUERY_CHARS,
            "search for at most {QUERY_CHARS} characters"
        );
        let permit = SCANS.try_acquire().map_err(|_| {
            anyhow::anyhow!("Two searches are already running. Try again when one finishes.")
        })?;
        self.store.ensure_dirs().await?;
        let directory = directory.map(str::to_owned);
        let store = self.store.clone();
        let needle = query.to_lowercase();
        let page = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let directory = directory.as_deref().map(layout::canonical_dir);
            let entries = store.logs_for_search(directory.as_deref())?;
            scan(&store, entries, &needle, include_tools, cursor)
        })
        .await??;
        Ok(vec![ServerEvent::SessionSearchResults {
            request_id,
            hits: page.hits,
            scanned: page.scanned,
            skipped: page.skipped,
            next: page.next,
        }])
    }
}

#[derive(Default)]
struct Page {
    hits: Vec<SearchHit>,
    scanned: usize,
    skipped: usize,
    next: Option<SearchCursor>,
}

fn scan(
    store: &SessionStore,
    entries: Vec<SearchLog>,
    needle: &str,
    include_tools: bool,
    mut cursor: Option<SearchCursor>,
) -> Result<Page> {
    let mut page = Page::default();
    let mut remaining = MAX_BYTES;
    let mut examined = 0;
    for entry in entries {
        if cursor.as_ref().is_some_and(|c| c.session_id != entry.id) {
            continue;
        }
        let resume = cursor.take().and_then(|c| c.message_id);
        let len = entry.stamp.len;
        if examined >= MAX_SESSIONS
            || page.hits.len() == MAX_HITS
            || (len <= MAX_BYTES && len > remaining)
        {
            page.next = Some(SearchCursor {
                session_id: entry.id,
                message_id: resume,
            });
            break;
        }
        examined += 1;
        if len > MAX_BYTES {
            page.skipped += 1;
            continue;
        }
        remaining -= len;
        let Ok(record) = store.peek_search_log(&entry) else {
            page.skipped += 1;
            continue;
        };
        if record.parent_id.is_some() || record.messages.is_empty() {
            continue;
        }
        page.scanned += 1;
        let title = text::display_title(record.title.as_ref(), &record.messages);
        let mut turn = record
            .messages
            .iter()
            .filter(|m| rewind::is_user_turn(m))
            .count();
        let mut seek = resume;
        for message in record.messages.iter().rev() {
            if seek.as_ref() == Some(&message.id) {
                seek = None;
            }
            if seek.is_none() {
                if page.hits.len() == MAX_HITS {
                    page.next = Some(SearchCursor {
                        session_id: entry.id,
                        message_id: Some(message.id.clone()),
                    });
                    return Ok(page);
                }
                if let Some((excerpt, tool)) = hit(message, needle, include_tools) {
                    page.hits.push(SearchHit {
                        session_id: entry.id.clone(),
                        title: title.clone(),
                        working_dir: record.working_dir.clone(),
                        turn,
                        role: if tool { Role::Tool } else { message.role },
                        message_id: message.id.clone(),
                        excerpt,
                    });
                }
            }
            if rewind::is_user_turn(message) {
                turn -= 1;
            }
        }
        ensure!(seek.is_none(), "the transcript changed, search again");
    }
    if cursor.is_some() {
        bail!("the list of sessions changed, search again");
    }
    Ok(page)
}

fn hit(message: &TranscriptMessage, needle: &str, tools: bool) -> Option<(String, bool)> {
    message.content.iter().find_map(|block| {
        let (body, tool) = match block {
            ContentBlock::Text { text } if matches!(message.role, Role::User | Role::Assistant) => {
                (text, false)
            }
            ContentBlock::Text { text } if tools && message.role == Role::Tool => (text, true),
            ContentBlock::ToolResult { output, .. } if tools => (output, true),
            ContentBlock::SkillInvocation { name, args, .. } if message.role == Role::User => {
                return excerpt(&format!("/{name} {args}"), needle).map(|s| (s, false));
            }
            _ => return None,
        };
        excerpt(body, needle).map(|s| (s, tool))
    })
}

#[cfg(test)]
mod tests;

// Case conversion can change byte and character counts. Locate the original
// character boundary before taking a small excerpt in its original spelling.
fn excerpt(body: &str, needle: &str) -> Option<String> {
    let offset = body.to_lowercase().find(needle)?;
    let mut bytes = 0;
    let start = body.char_indices().find_map(|(i, c)| {
        bytes += c.to_lowercase().map(char::len_utf8).sum::<usize>();
        (bytes > offset).then_some(i)
    })?;
    let left = body[..start]
        .char_indices()
        .rev()
        .nth(39)
        .map_or(0, |(i, _)| i);
    let right = body[start..]
        .char_indices()
        .nth(needle.chars().count() + 76)
        .map_or(body.len(), |(i, _)| start + i);
    let excerpt = text::collapse(&body[left..right], QUERY_CHARS + 120);
    Some(format!(
        "{}{}{}",
        if left > 0 { "…" } else { "" },
        excerpt,
        if right < body.len() { "…" } else { "" }
    ))
}
