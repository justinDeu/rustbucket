# Where a session lives on disk

Every file name a session directory may hold is listed here. The names are
spelled in `layout.rs`. An item that adds a file adds its line below and its
constant there.

```
<data>/sessions/
  .index.json                      listing cache, rebuilt from the logs when missing
  <workspace key>/                 one per working directory
    <session id>/                  one per session
      log.jsonl
      lock
      queue.json
      tool_outputs/
        <tool use id>.txt
        jobs/<job id>.log
      plan/
        plan.md
      blobs/
        <sha-256 hex>
      stopped_by_owner
      imported.json
      superseded.jsonl
```

`<data>` is `RUSTBUCKET_DATA_DIR`, or the state directory by default. The
sessions directory can be set apart from it (`Paths::sessions_dir`).

## The workspace key

The key names the working directory the session ran in. It is the canonical
path with every `/` as `_` and every byte that is not an ASCII letter, digit,
`.` or `-` as `%XX`. `/home/user/src/rustbucket` is `_home_user_src_rustbucket`.
`layout::workspace_from_key` turns a key back into the path.

- A session with no working directory is under the key `-`.
- A path whose key would pass 200 bytes keeps its first 160, then `~` and a
  hash of the whole path. That key cannot be turned back. The session's header
  holds the directory.
- A name that starts with `.` in `sessions/` is not a key. `.index.json` and
  its temp files are those.

A session is found by its id alone: the store looks in each workspace
directory for `<id>/log.jsonl`. A directory with no log is not a session.

## Files

| Name | What it is | Written by |
|---|---|---|
| `log.jsonl` | The session: an append-only log of JSON lines, one record per line. A header (`v` is `SESSION_FORMAT_VERSION`, the record minus its messages), then `msg`, `meta`, `title`, `mode`, `reset`, `entry`, `state`, `entries`, `owner_input`, `owner_inputs` and `spend` records. `mode` is the authoritative permission selection, independent of later stale `meta` saves. `entry`, `state` and `entries` hold what plugins keep in the session (`entries.rs`); a `spend` record is one row of the cost ledger, appended as the session books each response. Nothing is rewritten in place. A crash leaves at most a torn last line, which replay skips. See `log.rs`. | the store |
| `lock` | Held with a POSIX record lock (`fcntl` `F_SETLK`, owned by the process and never inherited across `fork`) by the one process that writes the session, from its first load or save until it closes the session, paired with an in-process registry that keeps two tasks of one daemon apart. Holds that process's pid, for the error a second writer gets. The kernel drops the lock when the process ends, so the file may stay behind and means nothing unlocked. A process that finds it held asks again for about 130 ms, then fails with `SessionLocked`, which names the holder. Reading takes no lock, and nothing else opens the file in a process that holds it: a record lock is dropped when the process closes any descriptor of the file. | the store |
| `queue.json` | The session's input queue: messages a client sent that wait for a turn (`Steer`, `Queue` and `Interrupt` deliveries), with the admission counter and the ids of the last 512 admitted messages, so a repeated `client_msg_id` is admitted once. Rewritten whole through a temporary file at every change, and only while the directory exists. A message leaves it after the log holds it. A message whose transcript id is in the log when the session loads is dropped: the daemon stopped between storing it and forgetting it. See `rb-engine`'s `turns/queue.rs`. | the engine |
| `tool_outputs/` | Tool output too long for the transcript, one `<tool use id>.txt` per call. The model reads it back with `read_file`, which may always read this directory. Background jobs log to `tool_outputs/jobs/<job id>.log`. | the tool executor, the job manager |
| `plan/plan.md` | The plan plan mode writes. The file tools may write this directory, which is why the plan has one to itself and the log and lock do not share it. Made on the first write of a plan. | the `write_file` tool, the `exit_plan` approval |
| `blobs/` | Binary content the transcript refers to by hash. A file is named by the lowercase hex SHA-256 of its bytes, so the same picture twice is one file. An image block names the copy the model is sent (downscaled when it was over the provider's limits) and, when there is one, the original, which is kept and never sent. Written whole to a temporary name and renamed into place, never rewritten. A fork links or copies the blobs its messages name into its own directory. See `blobs.rs` and `crates/rb-agent/src/images.rs`. | the engine (a client's upload, a tool's image), the fork |
| `stopped_by_owner` | An empty file in a child's directory: the user stopped its last run through a client (`CancelAgent`). A model's `agent_send` or `spawn` with `resume` refuses such a child, and the user's own resume clears the file as the next run starts. Written when the stop is asked for, so a close or a restart while the run winds down keeps it. | the engine (`spawn/mod.rs`) |
| `imported.json`, `imported.json.1`, ... | The single-file session (`<id>.json`) of the format before the log, when the session was converted. Kept for rollback. Nothing reads it. | the one-time move |
| `superseded.jsonl`, `superseded.jsonl.1`, ... | A log the one-time move set aside because a flat log of the same session turned up next to the directory's log: a daemon of the earlier version was still running and rewrote its flat file after the first move. The log with more messages stays `log.jsonl`, the other lands here. Nothing reads it. | the one-time move |

The index lives beside the workspace directories, not in a session
directory, because it covers all of them. It is derived data: each entry
remembers the size and mtime of the log it was built from, a listing rebuilds
the entries that differ, and a missing or damaged file costs time, not
correctness.

## Deleting

Deleting a session removes its directory, and with it everything above. The
workspace directory goes with its last session. Nothing that belongs to a
session lives outside its directory.

## The layout before this one

Version 2 of the format kept `sessions/<id>.jsonl` (or `sessions/<id>.json`
before the log), tool output in `<data>/tool_outputs/<id>/` and plans in
`<data>/plans/<id>/`. The first use of a store moves each session's pieces
into its directory, the log last, so an interrupted move finishes on the next
start. After it nothing reads the old names. A flat log found beside a
directory log (a daemon of the old version still writing) is settled by
message count, and the loser is kept as `superseded.jsonl`. A log whose header cannot be read
moves under the key `-`, where it is listed as unreadable.

Version 2 logs replay as they are: a `title` record without `source` was the
user's. Paths in old transcripts that name `tool_outputs/<id>/...` under the
data directory no longer exist.
