//! Drive a daemon from another process: find or start it, connect, say
//! hello, send requests and read their replies and the sessions' streams.
//! The crate starts the program the caller names and prints nothing.

pub mod client;
pub mod daemon;
pub mod link;
pub mod reconnect;
#[doc(hidden)]
pub mod testing;
pub mod view;

/// Resolve a CLI resume target before any operation that takes ownership of
/// a session. An exact ID always wins. Never infer a title from prompt text.
pub fn resolve_resume(
    sessions: Vec<rb_ipc::SessionSummary>,
    target: &str,
) -> anyhow::Result<Option<rb_ipc::SessionSummary>> {
    if let Some(i) = sessions.iter().position(|s| s.id == target) {
        return Ok(sessions.into_iter().nth(i));
    }
    if uuid::Uuid::try_parse(target).is_ok() {
        return Ok(None);
    }
    // Titles are persisted with whitespace collapsed by the store.
    let target = target.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut matches = sessions
        .into_iter()
        .filter(|s| s.parent_id.is_none() && s.title.as_ref().is_some_and(|t| t.text == target));
    let Some(first) = matches.next() else {
        // A session absent from the index may still be openable by ID.
        return Ok(None);
    };
    if let Some(second) = matches.next() {
        let ids = [first, second]
            .into_iter()
            .chain(matches)
            .map(|s| s.id)
            .collect::<Vec<_>>();
        anyhow::bail!(
            "ambiguous session name {target:?}. Use --resume with one of these IDs: {}",
            ids.join(", ")
        );
    }
    Ok(Some(first))
}
