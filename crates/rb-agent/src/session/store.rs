//! Session persistence. Each session has a directory,
//! `sessions/<workspace key>/<id>/`, and an append-only log in it,
//! `log.jsonl`, written by [`crate::session::log`]. A save appends only what
//! is new, so its cost does not grow with the transcript. `LAYOUT.md`
//! beside this module lists every file a session directory holds.
//!
//! A process that writes a session holds its lock file (see [`lock`]), so
//! two daemons on one data directory cannot interleave appends. Reading
//! takes no lock.
//!
//! Sessions written by earlier versions sit directly in `sessions/` as
//! `<id>.jsonl`, or as `<id>.json` before the log. The first use of a store
//! moves them into their directories, once (see [`migrate`]). Nothing reads
//! the old layout after that.
//!
//! Durability: ordinary appends can leave complete lines and a partial last
//! line on failure; load ignores a torn last line. `fsync` runs at most once
//! every `SYNC_EVERY` per session, not on every append. After a power loss the
//! log may lack the last few seconds. Rewinds instead sync a replacement log
//! before atomically renaming it, then sync the directory.

mod lock;
mod migrate;

pub use lock::SessionLocked;

use crate::session::SessionRecord;
use crate::session::entries::{EntryError, LiveSession, LiveSessions};
use crate::session::index::{self, IndexCache, IndexEntry, SessionFilter, Stamp};
use crate::session::layout::{self, LOG_FILE, TOOL_OUTPUT_DIR};
use crate::session::log::{self, Replayed};
use crate::session::text::collapse;
use anyhow::{Context, Result, anyhow, bail};
use lock::SessionLock;
use rb_schema::session::{PluginEntry, SessionTitle, TitleSource};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

/// How often an append may be followed by an `fsync`.
const SYNC_EVERY: Duration = Duration::from_secs(2);
/// Longest name a user can give a session, in characters.
pub const RENAME_MAX: usize = 200;

/// Whether `id` is safe to put in a file name. Session ids are UUIDs, and
/// ids arrive from the socket and the command line.
pub fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn check_id(id: &str) -> Result<()> {
    if is_valid_id(id) {
        Ok(())
    } else {
        bail!("invalid session id: {id:?}")
    }
}

/// Told each time the store opens a session's log to read it. A test hands
/// one in to count the opens a listing makes.
pub trait ReadProbe: Send + Sync {
    fn log_opened(&self, path: &Path);
}

/// Where the layout before the session directories kept what now lives in
/// them. Only the one-time move reads these.
#[derive(Clone, Debug, Default)]
pub struct LegacyDirs {
    /// `<data>/tool_outputs`, one directory per session.
    pub tool_outputs: Option<PathBuf>,
    /// `<data>/plans`, one directory per session.
    pub plans: Option<PathBuf>,
}

/// What the store knows about the log of one session it has read or
/// written: enough to append the difference on the next save.
struct Tracked {
    len: usize,
    /// Ids of the logged transcript at its first, middle and last position.
    /// A transcript that still has these where it had them is taken to be
    /// the same transcript with more at the end.
    probes: Vec<(usize, String)>,
    /// The record's meta without `updated_at`, which changes on every touch.
    meta: Value,
    title: Option<SessionTitle>,
    mode: Option<String>,
    /// The fingerprint of the logged prompt snapshot.
    prompt: Option<String>,
    /// How many user inputs the log holds and the id of the last, which
    /// stands in for the list: inputs only ever get added at the end.
    inputs: usize,
    last_input: Option<String>,
    /// How many spend rows the log holds. They only ever get added at the
    /// end, one per response the session books.
    spend: usize,
    needs_newline: bool,
    last_sync: Option<Instant>,
    /// Appended since the last `fsync`.
    unsynced: bool,
    /// The plugin entries the log held when it was read. Only what first
    /// reads a log looks at them, to tell the live list from the log's.
    entries: Vec<PluginEntry>,
}

impl Tracked {
    fn new(
        record: &SessionRecord,
        meta: Value,
        title: Option<SessionTitle>,
        needs_newline: bool,
        last_sync: Option<Instant>,
    ) -> Self {
        Self {
            len: record.messages.len(),
            probes: probe_positions(record.messages.len())
                .into_iter()
                .map(|at| (at, record.messages[at].id.clone()))
                .collect(),
            meta: comparable(meta),
            title,
            mode: record.permission_mode.clone(),
            prompt: record.prompt.as_ref().map(|p| p.fingerprint()),
            inputs: record.owner_inputs.len(),
            last_input: record.owner_inputs.last().map(|i| i.message_id.clone()),
            spend: record.spend.len(),
            needs_newline,
            last_sync,
            unsynced: false,
            entries: Vec::new(),
        }
    }

    fn of(record: &SessionRecord, needs_newline: bool, last_sync: Option<Instant>) -> Self {
        let meta = log::log_meta(record);
        Self::new(record, meta, record.title.clone(), needs_newline, last_sync)
    }

    fn from_replay(replayed: &Replayed) -> Self {
        Self::of(&replayed.record, replayed.needs_newline, None)
    }

    /// Whether `record`'s transcript is the logged one with more at the
    /// end. Ids at a few positions stand in for the content: a message
    /// edited in place under the same id would not be noticed, and nothing
    /// edits messages in place.
    fn is_prefix_of(&self, record: &SessionRecord) -> bool {
        record.messages.len() >= self.len
            && self
                .probes
                .iter()
                .all(|(at, id)| record.messages[*at].id == *id)
    }
}

/// Where in a transcript of `len` messages to sample ids.
fn probe_positions(len: usize) -> Vec<usize> {
    match len {
        0 => Vec::new(),
        n => {
            let mut at = vec![0, n / 2, n - 1];
            at.dedup();
            at
        }
    }
}

fn comparable(mut meta: Value) -> Value {
    if let Some(object) = meta.as_object_mut() {
        object.remove("updated_at");
        // The log keeps the user inputs in records of their own.
        object.remove("owner_inputs");
    }
    meta
}

/// What one session's slot guards.
#[derive(Default)]
struct State {
    tracked: Option<Tracked>,
    /// Held from the first load or save until [`SessionStore::release`], so
    /// the store is the session's only writer meanwhile.
    lock: Option<SessionLock>,
    /// The session's directory, for `flush`.
    dir: Option<PathBuf>,
}

type Slot = Arc<tokio::sync::Mutex<State>>;

#[derive(Default)]
struct Shared {
    /// One lock per session, so two saves of one session never interleave.
    slots: Mutex<HashMap<String, Slot>>,
    index: Mutex<IndexCache>,
    /// Where each session the store has met lives.
    places: Mutex<HashMap<String, PathBuf>>,
    /// The sessions directory exists and holds nothing in the old layout.
    ready: tokio::sync::OnceCell<()>,
    #[cfg(test)]
    rewind_fault: Mutex<Option<RewindFault>>,
    /// What plugins keep in each session this process writes, and where in
    /// its transcript the session is. Behind a plain lock so a plugin can
    /// read and write while a turn holds the session's record and the log
    /// is being appended to.
    live: Mutex<LiveSessions>,
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared").finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct SessionStore {
    sessions_dir: PathBuf,
    legacy: LegacyDirs,
    probe: Option<Arc<dyn ReadProbe>>,
    shared: Arc<Shared>,
}

impl std::fmt::Debug for SessionStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionStore")
            .field("sessions_dir", &self.sessions_dir)
            .finish_non_exhaustive()
    }
}

impl SessionStore {
    pub fn new(sessions_dir: PathBuf) -> Self {
        Self {
            sessions_dir,
            legacy: LegacyDirs::default(),
            probe: None,
            shared: Arc::new(Shared::default()),
        }
    }

    /// Name where the old layout kept tool output and plans, so the first
    /// use of the store moves them into their sessions' directories.
    pub fn with_legacy_dirs(mut self, legacy: LegacyDirs) -> Self {
        self.legacy = legacy;
        self
    }

    /// Have `probe` told of every log the store opens to read.
    pub fn with_probe(mut self, probe: Arc<dyn ReadProbe>) -> Self {
        self.probe = Some(probe);
        self
    }

    /// Make the sessions directory if needed and, the first time, move
    /// sessions left in the old layout into their directories. After the
    /// first success this is a cheap check. Every operation starts with it.
    pub async fn ensure_dirs(&self) -> Result<()> {
        self.shared
            .ready
            .get_or_try_init(|| async {
                tokio::fs::create_dir_all(&self.sessions_dir).await?;
                self.migrate_flat().await;
                anyhow::Ok(())
            })
            .await?;
        Ok(())
    }

    /// The directory of a session the store has met, or that is on disk. A
    /// session the store has not seen and that has no directory yet has
    /// none. A directory the store cannot look for reads as none: callers
    /// that must tell the two apart use [`SessionStore::session_dir_checked`].
    pub fn session_dir(&self, session_id: &str) -> Option<PathBuf> {
        self.session_dir_checked(session_id).unwrap_or_default()
    }

    /// [`SessionStore::session_dir`] that says when the store could not
    /// look: `Err` is a directory the store could not read, not a session
    /// that is gone. A caller that deletes on "no directory" must not act
    /// on an error.
    pub fn session_dir_checked(&self, session_id: &str) -> std::io::Result<Option<PathBuf>> {
        if !is_valid_id(session_id) {
            return Ok(None);
        }
        if let Some(dir) = self.shared.places.lock().unwrap().get(session_id) {
            return Ok(Some(dir.clone()));
        }
        let found = self.find_dir(session_id)?;
        if let Some(found) = &found {
            self.place_at(session_id, found);
        }
        Ok(found)
    }

    /// The directory `record` lives in, made known to the store. An
    /// existing session keeps the directory it has. A new one gets the
    /// directory of its working directory's workspace key. The directory is
    /// made by the first save.
    pub fn place(&self, record: &SessionRecord) -> PathBuf {
        if let Some(dir) = self.session_dir(&record.id) {
            return dir;
        }
        let key = layout::workspace_key(record.working_dir.as_deref());
        let dir = self.sessions_dir.join(key).join(&record.id);
        self.place_at(&record.id, &dir);
        dir
    }

    fn place_at(&self, session_id: &str, dir: &Path) {
        self.shared
            .places
            .lock()
            .unwrap()
            .insert(session_id.to_string(), dir.to_path_buf());
    }

    /// Look through the workspace directories for `session_id`. An error
    /// means the store's directory could not be read — the answer is not
    /// "no such session".
    fn find_dir(&self, session_id: &str) -> std::io::Result<Option<PathBuf>> {
        let mut keys: Vec<PathBuf> = std::fs::read_dir(&self.sessions_dir)?
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_str().is_some_and(layout::is_key_name))
            .map(|e| e.path())
            .collect();
        keys.sort();
        Ok(keys
            .into_iter()
            .map(|key| key.join(session_id))
            .find(|dir| dir.join(LOG_FILE).is_file()))
    }

    /// The log of a session. Where it would be for one the store has not
    /// met.
    pub fn log_path(&self, session_id: &str) -> PathBuf {
        self.dir_or_unplaced(session_id).join(LOG_FILE)
    }

    /// Where `session_id` keeps the input that waits for a turn.
    pub fn queue_path(&self, session_id: &str) -> PathBuf {
        self.dir_or_unplaced(session_id).join(layout::QUEUE_FILE)
    }

    /// Where `session_id` keeps its tool output, spilled when too long for
    /// the transcript, and its background jobs' logs.
    pub fn tool_output_dir(&self, session_id: &str) -> PathBuf {
        self.dir_or_unplaced(session_id).join(TOOL_OUTPUT_DIR)
    }

    /// Where `session_id` keeps its blobs: the images of its transcript,
    /// by hash. The directory is made by the first blob stored.
    pub fn blob_dir(&self, session_id: &str) -> PathBuf {
        self.dir_or_unplaced(session_id).join(layout::BLOBS_DIR)
    }

    /// [`SessionStore::blob_dir`] of a session that may not have been saved
    /// yet: it is placed first, so a blob stored now lands in the directory
    /// the first save will make and not in the one of unplaced sessions.
    pub fn blob_dir_of(&self, record: &SessionRecord) -> PathBuf {
        self.place(record).join(layout::BLOBS_DIR)
    }

    /// Where `session_id` keeps its plan: `plan/plan.md` in the session's
    /// directory. The file tools may use that `plan/` directory, so nothing
    /// else lives in it.
    pub fn plan_path(&self, session_id: &str) -> PathBuf {
        self.dir_or_unplaced(session_id)
            .join(layout::PLAN_DIR)
            .join(layout::PLAN_FILE)
    }

    /// A session nobody placed has no working directory to name its
    /// directory by, so it gets the no-workspace one. A session a client
    /// can ask about is saved first, which places it.
    fn dir_or_unplaced(&self, session_id: &str) -> PathBuf {
        self.session_dir(session_id).unwrap_or_else(|| {
            self.sessions_dir
                .join(layout::NO_WORKSPACE_KEY)
                .join(session_id)
        })
    }

    fn slot(&self, session_id: &str) -> Slot {
        self.shared
            .slots
            .lock()
            .unwrap()
            .entry(session_id.to_string())
            .or_default()
            .clone()
    }

    async fn read_log(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        if let Some(probe) = &self.probe {
            probe.log_opened(path);
        }
        tokio::fs::read(path).await
    }

    /// Write `record`: append what the log lacks. The first save of a
    /// session takes its lock, and fails when another process has it.
    pub async fn save(&self, record: &SessionRecord) -> Result<()> {
        check_id(&record.id)?;
        self.ensure_dirs().await?;
        let slot = self.slot(&record.id);
        let mut state = slot.lock().await;
        self.save_locked(&mut state, record, false, false).await
    }

    /// Persist and sync even inside the ordinary save's rate-limited window.
    pub async fn save_durable(&self, record: &SessionRecord) -> Result<()> {
        check_id(&record.id)?;
        self.ensure_dirs().await?;
        let slot = self.slot(&record.id);
        let mut state = slot.lock().await;
        self.save_locked(&mut state, record, false, false).await?;
        let path = self.place(record).join(LOG_FILE);
        tokio::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .await?
            .sync_all()
            .await?;
        tokio::fs::File::open(self.place(record))
            .await?
            .sync_all()
            .await?;
        if let Some(tracked) = state.tracked.as_mut() {
            tracked.last_sync = Some(Instant::now());
            tracked.unsynced = false;
        }
        Ok(())
    }

    /// Save a rewind and its mode by atomic log replacement. Errors before
    /// rename leave the log unchanged. Rename commits the rewind: a subsequent
    /// directory sync failure is warned about, not returned as a failed cut.
    /// Ordinary turn saves must not overwrite a concurrently selected mode.
    pub async fn save_with_mode(&self, record: &SessionRecord) -> Result<()> {
        check_id(&record.id)?;
        self.ensure_dirs().await?;
        let slot = self.slot(&record.id);
        let mut state = slot.lock().await;
        self.save_locked(&mut state, record, true, false).await
    }

    /// Durably replace message bodies while keeping their stable IDs and the
    /// independently selected permission mode. Ordinary saves remain append-only.
    pub async fn save_replacement(&self, record: &SessionRecord) -> Result<()> {
        check_id(&record.id)?;
        self.ensure_dirs().await?;
        let slot = self.slot(&record.id);
        let mut state = slot.lock().await;
        self.save_locked(&mut state, record, false, true).await?;
        let path = self.place(record).join(LOG_FILE);
        tokio::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .await?
            .sync_all()
            .await?;
        tokio::fs::File::open(self.place(record))
            .await?
            .sync_all()
            .await?;
        if let Some(tracked) = state.tracked.as_mut() {
            tracked.last_sync = Some(Instant::now());
            tracked.unsynced = false;
        }
        Ok(())
    }

    async fn save_locked(
        &self,
        state: &mut State,
        record: &SessionRecord,
        restore_mode: bool,
        replace_body: bool,
    ) -> Result<()> {
        let dir = self.place(record);
        let path = dir.join(LOG_FILE);
        if state.lock.is_none() {
            state.lock = Some(lock::acquire(&dir, &record.id).await?);
        }
        state.dir = Some(dir.clone());
        if state.tracked.is_none() {
            state.tracked = self.read_tracked(&path, &record.id).await?;
            if let Some(t) = state.tracked.as_mut() {
                self.live_from_log(record, std::mem::take(&mut t.entries));
            }
        }
        self.live_saw(record);
        let meta = log::log_meta(record);
        let at = record.updated_at;

        if let Some(t) = state.tracked.as_mut() {
            let meta_changed = comparable(meta.clone()) != t.meta;
            let mut body = String::new();
            if !replace_body && t.is_prefix_of(record) {
                for message in &record.messages[t.len..] {
                    log::push_message(&mut body, at, message);
                }
            } else {
                log::push_reset(&mut body, at, &record.messages);
            }
            if meta_changed {
                let mut meta = meta.clone();
                if let Some(object) = meta.as_object_mut() {
                    object.remove("owner_inputs");
                }
                log::push_meta(&mut body, &meta);
            }
            let inputs = &record.owner_inputs;
            let extends = inputs.len() >= t.inputs
                && (t.inputs == 0
                    || t.last_input.as_ref() == inputs.get(t.inputs - 1).map(|i| &i.message_id));
            if extends {
                for input in &inputs[t.inputs..] {
                    log::push_owner_input(&mut body, input);
                }
            } else {
                log::push_owner_inputs(&mut body, inputs);
            }
            // The ledger only grows at the end, one row per response the
            // session books, so the rows the log lacks are a suffix.
            if let Some(rows) = record.spend.get(t.spend..) {
                for spend in rows {
                    log::push_spend(&mut body, spend);
                }
            }
            if restore_mode && let Some(mode) = &record.permission_mode {
                log::push_mode(&mut body, mode);
            }
            if let Some(prompt) = &record.prompt
                && t.prompt.as_deref() != Some(prompt.fingerprint().as_str())
            {
                log::push_prompt(&mut body, prompt);
            }
            let plan = self.live_plan(&record.id);
            if let Some(plan) = &plan {
                body.push_str(&plan.body);
            }
            if body.is_empty() {
                return Ok(());
            }
            if t.needs_newline {
                body.insert(0, '\n');
            }
            let sync = restore_mode || t.last_sync.is_none_or(|at| at.elapsed() >= SYNC_EVERY);
            let written = if restore_mode {
                async {
                    let mut bytes = self.read_log(&path).await?;
                    bytes.extend_from_slice(body.as_bytes());
                    #[cfg(test)]
                    let fault = self.shared.rewind_fault.lock().unwrap().take();
                    replace_rewind(
                        &path,
                        &bytes,
                        #[cfg(test)]
                        fault,
                    )
                    .await
                }
                .await
            } else {
                append(&path, body.as_bytes(), sync).await
            };
            match written {
                Ok(stamp) => {
                    let last_sync = if sync {
                        Some(Instant::now())
                    } else {
                        t.last_sync
                    };
                    let title = t.title.clone();
                    let mode = if restore_mode {
                        record.permission_mode.clone()
                    } else {
                        t.mode.clone()
                    };
                    *t = Tracked::new(record, meta, title.clone(), false, last_sync);
                    t.mode = mode;
                    t.unsynced = !sync;
                    if let Some(plan) = &plan {
                        self.live_committed(&record.id, plan);
                    }
                    self.index_put(IndexEntry::from_record(record, title.as_ref(), stamp));
                    return Ok(());
                }
                // The log was removed under us: write it afresh below.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => state.tracked = None,
                Err(e) => {
                    // An ordinary append may have partially landed. Re-read
                    // before retrying; a failed replacement left the old log.
                    state.tracked = None;
                    return Err(e).with_context(|| format!("save {}", path.display()));
                }
            }
        }

        // No log yet, or it was removed. The directory may have been removed
        // with it, and with it the lock file this process holds.
        if !dir.join(layout::LOCK_FILE).exists() {
            state.lock = None;
            state.lock = Some(lock::acquire(&dir, &record.id).await?);
        }
        // The list as it is now goes in the log. What a plugin writes while
        // the file is written is not in it, and stays owed.
        let plan = self.live_whole_plan(record);
        let body = new_log_with(record, &plan.body);
        let written = if restore_mode {
            #[cfg(test)]
            let fault = self.shared.rewind_fault.lock().unwrap().take();
            replace_rewind(
                &path,
                body.as_bytes(),
                #[cfg(test)]
                fault,
            )
            .await
        } else {
            write_new(&path, body.as_bytes()).await
        };
        let stamp = written.with_context(|| format!("write {}", path.display()))?;
        self.live_committed(&record.id, &plan);
        state.tracked = Some(Tracked::of(record, false, Some(Instant::now())));
        self.index_put(IndexEntry::from_record(
            record,
            record.title.as_ref(),
            stamp,
        ));
        Ok(())
    }

    /// The session's live state exists, from the log it was just read from.
    /// A state made before the log was read, by a plugin that wrote first,
    /// keeps its list unless it is empty.
    fn live_from_log(&self, record: &SessionRecord, logged: Vec<PluginEntry>) {
        let mut live = self.shared.live.lock().unwrap();
        match live.get_mut(&record.id) {
            Some(known) => known.resync(logged),
            None => live.insert(
                &record.id,
                LiveSession::logged(logged, record.messages.len(), record.parent_id.clone()),
            ),
        }
    }

    /// Note where `record`'s transcript is, making the session's live state
    /// when it has none: from the record's own list, which is what a fork
    /// carries.
    fn live_saw(&self, record: &SessionRecord) {
        self.shared.live.lock().unwrap().saw(
            &record.id,
            || {
                LiveSession::unlogged(
                    record.entries.clone(),
                    record.messages.len(),
                    record.parent_id.clone(),
                )
            },
            record.messages.len(),
            record.parent_id.as_deref(),
        );
    }

    fn live_plan(&self, session_id: &str) -> Option<crate::session::entries::Plan> {
        self.shared.live.lock().unwrap().get(session_id)?.plan()
    }

    fn live_committed(&self, session_id: &str, plan: &crate::session::entries::Plan) {
        if let Some(live) = self.shared.live.lock().unwrap().get_mut(session_id) {
            live.committed(plan);
        }
    }

    /// What a new log is written with for the plugins' entries: the live
    /// list, or the record's own when the session has none.
    fn live_whole_plan(&self, record: &SessionRecord) -> crate::session::entries::Plan {
        match self.shared.live.lock().unwrap().get(&record.id) {
            Some(live) => live.whole_plan(),
            None => LiveSession::unlogged(record.entries.clone(), 0, None).whole_plan(),
        }
    }

    /// Read or change what plugins keep in `session_id`. The state is made
    /// when the session has none, for a session nothing has saved yet: its
    /// entries are written with its first save. A session that was released
    /// is refused, because nothing would write what a late handler put
    /// there. Never blocks on a save in progress, so a plugin may call it
    /// while a turn holds the record.
    pub fn with_entries<R>(
        &self,
        session_id: &str,
        f: impl FnOnce(&mut LiveSession) -> R,
    ) -> Result<R, EntryError> {
        let mut live = self.shared.live.lock().unwrap();
        Ok(f(live.writable(session_id)?))
    }

    /// [`Self::with_entries`] for a change that can fail on its own.
    pub fn edit_entries<R>(
        &self,
        session_id: &str,
        f: impl FnOnce(&mut LiveSession) -> Result<R, EntryError>,
    ) -> Result<R, EntryError> {
        self.with_entries(session_id, f)?
    }

    /// The plugin entries and the message count of `session_id`, to put back
    /// with [`Self::restore_entries`] when a change that cut them fails.
    pub fn entries_snapshot(&self, session_id: &str) -> (Vec<PluginEntry>, usize) {
        match self.shared.live.lock().unwrap().get(session_id) {
            Some(live) => (live.entries().to_vec(), live.messages()),
            None => (Vec::new(), 0),
        }
    }

    /// Put back what [`Self::entries_snapshot`] took.
    pub fn restore_entries(&self, session_id: &str, snapshot: (Vec<PluginEntry>, usize)) {
        let _ = self.with_entries(session_id, |live| live.restore(snapshot.0, snapshot.1));
    }

    /// The plugin entries of `session_id` as they are now.
    pub fn entries(&self, session_id: &str) -> Vec<PluginEntry> {
        self.shared
            .live
            .lock()
            .unwrap()
            .get(session_id)
            .map(|live| live.entries().to_vec())
            .unwrap_or_default()
    }

    /// Add an entry for `plugin` to `session_id`, after the last message.
    pub fn append_entry(
        &self,
        session_id: &str,
        plugin: &str,
        kind: &str,
        data: Value,
    ) -> Result<(), EntryError> {
        self.edit_entries(session_id, |live| live.append(plugin, kind, data))
    }

    /// The top-level session of the tree `session_id` belongs to: itself
    /// when it has no parent the store knows of. A child keeps its link
    /// after it is released, until its root is.
    pub fn root_session(&self, session_id: &str) -> String {
        self.shared.live.lock().unwrap().root(session_id)
    }

    /// Cut the session's plugin entries back to a transcript of `keep`
    /// messages: what was written after the cut goes. A rewind calls this
    /// once the cut transcript is saved.
    pub fn truncate_entries(&self, session_id: &str, keep: usize) {
        let _ = self.with_entries(session_id, |live| live.truncate(keep));
    }

    /// Write the plugin entries the log lacks. A plugin's write waits for the
    /// next save of its session or for this, which the host calls soon after
    /// the write.
    pub async fn flush_entries(&self, session_id: &str) -> Result<()> {
        let slot = self.shared.slots.lock().unwrap().get(session_id).cloned();
        let Some(slot) = slot else {
            return Ok(());
        };
        let mut state = slot.lock().await;
        self.flush_entries_locked(&mut state, session_id).await
    }

    /// Persist live entries without acquiring the active turn's SessionRecord lock.
    /// Unlike best-effort flushing, an unwritable/uninitialized log is an error.
    pub async fn flush_entries_durable(&self, session_id: &str) -> Result<()> {
        let slot = self
            .shared
            .slots
            .lock()
            .unwrap()
            .get(session_id)
            .cloned()
            .ok_or_else(|| anyhow!("no writable session log: {session_id}"))?;
        let mut state = slot.lock().await;
        let dir = state
            .dir
            .clone()
            .filter(|_| state.lock.is_some())
            .ok_or_else(|| anyhow!("no writable session log: {session_id}"))?;
        self.flush_entries_locked(&mut state, session_id).await?;
        anyhow::ensure!(
            state.tracked.is_some(),
            "no tracked session log: {session_id}"
        );
        tokio::fs::File::open(dir.join(LOG_FILE))
            .await?
            .sync_all()
            .await?;
        tokio::fs::File::open(&dir).await?.sync_all().await?;
        if let Some(parent) = dir.parent() {
            tokio::fs::File::open(parent).await?.sync_all().await?;
        }
        tokio::fs::File::open(&self.sessions_dir)
            .await?
            .sync_all()
            .await?;
        if let Some(t) = state.tracked.as_mut() {
            t.unsynced = false;
            t.last_sync = Some(Instant::now());
        }
        Ok(())
    }

    async fn flush_entries_locked(&self, state: &mut State, session_id: &str) -> Result<()> {
        let Some(dir) = state.dir.clone().filter(|_| state.lock.is_some()) else {
            // Not a session this process writes, or nothing is written to it
            // yet: its first save writes the entries with the log.
            return Ok(());
        };
        if state.tracked.is_none() {
            // A failed append left what the log holds unknown. Read it, and
            // see what of the live list it has.
            state.tracked = self.read_tracked(&dir.join(LOG_FILE), session_id).await?;
            if let Some(t) = state.tracked.as_mut() {
                let logged = std::mem::take(&mut t.entries);
                if let Some(live) = self.shared.live.lock().unwrap().get_mut(session_id) {
                    live.resync(logged);
                }
            }
        }
        let Some(t) = state.tracked.as_mut() else {
            return Ok(());
        };
        let Some(plan) = self.live_plan(session_id) else {
            return Ok(());
        };
        let mut body = plan.body.clone();
        if t.needs_newline {
            body.insert(0, '\n');
        }
        let path = dir.join(LOG_FILE);
        match append(&path, body.as_bytes(), false).await {
            Ok(stamp) => {
                t.needs_newline = false;
                t.unsynced = true;
                self.live_committed(session_id, &plan);
                let mut cache = self.shared.index.lock().unwrap();
                if let Some(entry) = cache.entries.get_mut(session_id) {
                    entry.stamp = stamp;
                    cache.dirty = true;
                }
                Ok(())
            }
            Err(e) => {
                state.tracked = None;
                Err(e).with_context(|| format!("append to {}", path.display()))
            }
        }
    }

    /// Read a session and start tracking its log, so the next `save`
    /// appends to it. Takes the session's lock, and fails when another
    /// process has it.
    pub async fn load(&self, session_id: &str) -> Result<SessionRecord> {
        check_id(session_id)?;
        self.ensure_dirs().await?;
        let dir = self
            .session_dir(session_id)
            .ok_or_else(|| anyhow!("no such session: {session_id}"))?;
        let slot = self.slot(session_id);
        let mut state = slot.lock().await;
        // Held only once the log has read, so a broken session does not
        // stay locked.
        let taken = match state.lock {
            Some(_) => None,
            None => Some(lock::acquire(&dir, session_id).await?),
        };
        let (record, tracked) = self.read(session_id, &dir).await?;
        if let Some(taken) = taken {
            state.lock = Some(taken);
        }
        state.tracked = Some(tracked);
        state.dir = Some(dir);
        self.shared.live.lock().unwrap().insert(
            session_id,
            LiveSession::logged(
                record.entries.clone(),
                record.messages.len(),
                record.parent_id.clone(),
            ),
        );
        Ok(record)
    }

    /// Read a session without tracking or locking it. For readers that will
    /// not save, such as an export.
    pub async fn peek(&self, session_id: &str) -> Result<SessionRecord> {
        check_id(session_id)?;
        self.ensure_dirs().await?;
        let dir = self
            .session_dir(session_id)
            .ok_or_else(|| anyhow!("no such session: {session_id}"))?;
        Ok(self.read(session_id, &dir).await?.0)
    }

    /// Discover logs by metadata alone, in a blocking worker. The normal
    /// session list repairs a cold or stale index by reading entire logs,
    /// which would bypass a transcript search's page budget.
    pub fn logs_for_search(&self, directory: Option<&str>) -> Result<Vec<SearchLog>> {
        let workspace =
            directory.map(|dir| self.sessions_dir.join(layout::workspace_key(Some(dir))));
        let mut logs: Vec<_> = scan(&self.sessions_dir)?
            .into_iter()
            .filter(|(_, file)| {
                workspace
                    .as_ref()
                    .is_none_or(|root| file.dir.parent() == Some(root.as_path()))
            })
            .map(|(id, file)| SearchLog {
                id,
                stamp: file.stamp,
                path: file.dir.join(LOG_FILE),
            })
            .collect();
        logs.sort_unstable_by(|a, b| {
            b.stamp
                .mtime_ns
                .cmp(&a.stamp.mtime_ns)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(logs)
    }

    /// A lock-free peek at a discovered log from a blocking worker. Read at
    /// most the bytes the caller budgeted, even if a turn is still appending.
    /// Reject a changed log instead of searching a prefix of a replacement.
    pub fn peek_search_log(&self, entry: &SearchLog) -> Result<SessionRecord> {
        use std::io::Read;
        if let Some(probe) = &self.probe {
            probe.log_opened(&entry.path);
        }
        let file = std::fs::File::open(&entry.path)?;
        if Stamp::of(&file.metadata()?) != entry.stamp {
            bail!("the session changed");
        }
        let mut bytes = Vec::new();
        file.take(entry.stamp.len).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != entry.stamp.len {
            bail!("the session changed");
        }
        Ok(log::replay(&entry.id, &bytes)?.record)
    }

    /// The permission mode the log holds for `session_id`. A session this
    /// store tracks answers from what it last read or wrote, under the
    /// session's slot, so the answer orders with `set_permission_mode` and
    /// costs no read. Any other session is read like [`Self::peek`].
    pub async fn saved_mode(&self, session_id: &str) -> Result<Option<String>> {
        check_id(session_id)?;
        let slot = self.slot(session_id);
        if let Some(tracked) = slot.lock().await.tracked.as_ref() {
            return Ok(tracked.mode.clone());
        }
        Ok(self.peek(session_id).await?.permission_mode)
    }

    /// The session from its log, and what tracking it needs.
    async fn read(&self, session_id: &str, dir: &Path) -> Result<(SessionRecord, Tracked)> {
        let log_path = dir.join(LOG_FILE);
        let bytes = self
            .read_log(&log_path)
            .await
            .with_context(|| format!("failed to read session {}", log_path.display()))?;
        let replayed = log::replay(session_id, &bytes)
            .with_context(|| format!("failed to read session {}", log_path.display()))?;
        if replayed.bad_lines > 0 {
            tracing::warn!(
                session_id,
                skipped = replayed.bad_lines,
                "skipped unreadable lines in the session log"
            );
        }
        let state = Tracked::from_replay(&replayed);
        Ok((replayed.record, state))
    }

    /// Read the log at `path`, if there is one, into tracking state.
    async fn read_tracked(&self, path: &Path, session_id: &str) -> Result<Option<Tracked>> {
        match self.read_log(path).await {
            Ok(bytes) => {
                let replayed = log::replay(session_id, &bytes)
                    .with_context(|| format!("failed to read session {}", path.display()))?;
                let mut tracked = Tracked::from_replay(&replayed);
                tracked.entries = replayed.record.entries;
                Ok(Some(tracked))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("failed to read session {}", path.display())),
        }
    }

    /// Stop writing `session_id`: let go of its lock, so another process may
    /// take it, and forget what the store tracked. The next save of the
    /// session takes the lock again.
    pub async fn release(&self, session_id: &str) {
        let slot = self.shared.slots.lock().unwrap().get(session_id).cloned();
        if let Some(slot) = slot {
            let mut state = slot.lock().await;
            // A plugin writes without the slot's lock, so a write can land
            // after the flush. The session closes only once a flush finds
            // nothing owed, a few tries at most.
            for _ in 0..4 {
                if let Err(e) = self.flush_entries_locked(&mut state, session_id).await {
                    tracing::warn!(session_id, error = %e, "plugin entries were not saved");
                    break;
                }
                if self.close_live_if_written(session_id) {
                    break;
                }
            }
            state.lock = None;
            state.tracked = None;
        }
        self.shared.live.lock().unwrap().close(session_id);
    }

    /// Close the live state of `session_id` when the log lacks nothing of it.
    fn close_live_if_written(&self, session_id: &str) -> bool {
        let mut live = self.shared.live.lock().unwrap();
        if live
            .get(session_id)
            .is_some_and(|session| session.plan().is_some())
        {
            return false;
        }
        live.close(session_id);
        true
    }

    pub async fn exists(&self, session_id: &str) -> bool {
        if !is_valid_id(session_id) || self.ensure_dirs().await.is_err() {
            return false;
        }
        self.session_dir(session_id).is_some()
    }

    /// The newest top-level session with messages that ran in `working_dir`
    /// and no other process is writing.
    pub async fn find_most_recent(&self, working_dir: &str) -> Result<Option<SessionRecord>> {
        let candidates: Vec<String> = self
            .list()
            .await?
            .into_iter()
            .filter(|e| {
                e.parent_id.is_none()
                    && (e.message_count > 0 || e.title.is_some())
                    && e.working_dir.as_deref() == Some(working_dir)
            })
            .map(|e| e.id)
            .collect();
        for id in candidates {
            match self.load(&id).await {
                Ok(record) => return Ok(Some(record)),
                Err(e) => {
                    tracing::warn!(session_id = %id, error = %e, "skipping unreadable session")
                }
            }
        }
        Ok(None)
    }

    /// Name a session as the user. Works without the in-memory record, so a
    /// turn that holds it does not delay a rename.
    pub async fn rename(&self, session_id: &str, title: &str) -> Result<String> {
        let kept = self
            .set_title(session_id, SessionTitle::user(title))
            .await?;
        Ok(kept.text)
    }

    /// Give a session `title`. A title from the user stays when an
    /// automatic one comes after it. Returns the title the session has now.
    pub async fn set_title(&self, session_id: &str, title: SessionTitle) -> Result<SessionTitle> {
        check_id(session_id)?;
        let title = SessionTitle {
            text: collapse(&title.text, RENAME_MAX),
            source: title.source,
        };
        if title.text.is_empty() {
            bail!("the title is empty");
        }
        self.ensure_dirs().await?;
        let dir = self
            .session_dir(session_id)
            .ok_or_else(|| anyhow!("no such session: {session_id}"))?;
        let path = dir.join(LOG_FILE);
        let slot = self.slot(session_id);
        let mut state = slot.lock().await;
        // A rename of a session this process does not write holds the lock
        // for the rename alone.
        let transient = match state.lock {
            Some(_) => None,
            None => Some(lock::acquire(&dir, session_id).await?),
        };
        let result = self
            .append_title(&mut state, session_id, &path, title)
            .await;
        if transient.is_some() {
            state.tracked = None;
        }
        result
    }

    async fn append_title(
        &self,
        state: &mut State,
        session_id: &str,
        path: &Path,
        title: SessionTitle,
    ) -> Result<SessionTitle> {
        if state.tracked.is_none() {
            state.tracked = self.read_tracked(path, session_id).await?;
        }
        let Some(t) = state.tracked.as_mut() else {
            bail!("no such session: {session_id}");
        };
        if let Some(current) = &t.title
            && (current == &title
                || (current.source == TitleSource::User && title.source == TitleSource::Auto))
        {
            return Ok(current.clone());
        }
        let mut body = String::new();
        if t.needs_newline {
            body.push('\n');
        }
        log::push_title(&mut body, &title);
        let stamp = append(path, body.as_bytes(), true)
            .await
            .with_context(|| format!("append to {}", path.display()))?;
        t.title = Some(title.clone());
        t.needs_newline = false;
        t.last_sync = Some(Instant::now());
        let mut cache = self.shared.index.lock().unwrap();
        if let Some(entry) = cache.entries.get_mut(session_id) {
            entry.title = Some(title.clone());
            entry.stamp = stamp;
            cache.dirty = true;
        }
        Ok(title)
    }

    /// Persist a mode without waiting on the record held by an active turn.
    /// The store's per-session slot orders this with transcript saves.
    pub async fn set_permission_mode(&self, session_id: &str, mode: &str) -> Result<()> {
        check_id(session_id)?;
        self.ensure_dirs().await?;
        let dir = self
            .session_dir(session_id)
            .ok_or_else(|| anyhow!("no such session: {session_id}"))?;
        let path = dir.join(LOG_FILE);
        let slot = self.slot(session_id);
        let mut state = slot.lock().await;
        let transient = match state.lock {
            Some(_) => None,
            None => Some(lock::acquire(&dir, session_id).await?),
        };
        let result = async {
            if state.tracked.is_none() {
                state.tracked = self.read_tracked(&path, session_id).await?;
            }
            let tracked = state
                .tracked
                .as_mut()
                .ok_or_else(|| anyhow!("no such session: {session_id}"))?;
            if tracked.mode.as_deref() == Some(mode) {
                return Ok(());
            }
            let mut body = String::new();
            if tracked.needs_newline {
                body.push('\n');
            }
            log::push_mode(&mut body, mode);
            match append(&path, body.as_bytes(), true).await {
                Ok(_) => {
                    tracked.mode = Some(mode.to_string());
                    tracked.needs_newline = false;
                    tracked.last_sync = Some(Instant::now());
                    Ok(())
                }
                Err(e) => {
                    state.tracked = None;
                    Err(e).with_context(|| format!("append to {}", path.display()))
                }
            }
        }
        .await;
        if transient.is_some() {
            state.tracked = None;
        }
        result
    }

    /// Remove a session: its directory, with the log, the tool output and
    /// the plan. Fails when another process is writing it.
    pub async fn delete(&self, session_id: &str) -> Result<()> {
        check_id(session_id)?;
        self.ensure_dirs().await?;
        let dir = self
            .session_dir(session_id)
            .ok_or_else(|| anyhow!("no such session: {session_id}"))?;
        let slot = self.slot(session_id);
        let mut state = slot.lock().await;
        let _transient = match state.lock {
            Some(_) => None,
            None => Some(lock::acquire(&dir, session_id).await?),
        };
        match tokio::fs::remove_dir_all(&dir).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                bail!("no such session: {session_id}")
            }
            Err(e) => return Err(e).with_context(|| format!("remove {}", dir.display())),
        }
        // The workspace's directory goes with its last session.
        if let Some(workspace) = dir.parent() {
            let _ = tokio::fs::remove_dir(workspace).await;
        }
        state.tracked = None;
        state.lock = None;
        self.shared.live.lock().unwrap().close(session_id);
        self.shared.places.lock().unwrap().remove(session_id);
        let mut cache = self.shared.index.lock().unwrap();
        if cache.entries.remove(session_id).is_some() {
            cache.dirty = true;
        }
        Ok(())
    }

    /// Resolve what a user typed to a session: an exact id, or a prefix that
    /// only one session has.
    pub async fn resolve(&self, typed: &str) -> Result<IndexEntry> {
        let entries = self.list().await?;
        if let Some(entry) = entries.iter().find(|e| e.id == typed) {
            return Ok(entry.clone());
        }
        let matches: Vec<&IndexEntry> = entries
            .iter()
            .filter(|e| !typed.is_empty() && e.id.starts_with(typed))
            .collect();
        match matches.as_slice() {
            [one] => Ok((*one).clone()),
            [] => bail!("no session matches {typed:?}"),
            many => {
                let ids: Vec<&str> = many.iter().take(5).map(|e| e.id.as_str()).collect();
                bail!(
                    "{typed:?} matches {} sessions: {}",
                    many.len(),
                    ids.join(", ")
                )
            }
        }
    }

    /// Ids of every session `session_id` spawned, directly or through
    /// another child. They go when their parent goes.
    pub async fn descendants(&self, session_id: &str) -> Result<Vec<String>> {
        let entries = self.list().await?;
        let mut found: Vec<String> = Vec::new();
        let mut frontier = vec![session_id.to_string()];
        while let Some(parent) = frontier.pop() {
            for entry in &entries {
                if entry.parent_id.as_deref() == Some(parent.as_str())
                    && entry.id != session_id
                    && !found.contains(&entry.id)
                {
                    found.push(entry.id.clone());
                    frontier.push(entry.id.clone());
                }
            }
        }
        Ok(found)
    }

    /// The sessions `filter` keeps, newest first.
    pub async fn search(&self, filter: &SessionFilter) -> Result<Vec<IndexEntry>> {
        let mut entries = self.list().await?;
        entries.retain(|entry| filter.matches(entry));
        Ok(entries)
    }

    /// The index's entry for `session_id` as it stands in memory: no scan of
    /// the sessions directory, no file read. `None` when this process has not
    /// listed or saved the session.
    pub fn cached_entry(&self, session_id: &str) -> Option<IndexEntry> {
        self.shared
            .index
            .lock()
            .unwrap()
            .entries
            .get(session_id)
            .cloned()
    }

    /// Every session, newest first, from the index. Entries whose file
    /// changed since they were built are rebuilt, and the index file is
    /// rewritten when anything changed.
    pub async fn list(&self) -> Result<Vec<IndexEntry>> {
        self.ensure_dirs().await?;
        let needs_file = !self.shared.index.lock().unwrap().file_read;
        if needs_file {
            let from_file = index::read_file(&self.sessions_dir).await;
            let mut cache = self.shared.index.lock().unwrap();
            if !cache.file_read {
                for entry in from_file {
                    cache.entries.entry(entry.id.clone()).or_insert(entry);
                }
                cache.file_read = true;
            }
        }

        let dir = self.sessions_dir.clone();
        let on_disk = tokio::task::spawn_blocking(move || scan(&dir)).await??;
        {
            let mut places = self.shared.places.lock().unwrap();
            for (id, file) in &on_disk {
                places.insert(id.clone(), file.dir.clone());
            }
        }

        let mut result = Vec::with_capacity(on_disk.len());
        let mut stale = Vec::new();
        {
            let cache = self.shared.index.lock().unwrap();
            for (id, file) in on_disk.iter() {
                match cache.entries.get(id) {
                    Some(entry) if entry.stamp == file.stamp => result.push(entry.clone()),
                    // Unreadable last time and the file is the same file.
                    None if cache.unreadable.get(id) == Some(&file.stamp) => {}
                    _ => stale.push((id.clone(), file.clone())),
                }
            }
        }

        let rebuilt = if stale.is_empty() {
            Vec::new()
        } else {
            let probe = self.probe.clone();
            tokio::task::spawn_blocking(move || {
                stale
                    .into_iter()
                    .map(
                        |(id, file)| match read_for_index(&id, &file, probe.as_deref()) {
                            Ok(record) => Ok(IndexEntry::from_record(
                                &record,
                                record.title.as_ref(),
                                file.stamp,
                            )),
                            Err(e) => Err((id, file, e)),
                        },
                    )
                    .collect::<Vec<_>>()
            })
            .await?
        };

        let write = {
            let mut cache = self.shared.index.lock().unwrap();
            let before = cache.entries.len();
            cache.entries.retain(|id, _| on_disk.contains_key(id));
            let removed = cache.entries.len() != before;
            let changed = removed || rebuilt.iter().any(Result::is_ok) || cache.dirty;
            cache.unreadable.retain(|id, _| on_disk.contains_key(id));
            for outcome in rebuilt {
                match outcome {
                    Ok(entry) => {
                        cache.unreadable.remove(&entry.id);
                        result.push(entry.clone());
                        cache.entries.insert(entry.id.clone(), entry);
                    }
                    // Logged here, once: the stamp below keeps the next listing
                    // from reading the same broken file and saying it again.
                    Err((id, file, error)) => {
                        tracing::warn!(
                            session_id = %id,
                            file = %file.dir.join(LOG_FILE).display(),
                            error = %error,
                            "skipping unreadable session"
                        );
                        cache.entries.remove(&id);
                        cache.unreadable.insert(id, file.stamp);
                    }
                }
            }
            cache.dirty = false;
            changed.then(|| cache.entries.values().cloned().collect::<Vec<_>>())
        };
        if let Some(entries) = write
            && let Err(e) = index::write_file(&self.sessions_dir, entries).await
        {
            tracing::warn!(error = %e, "could not write the session index");
        }

        result.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(result)
    }

    /// Best-effort shutdown flush. Activation must use [`Self::flush_durable`]
    /// and propagate its errors instead.
    pub async fn flush(&self) {
        let slots: Vec<(String, Slot)> = self
            .shared
            .slots
            .lock()
            .unwrap()
            .iter()
            .map(|(id, slot)| (id.clone(), slot.clone()))
            .collect();
        for (id, slot) in slots {
            let mut guard = slot.lock().await;
            if let Err(e) = self.flush_entries_locked(&mut guard, &id).await {
                tracing::warn!(session_id = %id, error = %e, "plugin entries were not saved");
            }
            let State { tracked, dir, .. } = &mut *guard;
            let (Some(t), Some(dir)) = (tracked.as_mut().filter(|t| t.unsynced), dir.as_ref())
            else {
                continue;
            };
            let synced = match tokio::fs::File::open(dir.join(LOG_FILE)).await {
                Ok(file) => file.sync_data().await,
                Err(e) => Err(e),
            };
            match synced {
                Ok(()) => {
                    t.unsynced = false;
                    t.last_sync = Some(Instant::now());
                }
                Err(e) => {
                    tracing::warn!(session_id = %id, error = %e, "could not sync the session log")
                }
            }
        }
        self.flush_index().await;
    }

    /// Flush live plugin entries, logs and the derived index, reporting every
    /// write/sync failure. The caller must first quiesce all writers. This is
    /// storage durability, not an engine-wide checkpoint or admission barrier.
    pub async fn flush_durable(&self) -> Result<()> {
        self.ensure_dirs().await?;
        let slots: Vec<(String, Slot)> = self
            .shared
            .slots
            .lock()
            .unwrap()
            .iter()
            .map(|(id, slot)| (id.clone(), slot.clone()))
            .collect();
        for (id, slot) in slots {
            let mut guard = slot.lock().await;
            self.flush_entries_locked(&mut guard, &id)
                .await
                .with_context(|| format!("flush plugin entries for {id}"))?;
            let State { tracked, dir, .. } = &mut *guard;
            let (Some(t), Some(dir)) = (tracked.as_mut(), dir.as_ref()) else {
                continue;
            };
            tokio::fs::File::open(dir.join(LOG_FILE))
                .await?
                .sync_all()
                .await
                .with_context(|| format!("sync session log for {id}"))?;
            // Persist the newly created session and workspace directory names,
            // not just the bytes of their log.
            tokio::fs::File::open(dir).await?.sync_all().await?;
            if let Some(parent) = dir.parent() {
                tokio::fs::File::open(parent).await?.sync_all().await?;
            }
            t.unsynced = false;
            t.last_sync = Some(Instant::now());
        }
        // Always rewrite: a previous best-effort index write may have failed
        // after clearing dirty. This path cannot mistake that for durability.
        let entries = self
            .shared
            .index
            .lock()
            .unwrap()
            .entries
            .values()
            .cloned()
            .collect();
        index::write_file(&self.sessions_dir, entries).await?;
        tokio::fs::File::open(self.sessions_dir.join(index::INDEX_FILE))
            .await?
            .sync_all()
            .await?;
        tokio::fs::File::open(&self.sessions_dir)
            .await?
            .sync_all()
            .await?;
        if let Some(parent) = self.sessions_dir.parent() {
            tokio::fs::File::open(parent).await?.sync_all().await?;
        }
        Ok(())
    }

    /// Write the index file now if entries changed since it was last
    /// written.
    async fn flush_index(&self) {
        let entries = {
            let mut cache = self.shared.index.lock().unwrap();
            if !cache.dirty {
                return;
            }
            cache.dirty = false;
            cache.entries.values().cloned().collect::<Vec<_>>()
        };
        if let Err(e) = index::write_file(&self.sessions_dir, entries).await {
            tracing::warn!(error = %e, "could not write the session index");
        }
    }

    fn index_put(&self, entry: IndexEntry) {
        let mut cache = self.shared.index.lock().unwrap();
        cache.unreadable.remove(&entry.id);
        cache.entries.insert(entry.id.clone(), entry);
        cache.dirty = true;
    }

    pub fn sessions_dir(&self) -> &Path {
        &self.sessions_dir
    }

    /// Test-only: let go of every lock, as a process that ended has.
    #[cfg(test)]
    pub(crate) async fn release_all(&self) {
        let ids: Vec<String> = self.shared.slots.lock().unwrap().keys().cloned().collect();
        for id in ids {
            self.release(&id).await;
        }
    }

    /// Test-only: whether `ensure_dirs` has already run successfully and
    /// is now short-circuiting.
    #[cfg(test)]
    pub(crate) fn dirs_ready(&self) -> bool {
        self.shared.ready.initialized()
    }
}

/// The whole log of `record`, for a session that has none yet.
fn new_log(record: &SessionRecord) -> String {
    let mut entries = String::new();
    if !record.entries.is_empty() {
        log::push_entries(&mut entries, &record.entries);
    }
    new_log_with(record, &entries)
}

/// [`new_log`] with `entries` as the log lines of the plugin entries, which
/// the store keeps beside the record.
fn new_log_with(record: &SessionRecord, entries: &str) -> String {
    let mut body = String::new();
    log::push_header(&mut body, &log::log_meta(record));
    if let Some(title) = &record.title {
        log::push_title(&mut body, title);
    }
    if let Some(mode) = &record.permission_mode {
        log::push_mode(&mut body, mode);
    }
    if let Some(prompt) = &record.prompt {
        log::push_prompt(&mut body, prompt);
    }
    for spend in &record.spend {
        log::push_spend(&mut body, spend);
    }
    body.push_str(entries);
    for message in &record.messages {
        log::push_message(&mut body, record.updated_at, message);
    }
    body
}

/// One candidate for a bounded transcript search. The store supplies the
/// path. A client cursor only ever selects from these discovered files.
#[derive(Clone)]
pub struct SearchLog {
    pub id: String,
    pub stamp: Stamp,
    path: PathBuf,
}

/// A session log found by `scan`.
#[derive(Clone)]
struct FoundFile {
    dir: PathBuf,
    stamp: Stamp,
}

/// Every session under `dir`, one per id: the workspace directories, and in
/// each the session directories that hold a log. A directory without a log
/// is not a session. When an id is in two workspaces the first in name
/// order is the session.
fn scan(dir: &Path) -> Result<HashMap<String, FoundFile>> {
    let mut found: HashMap<String, FoundFile> = HashMap::new();
    let mut keys: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        if name.to_str().is_none_or(|n| !layout::is_key_name(n)) {
            continue;
        }
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            keys.push(entry.path());
        }
    }
    keys.sort();
    for key in keys {
        let Ok(sessions) = std::fs::read_dir(&key) else {
            continue;
        };
        for entry in sessions {
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            let Some(id) = name.to_str().filter(|n| is_valid_id(n)) else {
                continue;
            };
            let session_dir = entry.path();
            let Ok(meta) = std::fs::metadata(session_dir.join(LOG_FILE)) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            found.entry(id.to_string()).or_insert(FoundFile {
                dir: session_dir,
                stamp: Stamp::of(&meta),
            });
        }
    }
    Ok(found)
}

fn read_for_index(
    id: &str,
    file: &FoundFile,
    probe: Option<&dyn ReadProbe>,
) -> Result<SessionRecord> {
    let path = file.dir.join(LOG_FILE);
    if let Some(probe) = probe {
        probe.log_opened(&path);
    }
    let bytes = std::fs::read(&path)?;
    Ok(log::replay(id, &bytes)?.record)
}

/// Append `bytes` to an existing file. A failed write or sync can leave a
/// prefix (including complete lines) on disk. Not used for transactional cuts.
/// The file's stamp is taken from the open handle.
async fn append(path: &Path, bytes: &[u8], sync: bool) -> std::io::Result<Stamp> {
    let mut file = tokio::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .await?;
    file.write_all(bytes).await?;
    // tokio hands the write to a blocking thread. Flush so it has landed
    // before this returns.
    file.flush().await?;
    if sync {
        file.sync_data().await?;
    }
    Ok(Stamp::of(&file.metadata().await?))
}

/// Create a file with `bytes` in it, through a temp file and a rename, so
/// the log is never visible half written.
async fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<Stamp> {
    let tmp = path.with_extension("jsonl.tmp");
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)
        .await?;
    file.write_all(bytes).await?;
    file.sync_all().await?;
    let stamp = Stamp::of(&file.metadata().await?);
    drop(file);
    tokio::fs::rename(&tmp, path).await?;
    Ok(stamp)
}

#[cfg(test)]
#[derive(Clone, Copy)]
enum RewindFault {
    PartialWrite,
    FileSync,
    DirectorySync,
}

/// Preserve the old log, including unknown/plugin records, until the whole
/// cut and restored mode have reached a synced temporary file. Rename is the
/// commit point; returning an error after it would make the engine roll back
/// live state even though readers already see the committed rewind.
async fn replace_rewind(
    path: &Path,
    bytes: &[u8],
    #[cfg(test)] fault: Option<RewindFault>,
) -> std::io::Result<Stamp> {
    let tmp = path.with_extension("jsonl.tmp");
    let result = async {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .await?;
        #[cfg(test)]
        if matches!(fault, Some(RewindFault::PartialWrite)) {
            // Include complete reset/meta lines, not merely a torn last line.
            let end = bytes.iter().rposition(|b| *b == b'\n').unwrap_or(0);
            file.write_all(&bytes[..end]).await?;
            file.flush().await?;
            return Err(std::io::Error::other("injected partial rewind write"));
        }
        file.write_all(bytes).await?;
        file.flush().await?;
        #[cfg(test)]
        if matches!(fault, Some(RewindFault::FileSync)) {
            return Err(std::io::Error::other("injected rewind file sync"));
        }
        file.sync_all().await?;
        let stamp = Stamp::of(&file.metadata().await?);
        drop(file);
        tokio::fs::rename(&tmp, path).await?;
        Ok(stamp)
    }
    .await;
    let stamp = match result {
        Ok(stamp) => stamp,
        Err(error) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(error);
        }
    };
    let sync = async {
        #[cfg(test)]
        if matches!(fault, Some(RewindFault::DirectorySync)) {
            return Err(std::io::Error::other("injected rewind directory sync"));
        }
        tokio::fs::File::open(path.parent().expect("log has a directory"))
            .await?
            .sync_all()
            .await
    }
    .await;
    if let Err(error) = sync {
        tracing::warn!(path = %path.display(), %error,
            "rewind committed, but directory sync failed; power-loss durability is uncertain");
    }
    Ok(stamp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionRecord;
    use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};

    const LEGACY_FULL: &str = include_str!("../../tests/fixtures/sessions/legacy-full.json");
    const LEGACY_FULL_ID: &str = "11111111-2222-4333-8444-555555555555";
    const LEGACY_MINIMAL: &str = include_str!("../../tests/fixtures/sessions/legacy-minimal.json");
    const LEGACY_MINIMAL_ID: &str = "99999999-aaaa-4bbb-8ccc-dddddddddddd";

    fn make_session(id: &str, working_dir: &str, updated_at: u64) -> SessionRecord {
        SessionRecord {
            id: id.to_string(),
            created_at: 0,
            updated_at,
            provider_name: "anthropic".to_string(),
            model_name: "claude-3".to_string(),
            owner_inputs: Vec::new(),
            parked: None,
            selfdev: None,
            messages: vec![
                TranscriptMessage {
                    id: "m1".to_string(),
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: "Hello".to_string(),
                    }],
                    created_at: 0,
                },
                TranscriptMessage {
                    id: "m2".to_string(),
                    role: Role::Assistant,
                    content: vec![
                        ContentBlock::Text {
                            text: "Hi there".to_string(),
                        },
                        ContentBlock::ToolUse {
                            id: "tool-1".to_string(),
                            name: "read_file".to_string(),
                            input: serde_json::json!({"path": "/tmp/foo"}),
                            preview: None,
                        },
                    ],
                    created_at: 0,
                },
            ],
            working_dir: Some(working_dir.to_string()),
            workspace_roots: Vec::new(),
            usage_total: rb_schema::usage::Usage::default(),
            last_context_tokens: 0,
            context_breakdown: None,
            spend: Vec::new(),
            cost_usd: Some(0.0),
            model_usage: Vec::new(),
            monitors: Vec::new(),
            reasoning_effort: None,
            permission_mode: None,
            title: None,
            parent_id: None,
            event_epoch: 0,
            lineage: None,
            checkout: None,
            revision: 0,
            turn_settings: Vec::new(),
            note_render: Default::default(),
            entries: Vec::new(),
            prompt: None,
            prompt_epochs: Vec::new(),
            spawn: None,
        }
    }

    fn store_in(dir: &tempfile::TempDir) -> SessionStore {
        SessionStore::new(dir.path().join("sessions"))
    }

    /// A store on the directory of `store`, as a restarted daemon has it:
    /// what `store` held is let go first, as the end of a process lets go.
    async fn fresh(store: &SessionStore) -> SessionStore {
        store.release_all().await;
        SessionStore::new(store.sessions_dir().to_path_buf())
    }

    fn log_lines(store: &SessionStore, id: &str) -> Vec<String> {
        std::fs::read_to_string(store.log_path(id))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[tokio::test]
    async fn rewind_partial_write_and_file_sync_failures_leave_log_unchanged() {
        for fault in [RewindFault::PartialWrite, RewindFault::FileSync] {
            let dir = tempfile::tempdir().unwrap();
            let store = store_in(&dir);
            let mut record = make_session("rewind-failure", "/w", 100);
            record.permission_mode = Some("dangerous".into());
            store.save(&record).await.unwrap();
            let path = store.log_path(&record.id);
            let before = tokio::fs::read(&path).await.unwrap();
            record.messages.truncate(1);
            record.permission_mode = Some("plan".into());
            record.model_name = "changed-meta".into();
            *store.shared.rewind_fault.lock().unwrap() = Some(fault);
            assert!(store.save_with_mode(&record).await.is_err());
            assert_eq!(tokio::fs::read(&path).await.unwrap(), before);
            assert!(!path.with_extension("jsonl.tmp").exists());
            let loaded = log::replay(&record.id, &before).unwrap().record;
            assert_eq!(loaded.messages.len(), 2);
            assert_eq!(loaded.permission_mode.as_deref(), Some("dangerous"));
            assert_eq!(loaded.model_name, "claude-3");
            // A retry still commits the cut and mode together.
            store.save_with_mode(&record).await.unwrap();
            let loaded = fresh(&store).await.load(&record.id).await.unwrap();
            assert_eq!(loaded.messages.len(), 1);
            assert_eq!(loaded.permission_mode.as_deref(), Some("plan"));
        }
    }

    #[tokio::test]
    async fn rewind_directory_sync_failure_is_committed_and_preserves_entries() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut record = make_session("rewind-committed", "/w", 100);
        record.permission_mode = Some("dangerous".into());
        record.entries.push(PluginEntry {
            plugin: "test".into(),
            kind: "kept".into(),
            at_message: 0,
            data: serde_json::json!({"value": 1}),
        });
        store.save(&record).await.unwrap();
        store
            .with_entries(&record.id, |live| {
                live.append("test", "cut", serde_json::json!(2)).unwrap();
            })
            .unwrap();
        store.save(&record).await.unwrap();
        record.messages.truncate(1);
        record.permission_mode = Some("plan".into());
        *store.shared.rewind_fault.lock().unwrap() = Some(RewindFault::DirectorySync);
        // Success tells the engine to update live mode and publish the cut.
        store.save_with_mode(&record).await.unwrap();
        assert_eq!(
            store
                .slot(&record.id)
                .lock()
                .await
                .tracked
                .as_ref()
                .unwrap()
                .mode
                .as_deref(),
            Some("plan")
        );
        // A stale normal save must still respect the authoritative saved mode.
        record.permission_mode = Some("dangerous".into());
        store.save(&record).await.unwrap();
        let loaded = fresh(&store).await.load(&record.id).await.unwrap();
        assert_eq!(loaded.messages.len(), 1);
        assert_eq!(loaded.permission_mode.as_deref(), Some("plan"));
        assert_eq!(loaded.entries, record.entries);
    }

    #[tokio::test]
    async fn durable_save_syncs_rate_limited_and_unchanged_transcripts() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().to_path_buf());
        let mut session = make_session("durable", "/work", 1000);
        store.save(&session).await.unwrap();
        session.messages.push(session.messages[0].clone());
        store.save(&session).await.unwrap();
        assert!(
            store
                .slot(&session.id)
                .lock()
                .await
                .tracked
                .as_ref()
                .unwrap()
                .unsynced
        );
        store.save_durable(&session).await.unwrap();
        assert!(
            !store
                .slot(&session.id)
                .lock()
                .await
                .tracked
                .as_ref()
                .unwrap()
                .unsynced
        );
        assert_eq!(
            fresh(&store)
                .await
                .load(&session.id)
                .await
                .unwrap()
                .messages,
            session.messages
        );
    }

    #[tokio::test]
    async fn save_then_load_round_trips_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().to_path_buf());
        let session = make_session("abc-123", "/home/user/project", 1000);

        store.save(&session).await.unwrap();
        let loaded = store.load("abc-123").await.unwrap();

        assert_eq!(loaded.id, "abc-123");
        assert_eq!(loaded.provider_name, "anthropic");
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.working_dir.as_deref(), Some("/home/user/project"));
        assert_eq!(loaded.updated_at, 1000);
        // Verify the multi-block assistant message survived
        assert_eq!(loaded.messages[1].content.len(), 2);
    }

    #[tokio::test]
    async fn a_round_trip_keeps_every_field() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("full", "/w", 77);
        session.created_at = 5;
        session.last_context_tokens = 1234;
        session.usage_total.input_tokens = 10;
        session.usage_total.output_tokens = 20;
        session.reasoning_effort = Some(rb_schema::model::ReasoningEffort::High);
        session.parent_id = Some("parent-1".to_string());
        session.monitors.push(crate::session::MonitorRecord {
            id: "mon".to_string(),
            command: "true".to_string(),
            status: rb_schema::transcript::MonitorStatus::Armed,
            created_at: 1,
            finished_at: None,
        });
        store.save(&session).await.unwrap();

        let loaded = fresh(&store).await.load("full").await.unwrap();
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(&session).unwrap()
        );
    }

    /// 200 turns of a 300-byte user message, one reply each that books
    /// usage: the log is a linear function of the turns.
    async fn grow_session(store: &SessionStore, turns: usize) -> SessionRecord {
        let mut record = make_session("grow-1", "/p", 1);
        record.messages.clear();
        for turn in 0..turns {
            let text = format!("turn {turn} {}", "x".repeat(300));
            let user = TranscriptMessage::user_text(text.clone());
            record.owner_inputs.push(rb_schema::session::OwnerInput {
                message_id: user.id.clone(),
                text,
            });
            record.messages.push(user);
            store.save(&record).await.unwrap();
            record
                .messages
                .push(TranscriptMessage::assistant_text("reply"));
            record.usage_total.input_tokens += 100;
            record.updated_at += 1;
            store.save(&record).await.unwrap();
        }
        record
    }

    #[tokio::test]
    async fn log_growth_is_linear_in_the_turns() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let record = grow_session(&store, 200).await;
        let bytes = std::fs::metadata(store.log_path("grow-1")).unwrap().len();
        eprintln!("GROWTH 200 turns: {bytes} bytes");
        assert!(
            bytes < 200 * 1500,
            "{bytes} log bytes for 200 turns, it was 15.2 MB when every reply repeated the inputs"
        );
        // And it reads back whole.
        let reopened = fresh(&store).await;
        let loaded = reopened.load("grow-1").await.unwrap();
        assert_eq!(loaded.owner_inputs, record.owner_inputs);
        assert_eq!(loaded.usage_total.input_tokens, 200 * 100);
    }

    #[tokio::test]
    async fn user_inputs_survive_a_cut_and_a_restart_that_adds_more() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut record = grow_session(&store, 5).await;
        // A rewind cuts the list, then the session goes on.
        record.owner_inputs.truncate(2);
        record.messages.truncate(4);
        store.save_replacement(&record).await.unwrap();
        let again = fresh(&store).await;
        let mut loaded = again.load("grow-1").await.unwrap();
        assert_eq!(loaded.owner_inputs, record.owner_inputs);
        let user = TranscriptMessage::user_text("after");
        loaded.owner_inputs.push(rb_schema::session::OwnerInput {
            message_id: user.id.clone(),
            text: "after".into(),
        });
        loaded.messages.push(user);
        loaded.usage_total.input_tokens += 1;
        again.save(&loaded).await.unwrap();
        let last = fresh(&again).await.load("grow-1").await.unwrap();
        assert_eq!(last.owner_inputs, loaded.owner_inputs);
        assert_eq!(last.owner_inputs.len(), 3);
    }

    #[tokio::test]
    async fn a_save_writes_the_log_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store
            .save(&make_session("durable-1", "/p", 500))
            .await
            .unwrap();

        let names = names_in(&store.session_dir("durable-1").unwrap());
        assert_eq!(names, vec![layout::LOCK_FILE, LOG_FILE]);
        let lines = log_lines(&store, "durable-1");
        assert_eq!(lines.len(), 3, "a header and two messages");
        assert!(lines[0].starts_with("{\"t\":\"header\""));
    }

    #[tokio::test]
    async fn durable_flush_reports_missing_log_and_can_be_retried() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let record = make_session("flush-error", "/p", 500);
        store.save(&record).await.unwrap();
        let path = store.session_dir(&record.id).unwrap().join(LOG_FILE);
        let saved = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(store.flush_durable().await.is_err());
        std::fs::write(&path, saved).unwrap();
        store.flush_durable().await.unwrap();
        store.release_all().await;
        let reopened = SessionStore::new(store.sessions_dir().to_path_buf());
        assert_eq!(
            reopened.load(&record.id).await.unwrap().messages,
            record.messages
        );
    }

    #[tokio::test]
    async fn durable_flush_reports_index_failure_even_after_best_effort_flush() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store
            .save(&make_session("index-error", "/p", 500))
            .await
            .unwrap();
        let index = store.sessions_dir().join(index::INDEX_FILE);
        std::fs::create_dir(&index).unwrap();
        store.flush().await;
        assert!(store.flush_durable().await.is_err());
        std::fs::remove_dir(&index).unwrap();
        store.flush_durable().await.unwrap();
        assert_eq!(index::read_file(store.sessions_dir()).await.len(), 1);
    }

    #[tokio::test]
    async fn ensure_dirs_runs_once_then_short_circuits() {
        let base = tempfile::tempdir().unwrap();
        // Point at a directory that does not exist yet so the first save
        // is forced to create it.
        let store = SessionStore::new(base.path().join("sessions"));

        assert!(!store.dirs_ready(), "not ready before first save");
        assert!(
            !base.path().join("sessions").exists(),
            "directory should not exist yet"
        );

        // The first save creates the directory and marks it ready.
        let session = make_session("once-1", "/tmp", 0);
        store.save(&session).await.unwrap();
        assert!(store.dirs_ready(), "ready after first save");
        assert!(base.path().join("sessions").exists());

        // Repeated saves keep working; ensure_dirs must now short-circuit
        // instead of re-running create_dir_all on every save.
        store.save(&session).await.unwrap();
        store.save(&session).await.unwrap();
        assert!(store.dirs_ready(), "still ready after repeated saves");
    }

    #[tokio::test]
    async fn load_missing_session_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().to_path_buf());
        let result = store.load("nonexistent").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn exists_returns_false_before_save() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().to_path_buf());
        assert!(!store.exists("ghost").await);
    }

    #[tokio::test]
    async fn exists_returns_true_after_save() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().to_path_buf());
        let session = make_session("sess-99", "/tmp", 0);
        store.save(&session).await.unwrap();
        assert!(store.exists("sess-99").await);
    }

    #[tokio::test]
    async fn find_most_recent_picks_latest_by_updated_at() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().to_path_buf());

        let older = make_session("older-id", "/home/user/proj", 100);
        let newer = make_session("newer-id", "/home/user/proj", 200);
        store.save(&older).await.unwrap();
        store.save(&newer).await.unwrap();

        let result = store.find_most_recent("/home/user/proj").await.unwrap();
        assert_eq!(result.unwrap().id, "newer-id");
    }

    #[tokio::test]
    async fn find_most_recent_ignores_other_directories() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().to_path_buf());

        let proj_a = make_session("proj-a", "/home/user/a", 1000);
        let proj_b = make_session("proj-b", "/home/user/b", 9999);
        store.save(&proj_a).await.unwrap();
        store.save(&proj_b).await.unwrap();

        let result = store.find_most_recent("/home/user/a").await.unwrap();
        assert_eq!(result.unwrap().id, "proj-a");
    }

    #[tokio::test]
    async fn find_most_recent_returns_none_when_no_match() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().to_path_buf());

        let session = make_session("s1", "/home/user/a", 100);
        store.save(&session).await.unwrap();

        let result = store.find_most_recent("/home/user/b").await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn find_most_recent_skips_child_agent_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("lead", "/p", 100)).await.unwrap();
        let mut child = make_session("child", "/p", 900);
        child.parent_id = Some("lead".to_string());
        store.save(&child).await.unwrap();

        let found = store.find_most_recent("/p").await.unwrap().unwrap();
        assert_eq!(found.id, "lead");
    }

    #[tokio::test]
    async fn find_most_recent_skips_sessions_nobody_wrote_to() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store
            .save(&make_session("talked", "/p", 100))
            .await
            .unwrap();
        // Every launch makes one of these.
        let mut empty = make_session("blank", "/p", 900);
        empty.messages.clear();
        store.save(&empty).await.unwrap();

        let found = store.find_most_recent("/p").await.unwrap().unwrap();
        assert_eq!(found.id, "talked");
    }

    #[tokio::test]
    async fn find_most_recent_skips_an_unreadable_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("good", "/p", 100)).await.unwrap();
        store.save(&make_session("bad", "/p", 900)).await.unwrap();
        std::fs::write(store.log_path("bad"), "garbage, no header\n").unwrap();

        let fresh = fresh(&store).await;
        let found = fresh.find_most_recent("/p").await.unwrap().unwrap();
        assert_eq!(found.id, "good");
    }

    /// Collects what the tracing macros write.
    #[derive(Clone, Default)]
    struct LogSink(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogSink {
        type Writer = LogSink;

        fn make_writer(&'a self) -> LogSink {
            self.clone()
        }
    }

    fn capture_warnings() -> (LogSink, tracing::subscriber::DefaultGuard) {
        let sink = LogSink::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(sink.clone())
            .finish();
        (sink.clone(), tracing::subscriber::set_default(subscriber))
    }

    // Regression: a session log the listing could not read dropped out of it
    // and the warning carried the id alone, from a blocking thread.
    #[tokio::test]
    async fn listing_warns_once_for_each_session_file_it_cannot_read() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("good", "/p", 100)).await.unwrap();
        store.save(&make_session("bad", "/p", 900)).await.unwrap();
        std::fs::write(
            store.log_path("bad"),
            r#"{"model_name":"m","provider_name":"p","tool_events":[]}"#,
        )
        .unwrap();
        let fresh = fresh(&store).await;
        let (sink, _guard) = capture_warnings();

        let first = fresh.list().await.unwrap();
        let again = fresh.list().await.unwrap();

        assert_eq!(first.len(), 1);
        assert_eq!(again.len(), 1);
        let logged = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            logged.matches("skipping unreadable session").count(),
            1,
            "{logged}"
        );
        assert!(logged.contains("bad/log.jsonl"), "names the file: {logged}");
        assert!(logged.contains("no header"), "says why: {logged}");
    }

    // Regression: a single-file session in the oldest schema (`model_name`,
    // `provider_name`, `tool_events`, no id) stayed out of the listing and the
    // warning did not name the file.
    #[tokio::test]
    async fn a_single_file_session_that_cannot_be_read_is_named_in_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        write_legacy(
            &sessions,
            "ancient",
            r#"{"model_name":"m","provider_name":"p","tool_events":[]}"#,
        );
        let store = SessionStore::new(sessions.clone());
        let (sink, _guard) = capture_warnings();

        assert!(store.list().await.unwrap().is_empty());

        let logged = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            logged.matches("could not move the session").count(),
            1,
            "{logged}"
        );
        assert!(logged.contains("ancient.json"), "names the file: {logged}");
        assert!(logged.contains("missing field"), "says why: {logged}");
    }

    // Appending

    #[tokio::test]
    async fn a_save_appends_only_the_new_messages() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("grow", "/p", 10);
        store.save(&session).await.unwrap();
        let before = std::fs::read(store.log_path("grow")).unwrap();

        session.messages.push(TranscriptMessage::user_text("third"));
        session.updated_at = 11;
        store.save(&session).await.unwrap();
        let after = std::fs::read(store.log_path("grow")).unwrap();

        assert!(after.starts_with(&before), "earlier bytes are untouched");
        let added = String::from_utf8(after[before.len()..].to_vec()).unwrap();
        assert_eq!(added.lines().count(), 1);
        assert!(added.contains("third"));
        let loaded = store.load("grow").await.unwrap();
        assert_eq!(loaded.messages.len(), 3);
        assert_eq!(loaded.updated_at, 11);
    }

    #[tokio::test]
    async fn saving_an_unchanged_session_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("same", "/p", 10);
        store.save(&session).await.unwrap();
        let before = std::fs::read(store.log_path("same")).unwrap();
        session.updated_at = 99;
        store.save(&session).await.unwrap();
        assert_eq!(std::fs::read(store.log_path("same")).unwrap(), before);
    }

    #[tokio::test]
    async fn a_changed_field_appends_a_meta_record() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("meta", "/p", 10);
        store.save(&session).await.unwrap();
        session.last_context_tokens = 4321;
        session.usage_total.output_tokens = 9;
        store.save(&session).await.unwrap();

        let lines = log_lines(&store, "meta");
        assert_eq!(lines.len(), 4);
        assert!(lines[3].starts_with("{\"t\":\"meta\""));
        let loaded = fresh(&store).await.load("meta").await.unwrap();
        assert_eq!(loaded.last_context_tokens, 4321);
        assert_eq!(loaded.usage_total.output_tokens, 9);
        assert_eq!(loaded.messages.len(), 2);
    }

    #[tokio::test]
    async fn a_transcript_rewritten_in_the_middle_appends_a_reset() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("mid", "/p", 10);
        store.save(&session).await.unwrap();
        let before = std::fs::read(store.log_path("mid")).unwrap();

        // What answering an open tool call does on resume: a message lands
        // before the last one.
        session
            .messages
            .insert(1, TranscriptMessage::system_text("inserted"));
        store.save(&session).await.unwrap();

        let after = std::fs::read(store.log_path("mid")).unwrap();
        assert!(after.starts_with(&before), "history stays in the file");
        let loaded = fresh(&store).await.load("mid").await.unwrap();
        let ids: Vec<&str> = loaded.messages.iter().map(|m| m.id.as_str()).collect();
        let expected: Vec<&str> = session.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, expected);
    }

    #[tokio::test]
    async fn a_middle_swap_that_keeps_the_ends_is_still_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("swap", "/p", 10);
        for i in 0..4 {
            session
                .messages
                .push(TranscriptMessage::user_text(format!("m{i}")));
        }
        store.save(&session).await.unwrap();
        // The middle is replaced (a compaction that kept both ends) and the
        // transcript grew back to the same length plus one.
        session.messages[3] = TranscriptMessage::system_text("summary");
        session.messages.push(TranscriptMessage::user_text("tail"));
        store.save(&session).await.unwrap();

        let loaded = fresh(&store).await.load("swap").await.unwrap();
        let ids: Vec<&str> = loaded.messages.iter().map(|m| m.id.as_str()).collect();
        let expected: Vec<&str> = session.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, expected);
    }

    #[tokio::test]
    async fn a_shorter_transcript_is_a_reset_too() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("short", "/p", 10);
        store.save(&session).await.unwrap();
        session.messages.truncate(1);
        store.save(&session).await.unwrap();
        let loaded = store.load("short").await.unwrap();
        assert_eq!(loaded.messages.len(), 1);
    }

    #[tokio::test]
    async fn saves_after_a_load_append_to_the_loaded_log() {
        let dir = tempfile::tempdir().unwrap();
        let first = store_in(&dir);
        first.save(&make_session("resume", "/p", 10)).await.unwrap();

        let second = fresh(&first).await;
        let mut session = second.load("resume").await.unwrap();
        let before = std::fs::read(second.log_path("resume")).unwrap();
        session.messages.push(TranscriptMessage::user_text("more"));
        second.save(&session).await.unwrap();
        let after = std::fs::read(second.log_path("resume")).unwrap();
        assert!(after.starts_with(&before));
        assert_eq!(
            after[before.len()..]
                .iter()
                .filter(|&&b| b == b'\n')
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn a_save_without_a_load_still_appends() {
        let dir = tempfile::tempdir().unwrap();
        let first = store_in(&dir);
        let mut session = make_session("blind", "/p", 10);
        first.save(&session).await.unwrap();
        let before = std::fs::read(first.log_path("blind")).unwrap();

        let second = fresh(&first).await;
        session.messages.push(TranscriptMessage::user_text("more"));
        second.save(&session).await.unwrap();
        let after = std::fs::read(first.log_path("blind")).unwrap();
        assert!(after.starts_with(&before));
        assert_eq!(second.load("blind").await.unwrap().messages.len(), 3);
    }

    #[tokio::test]
    async fn a_save_after_the_log_vanished_writes_it_again_in_full() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("gone", "/p", 10);
        store.save(&session).await.unwrap();
        std::fs::remove_file(store.log_path("gone")).unwrap();
        session.messages.push(TranscriptMessage::user_text("after"));
        store.save(&session).await.unwrap();
        assert_eq!(store.load("gone").await.unwrap().messages.len(), 3);
    }

    #[tokio::test]
    async fn concurrent_saves_of_one_session_do_not_interleave() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(store_in(&dir));
        let mut session = make_session("race", "/p", 10);
        store.save(&session).await.unwrap();
        for i in 0..20 {
            session
                .messages
                .push(TranscriptMessage::user_text(format!("m{i}")));
        }
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let store = store.clone();
            let session = session.clone();
            tasks.push(tokio::spawn(
                async move { store.save(&session).await.unwrap() },
            ));
        }
        for task in tasks {
            task.await.unwrap();
        }
        let loaded = fresh(&store).await.load("race").await.unwrap();
        assert_eq!(loaded.messages.len(), 22);
        let lines = log_lines(&store, "race");
        assert_eq!(lines.len(), 23, "header plus each message once");
    }

    // Torn writes

    #[tokio::test]
    async fn a_torn_last_line_is_ignored_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("torn", "/p", 10);
        session
            .messages
            .push(TranscriptMessage::user_text("the last one"));
        store.save(&session).await.unwrap();

        let path = store.log_path("torn");
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() - 20]).unwrap();

        let loaded = fresh(&store).await.load("torn").await.unwrap();
        assert_eq!(loaded.messages.len(), 2);
    }

    #[tokio::test]
    async fn appending_after_a_torn_line_does_not_corrupt_the_new_record() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("heal", "/p", 10);
        session.messages.push(TranscriptMessage::user_text("lost"));
        store.save(&session).await.unwrap();
        let path = store.log_path("heal");
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() - 20]).unwrap();

        // A restarted daemon: load, then add a message.
        let restarted = fresh(&store).await;
        let mut loaded = restarted.load("heal").await.unwrap();
        assert_eq!(loaded.messages.len(), 2);
        loaded.messages.push(TranscriptMessage::user_text("kept"));
        restarted.save(&loaded).await.unwrap();

        let again = fresh(&restarted).await.load("heal").await.unwrap();
        assert_eq!(again.messages.len(), 3);
        assert!(matches!(
            &again.messages[2].content[0],
            ContentBlock::Text { text } if text == "kept"
        ));
    }

    #[tokio::test]
    async fn a_log_cut_at_every_byte_still_loads_or_fails_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("cut", "/p", 10);
        session.messages.push(TranscriptMessage::user_text("tail"));
        store.save(&session).await.unwrap();
        let bytes = std::fs::read(store.log_path("cut")).unwrap();
        let header_end = bytes.iter().position(|&b| b == b'\n').unwrap();

        for cut in 0..bytes.len() {
            let replayed = log::replay("cut", &bytes[..cut]);
            if cut < header_end {
                // The header itself is torn: not a session yet.
                assert!(replayed.is_err(), "cut at {cut}");
            } else {
                let replayed = replayed.unwrap_or_else(|e| panic!("cut at {cut}: {e}"));
                assert!(replayed.record.messages.len() <= 3);
            }
        }
    }

    // The layout before the session directories

    /// A flat session as the layout before this one wrote it:
    /// `sessions/<id>.jsonl`, with the log of `record` in it.
    fn write_flat(sessions: &Path, record: &SessionRecord) {
        std::fs::create_dir_all(sessions).unwrap();
        std::fs::write(
            sessions.join(format!("{}.jsonl", record.id)),
            new_log(record),
        )
        .unwrap();
    }

    fn write_legacy(sessions: &Path, id: &str, json: &str) {
        std::fs::create_dir_all(sessions).unwrap();
        std::fs::write(sessions.join(format!("{id}.json")), json).unwrap();
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// The fixtures must be byte for byte what the old `save` wrote:
    /// `serde_json::to_string` of the record, which the new fields leave
    /// alone while they are unset. If this fails, the fixture is not a
    /// faithful old file.
    #[test]
    fn the_legacy_fixtures_are_what_the_old_code_wrote() {
        for json in [LEGACY_FULL, LEGACY_MINIMAL] {
            let record: SessionRecord = serde_json::from_str(json).unwrap();
            let written = serde_json::to_string(&record).unwrap();
            let fixture_value: Value = serde_json::from_str(json).unwrap();
            let written_value: Value = serde_json::from_str(&written).unwrap();
            // Older files lack fields added since; they read back as
            // defaults and are written out in full.
            let missing: Vec<&String> = written_value
                .as_object()
                .unwrap()
                .keys()
                .filter(|k| fixture_value.get(k.as_str()).is_none())
                .collect();
            if json == LEGACY_FULL {
                assert!(missing.is_empty(), "fixture lacks {missing:?}");
                assert_eq!(written, json.trim_end());
            }
        }
    }

    #[tokio::test]
    async fn a_flat_log_moves_into_its_workspace_directory_once() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let mut record = make_session("flat-1", "/home/dev/shop", 700);
        record.title = Some(SessionTitle::user("kept name"));
        write_flat(&sessions, &record);
        let flat_bytes = std::fs::read(sessions.join("flat-1.jsonl")).unwrap();

        let store = SessionStore::new(sessions.clone());
        let loaded = store.load("flat-1").await.unwrap();
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(&record).unwrap(),
            "the moved log replays to the same session"
        );

        let moved = sessions.join("_home_dev_shop/flat-1");
        assert_eq!(std::fs::read(moved.join(LOG_FILE)).unwrap(), flat_bytes);
        assert!(!sessions.join("flat-1.jsonl").exists());
        assert_eq!(names_in(&sessions), vec!["_home_dev_shop"]);
    }

    #[tokio::test]
    async fn a_session_from_before_the_move_continues_in_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        write_flat(&sessions, &make_session("flat-2", "/w", 5));

        let store = SessionStore::new(sessions.clone());
        let mut session = store.load("flat-2").await.unwrap();
        session
            .messages
            .push(TranscriptMessage::user_text("carry on"));
        store.save(&session).await.unwrap();

        let again = fresh(&store).await.load("flat-2").await.unwrap();
        assert_eq!(again.messages.len(), 3);
        assert_eq!(again.messages[..2].len(), 2);
        assert_eq!(
            log_lines(&store, "flat-2").len(),
            4,
            "appended, not rewritten"
        );
    }

    #[tokio::test]
    async fn tool_output_and_the_plan_move_with_their_session() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let spill = dir.path().join("tool_outputs");
        let plans = dir.path().join("plans");
        write_flat(&sessions, &make_session("s1", "/w", 5));
        std::fs::create_dir_all(spill.join("s1/jobs")).unwrap();
        std::fs::write(spill.join("s1/call-1.txt"), "big output").unwrap();
        std::fs::write(spill.join("s1/jobs/job_1.log"), "job").unwrap();
        std::fs::create_dir_all(plans.join("s1")).unwrap();
        std::fs::write(plans.join("s1/plan.md"), "the plan").unwrap();
        // Another session's output stays where it is.
        std::fs::create_dir_all(spill.join("other")).unwrap();
        std::fs::write(spill.join("other/x.txt"), "x").unwrap();

        let store = SessionStore::new(sessions.clone()).with_legacy_dirs(LegacyDirs {
            tool_outputs: Some(spill.clone()),
            plans: Some(plans.clone()),
        });
        store.ensure_dirs().await.unwrap();

        let home = sessions.join("_w/s1");
        assert_eq!(store.session_dir("s1").unwrap(), home);
        assert_eq!(
            std::fs::read_to_string(store.tool_output_dir("s1").join("call-1.txt")).unwrap(),
            "big output"
        );
        assert_eq!(
            std::fs::read_to_string(store.tool_output_dir("s1").join("jobs/job_1.log")).unwrap(),
            "job"
        );
        assert_eq!(
            std::fs::read_to_string(store.plan_path("s1")).unwrap(),
            "the plan"
        );
        assert!(!spill.join("s1").exists());
        assert!(!plans.join("s1").exists());
        assert!(spill.join("other/x.txt").exists());
    }

    #[tokio::test]
    async fn a_single_file_session_is_converted_and_its_original_kept() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        write_legacy(&sessions, LEGACY_FULL_ID, LEGACY_FULL);
        write_legacy(&sessions, LEGACY_MINIMAL_ID, LEGACY_MINIMAL);

        let store = SessionStore::new(sessions.clone());
        let full = store.load(LEGACY_FULL_ID).await.unwrap();
        assert_eq!(full.messages.len(), 4);
        assert_eq!(full.working_dir.as_deref(), Some("/home/dev/shop"));
        assert_eq!(full.usage_total.input_tokens, 1200);
        assert_eq!(full.last_context_tokens, 2100);
        assert_eq!(full.monitors.len(), 1);
        assert_eq!(
            full.reasoning_effort,
            Some(rb_schema::model::ReasoningEffort::High)
        );
        assert_eq!(full.title, None);
        let minimal = store.load(LEGACY_MINIMAL_ID).await.unwrap();
        assert_eq!(minimal.messages.len(), 2);

        // The log replays to what the old file held, and the old file is in
        // the session's directory, which nothing reads.
        let old: SessionRecord = serde_json::from_str(LEGACY_FULL).unwrap();
        assert_eq!(
            serde_json::to_value(&full).unwrap()["messages"],
            serde_json::to_value(&old).unwrap()["messages"]
        );
        let home = store.session_dir(LEGACY_FULL_ID).unwrap();
        assert_eq!(
            std::fs::read_to_string(home.join(layout::IMPORTED_FILE)).unwrap(),
            LEGACY_FULL
        );
        assert!(!sessions.join(format!("{LEGACY_FULL_ID}.json")).exists());
        assert_eq!(names_in(&sessions).len(), 2, "two workspace directories");
    }

    #[tokio::test]
    async fn the_old_backups_of_a_converted_session_go_into_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        write_flat(&sessions, &make_session("conv", "/w", 5));
        std::fs::write(sessions.join("conv.json.bak"), "first original").unwrap();
        std::fs::write(sessions.join("conv.json.bak1"), "second original").unwrap();

        let store = SessionStore::new(sessions.clone());
        store.ensure_dirs().await.unwrap();
        let home = store.session_dir("conv").unwrap();
        let mut kept: Vec<String> = names_in(&home)
            .into_iter()
            .filter(|n| n.starts_with("imported"))
            .collect();
        kept.sort();
        assert_eq!(kept, vec!["imported.json", "imported.json.1"]);
        assert_eq!(names_in(&sessions), vec!["_w"]);
    }

    #[tokio::test]
    async fn a_log_without_a_header_moves_too_and_is_reported_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(sessions.join("junk.jsonl"), "garbage, no header\n").unwrap();
        write_flat(&sessions, &make_session("good", "/p", 5));

        let store = SessionStore::new(sessions.clone());
        assert_eq!(store.list().await.unwrap().len(), 1);
        assert!(sessions.join("-/junk").join(LOG_FILE).exists());
        assert!(store.load("junk").await.is_err());
    }

    #[tokio::test]
    async fn a_second_start_has_nothing_left_to_move() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        write_flat(&sessions, &make_session("once", "/w", 5));
        let first = SessionStore::new(sessions.clone());
        first.ensure_dirs().await.unwrap();
        let before = names_in(&sessions);
        let second = SessionStore::new(sessions.clone());
        second.ensure_dirs().await.unwrap();
        assert_eq!(names_in(&sessions), before);
        assert_eq!(second.list().await.unwrap().len(), 1);
    }

    /// An older daemon that keeps serving a session after a newer binary
    /// moved its log rewrites the whole session to the flat name. The move
    /// that follows must keep those turns.
    #[tokio::test]
    async fn a_flat_log_with_later_turns_replaces_the_moved_log() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let store = SessionStore::new(sessions.clone());
        store.save(&make_session("dup", "/w", 5)).await.unwrap();
        store.release("dup").await;
        let mut later = make_session("dup", "/w", 99);
        later
            .messages
            .push(TranscriptMessage::user_text("written after the move"));
        write_flat(&sessions, &later);

        let again = SessionStore::new(sessions.clone());
        again.ensure_dirs().await.unwrap();
        assert!(!sessions.join("dup.jsonl").exists());
        let kept = again.peek("dup").await.unwrap();
        assert_eq!(kept.messages.len(), later.messages.len());
        assert_eq!(kept.updated_at, 99);
        // The log it replaced is kept, not deleted.
        let home = sessions.join("_w/dup");
        let aside = std::fs::read_to_string(home.join(layout::SUPERSEDED_FILE)).unwrap();
        assert!(!aside.contains("written after the move"));
        assert_eq!(again.list().await.unwrap().len(), 1);
    }

    /// A session saved a moment ago has its lock held for a few milliseconds
    /// more by a child some other thread forked meanwhile and that has not
    /// exec'd yet. The move out of the flat layout waits that out, as a save
    /// does, and does not leave the session behind for the next start.
    #[tokio::test]
    async fn a_move_waits_out_a_lock_let_go_a_moment_later() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let store = SessionStore::new(sessions.clone());
        store.save(&make_session("dup", "/w", 5)).await.unwrap();
        store.release("dup").await;
        let mut later = make_session("dup", "/w", 99);
        later
            .messages
            .push(TranscriptMessage::user_text("written after the move"));
        write_flat(&sessions, &later);
        // The save's own lock may still be held by a forked child: wait.
        let held = lock::acquire_blocking(&sessions.join("_w/dup"), "dup").unwrap();
        std::thread::spawn(move || {
            #[expect(
                clippy::disallowed_methods,
                reason = "ratchet: a test sleeps instead of waiting on a signal"
            )]
            std::thread::sleep(std::time::Duration::from_millis(10));
            drop(held);
        });

        let again = SessionStore::new(sessions.clone());
        again.ensure_dirs().await.unwrap();

        assert!(!sessions.join("dup.jsonl").exists(), "the flat log moved");
        assert_eq!(again.peek("dup").await.unwrap().updated_at, 99);
    }

    #[tokio::test]
    async fn a_stale_flat_log_is_set_aside_and_the_directory_wins() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let store = SessionStore::new(sessions.clone());
        store.save(&make_session("dup", "/w", 5)).await.unwrap();
        store.release("dup").await;
        let mut stale = make_session("dup", "/w", 1);
        stale.messages.truncate(1);
        write_flat(&sessions, &stale);

        let again = SessionStore::new(sessions.clone());
        again.ensure_dirs().await.unwrap();
        assert!(!sessions.join("dup.jsonl").exists());
        assert_eq!(again.peek("dup").await.unwrap().updated_at, 5);
        assert!(
            sessions
                .join("_w/dup")
                .join(layout::SUPERSEDED_FILE)
                .exists()
        );
    }

    #[tokio::test]
    async fn every_rewrite_of_the_flat_file_is_folded_in_on_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let store = SessionStore::new(sessions.clone());
        store.save(&make_session("dup", "/w", 5)).await.unwrap();
        store.release("dup").await;
        for round in 1..=2u64 {
            let mut later = make_session("dup", "/w", 5 + round);
            for n in 0..round {
                later
                    .messages
                    .push(TranscriptMessage::user_text(format!("turn {n}")));
            }
            write_flat(&sessions, &later);
            let fresh = SessionStore::new(sessions.clone());
            fresh.ensure_dirs().await.unwrap();
            assert!(!sessions.join("dup.jsonl").exists());
            assert_eq!(fresh.peek("dup").await.unwrap().updated_at, 5 + round);
        }
        let home = sessions.join("_w/dup");
        assert!(home.join("superseded.jsonl.1").exists());
    }

    // Ids

    #[tokio::test]
    async fn ids_that_are_not_file_names_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        for bad in ["", "../x", "a/b", "a.b", "x y", &"a".repeat(129)] {
            assert!(store.load(bad).await.is_err(), "load {bad:?}");
            assert!(store.delete(bad).await.is_err(), "delete {bad:?}");
            assert!(store.rename(bad, "t").await.is_err(), "rename {bad:?}");
            assert!(!store.exists(bad).await, "exists {bad:?}");
            let mut session = make_session("ok", "/p", 1);
            session.id = bad.to_string();
            assert!(store.save(&session).await.is_err(), "save {bad:?}");
        }
        assert!(is_valid_id("0f8fad5b-d9cb-469f-a165-70867728950e"));
    }

    // Index

    #[tokio::test]
    async fn the_list_has_title_preview_count_and_directory() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("one", "/p", 50);
        session.messages = vec![
            TranscriptMessage::user_text("Fix the flaky test in ci"),
            TranscriptMessage::assistant_text("Found the race.\nIt is in the setup."),
        ];
        store.save(&session).await.unwrap();

        let list = store.list().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "one");
        assert_eq!(list[0].title, None);
        assert_eq!(list[0].first_prompt, "Fix the flaky test in ci");
        assert_eq!(list[0].preview, "Found the race. It is in the setup.");
        assert_eq!(list[0].message_count, 2);
        assert_eq!(list[0].updated_at, 50);
        assert_eq!(list[0].working_dir.as_deref(), Some("/p"));
        assert_eq!(list[0].model_name, "claude-3");
    }

    #[tokio::test]
    async fn the_first_prompt_is_listed_as_soon_as_it_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = SessionRecord::new("p", "m", "/w");
        store.save(&session).await.unwrap();
        assert_eq!(store.list().await.unwrap()[0].display_title(), "(untitled)");

        session
            .messages
            .push(TranscriptMessage::user_text("Plan the migration"));
        store.save(&session).await.unwrap();
        let entry = store.list().await.unwrap().remove(0);
        assert_eq!(entry.first_prompt, "Plan the migration");
        assert_eq!(entry.display_title(), "Plan the migration");
    }

    #[tokio::test]
    async fn the_list_is_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        for (id, at) in [("a", 10), ("b", 30), ("c", 20)] {
            store.save(&make_session(id, "/p", at)).await.unwrap();
        }
        let ids: Vec<String> = store
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(ids, vec!["b", "c", "a"]);
    }

    #[tokio::test]
    async fn the_list_is_written_to_the_index_file_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("a", "/p", 10)).await.unwrap();
        store.list().await.unwrap();
        assert!(store.sessions_dir().join(index::INDEX_FILE).exists());

        // A new process reads the file, so it need not open the log.
        let fresh = fresh(&store).await;
        let from_file = index::read_file(fresh.sessions_dir()).await;
        assert_eq!(from_file.len(), 1);
        assert_eq!(from_file[0].id, "a");
    }

    #[tokio::test]
    async fn listing_does_not_open_sessions_whose_index_entry_is_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("a", "/p", 10)).await.unwrap();
        store.list().await.unwrap();
        store.flush().await;

        let probe = Arc::new(CountOpens::default());
        let reader = fresh(&store).await.with_probe(probe.clone());
        assert_eq!(reader.list().await.unwrap().len(), 1);
        assert_eq!(probe.opens(), 0, "the fresh entry stands in for the log");

        // The probe sees an open when the index cannot answer.
        std::fs::remove_file(store.sessions_dir().join(index::INDEX_FILE)).unwrap();
        let probe = Arc::new(CountOpens::default());
        let rebuilt = fresh(&store).await.with_probe(probe.clone());
        assert_eq!(rebuilt.list().await.unwrap().len(), 1);
        assert_eq!(probe.opens(), 1, "without the index the log is read");
    }

    #[tokio::test]
    async fn a_missing_index_is_rebuilt_from_the_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("a", "/p", 10)).await.unwrap();
        store.save(&make_session("b", "/q", 20)).await.unwrap();
        let mut talked = make_session("c", "/r", 30);
        talked.messages = vec![
            TranscriptMessage::user_text("hello"),
            TranscriptMessage::assistant_text("hi"),
        ];
        store.save(&talked).await.unwrap();
        store.list().await.unwrap();
        std::fs::remove_file(store.sessions_dir().join(index::INDEX_FILE)).unwrap();

        let fresh = fresh(&store).await;
        let list = fresh.list().await.unwrap();
        assert_eq!(list.len(), 3);
        let talked = list.iter().find(|e| e.id == "c").unwrap();
        assert_eq!(talked.display_title(), "hello");
        assert_eq!(talked.preview, "hi");
        assert!(store.sessions_dir().join(index::INDEX_FILE).exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_listings_leave_a_valid_index() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(store_in(&dir));
        for i in 0..20 {
            store
                .save(&make_session(&format!("s{i:02}"), "/p", i))
                .await
                .unwrap();
        }
        let mut tasks = Vec::new();
        for _ in 0..16 {
            let store = store.clone();
            tasks.push(tokio::spawn(
                async move { store.list().await.unwrap().len() },
            ));
        }
        for task in tasks {
            assert_eq!(task.await.unwrap(), 20);
        }
        assert_eq!(index::read_file(store.sessions_dir()).await.len(), 20);
        let leftovers: Vec<String> = std::fs::read_dir(store.sessions_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[tokio::test]
    async fn a_damaged_index_is_rebuilt() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("a", "/p", 10)).await.unwrap();
        store.list().await.unwrap();
        std::fs::write(store.sessions_dir().join(index::INDEX_FILE), "{ broken").unwrap();

        let fresh = fresh(&store).await;
        let list = fresh.list().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].message_count, 2);
        let rewritten = index::read_file(fresh.sessions_dir()).await;
        assert_eq!(rewritten.len(), 1);
    }

    #[tokio::test]
    async fn a_stale_index_entry_is_rebuilt() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("a", "/p", 10);
        store.save(&session).await.unwrap();
        store.list().await.unwrap();

        // Another process appends to the log: the file in the index no
        // longer matches the file on disk.
        let other = fresh(&store).await;
        session
            .messages
            .push(TranscriptMessage::assistant_text("newer answer"));
        session.updated_at = 40;
        other.save(&session).await.unwrap();

        let list = fresh(&store).await.list().await.unwrap();
        assert_eq!(list[0].message_count, 3);
        assert_eq!(list[0].preview, "newer answer");
        assert_eq!(list[0].updated_at, 40);
    }

    #[tokio::test]
    async fn a_session_deleted_by_hand_leaves_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("a", "/p", 10)).await.unwrap();
        store.save(&make_session("b", "/p", 20)).await.unwrap();
        store.list().await.unwrap();
        std::fs::remove_file(store.log_path("a")).unwrap();
        let ids: Vec<String> = store
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(ids, vec!["b"]);
        assert_eq!(index::read_file(store.sessions_dir()).await.len(), 1);
    }

    #[tokio::test]
    async fn files_that_are_not_sessions_are_not_listed() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("a", "/p", 10)).await.unwrap();
        std::fs::write(store.sessions_dir().join("notes.txt"), "x").unwrap();
        std::fs::write(store.sessions_dir().join("b.jsonl.tmp"), "x").unwrap();
        std::fs::write(store.sessions_dir().join("c.json.bak"), "{}").unwrap();
        std::fs::write(store.sessions_dir().join("bad id.json"), "{}").unwrap();
        std::fs::write(store.sessions_dir().join("broken.json"), "{ nope").unwrap();
        let ids: Vec<String> = store
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(ids, vec!["a"]);
    }

    #[tokio::test]
    async fn resolve_takes_an_exact_id_or_a_unique_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        for id in ["abc111", "abc222", "xyz999"] {
            store.save(&make_session(id, "/p", 1)).await.unwrap();
        }
        assert_eq!(store.resolve("xyz").await.unwrap().id, "xyz999");
        assert_eq!(store.resolve("abc111").await.unwrap().id, "abc111");
        assert_eq!(store.resolve("abc111").await.unwrap().message_count, 2);
        assert!(
            store
                .resolve("abc")
                .await
                .unwrap_err()
                .to_string()
                .contains("2 sessions")
        );
        assert!(store.resolve("nope").await.is_err());
        assert!(store.resolve("").await.is_err());
    }

    #[tokio::test]
    async fn descendants_follow_parent_links_through_children() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("lead", "/p", 5)).await.unwrap();
        for (id, parent) in [("kid1", "lead"), ("kid2", "lead"), ("grandkid", "kid1")] {
            let mut s = make_session(id, "/p", 4);
            s.parent_id = Some(parent.to_string());
            store.save(&s).await.unwrap();
        }
        store.save(&make_session("other", "/p", 3)).await.unwrap();

        let mut found = store.descendants("lead").await.unwrap();
        found.sort();
        assert_eq!(found, vec!["grandkid", "kid1", "kid2"]);
        assert_eq!(store.descendants("kid1").await.unwrap(), vec!["grandkid"]);
        assert!(store.descendants("other").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_unreadable_session_is_not_read_again_until_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("good", "/p", 1)).await.unwrap();
        let bad = store.sessions_dir().join("_p/bad");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join(LOG_FILE), "no header here\n").unwrap();

        assert_eq!(store.list().await.unwrap().len(), 1);
        assert!(
            store
                .shared
                .index
                .lock()
                .unwrap()
                .unreadable
                .contains_key("bad"),
            "remembered as unreadable"
        );
        assert_eq!(store.list().await.unwrap().len(), 1);

        // Someone fixes the file: it is a different file now.
        let fixed = make_session("bad", "/p", 9);
        std::fs::remove_file(bad.join(LOG_FILE)).unwrap();
        store.save(&fixed).await.unwrap();
        let ids: Vec<String> = store
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(ids, vec!["bad", "good"]);
        assert!(store.shared.index.lock().unwrap().unreadable.is_empty());
    }

    #[tokio::test]
    async fn a_failed_append_is_reported_and_the_next_save_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("flaky", "/p", 10);
        store.save(&session).await.unwrap();
        let log = store.log_path("flaky");

        // A directory where the log was cannot be opened for append (EISDIR)
        // for any user, root included.
        let aside = log.with_extension("aside");
        std::fs::rename(&log, &aside).unwrap();
        std::fs::create_dir(&log).unwrap();
        session
            .messages
            .push(TranscriptMessage::user_text("while the log is unwritable"));
        assert!(store.save(&session).await.is_err());
        std::fs::remove_dir(&log).unwrap();
        std::fs::rename(&aside, &log).unwrap();

        session.messages.push(TranscriptMessage::user_text("after"));
        store.save(&session).await.unwrap();
        let loaded = fresh(&store).await.load("flaky").await.unwrap();
        let ids: Vec<&str> = loaded.messages.iter().map(|m| m.id.as_str()).collect();
        let expected: Vec<&str> = session.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, expected, "each message exactly once");
    }

    // Rename

    #[tokio::test]
    async fn rename_sets_the_title_and_it_survives_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("r", "/p", 10)).await.unwrap();
        let title = store.rename("r", "  Release\nprep  ").await.unwrap();
        assert_eq!(title, "Release prep");
        assert_eq!(
            store.list().await.unwrap()[0].title,
            Some(SessionTitle::user("Release prep"))
        );

        let fresh = fresh(&store).await;
        assert_eq!(
            fresh.load("r").await.unwrap().title,
            Some(SessionTitle::user("Release prep"))
        );
        assert_eq!(
            fresh.list().await.unwrap()[0].title,
            Some(SessionTitle::user("Release prep"))
        );
    }

    fn snapshot(text: &str) -> rb_schema::prompt::PromptSnapshot {
        use rb_schema::prompt::{Band, PromptSectionInfo, PromptSnapshot, Shape, SnapshotBlock};
        PromptSnapshot {
            shape: Shape::TopLevel,
            agent: None,
            blocks: vec![SnapshotBlock {
                band: Band::Role,
                text: text.to_string(),
                cache: true,
            }],
            sections: vec![PromptSectionInfo {
                id: "core.base".to_string(),
                band: Band::Role,
                owner: rb_schema::registry::Origin::new(rb_schema::registry::Layer::Builtin),
                replaced: None,
                shadowed: Vec::new(),
                offered: Vec::new(),
                bytes: text.len() as u64,
                sha256: format!("{:064}", text.len()),
                omitted: None,
            }],
            conflicts: Vec::new(),
            dropped: Vec::new(),
            plugins: vec!["git".to_string()],
            texts: Vec::new(),
            fallbacks: Vec::new(),
        }
    }

    /// The prompt has records of its own, written when it changes: a meta
    /// record, rewritten on every change of usage, does not carry it.
    #[tokio::test]
    async fn the_prompt_is_logged_once_per_change_and_comes_back_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("p", "/p", 10);
        session.prompt = Some(snapshot("first prompt"));
        store.save(&session).await.unwrap();
        session
            .messages
            .push(TranscriptMessage::assistant_text("answer"));
        session.usage_total.input_tokens += 5;
        store.save(&session).await.unwrap();

        let prompts = |store: &SessionStore| {
            log_lines(store, "p")
                .iter()
                .filter(|line| line.contains("first prompt") || line.contains("second prompt"))
                .count()
        };
        assert_eq!(prompts(&store), 1, "unchanged, not written again");
        assert!(
            log_lines(&store, "p")
                .iter()
                .filter(|line| line.contains("\"t\":\"meta\""))
                .all(|line| !line.contains("first prompt"))
        );

        session.prompt = Some(snapshot("second prompt, longer"));
        session.prompt_epochs.push(rb_schema::prompt::PromptEpoch {
            at_message: 3,
            reason: rb_schema::prompt::EpochReason::Reload,
        });
        store.save(&session).await.unwrap();
        assert_eq!(prompts(&store), 2);

        let loaded = fresh(&store).await.load("p").await.unwrap();
        assert_eq!(loaded.prompt, Some(snapshot("second prompt, longer")));
        assert_eq!(loaded.prompt_epochs.len(), 1);
    }

    #[tokio::test]
    async fn a_save_from_a_stale_record_does_not_undo_a_rename() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("r", "/p", 10);
        store.save(&session).await.unwrap();
        // A turn holds `session`, which has no title, while the user renames.
        store.rename("r", "Named").await.unwrap();
        session
            .messages
            .push(TranscriptMessage::assistant_text("answer"));
        store.save(&session).await.unwrap();

        assert_eq!(
            store.list().await.unwrap()[0].title,
            Some(SessionTitle::user("Named"))
        );
        let fresh = fresh(&store).await;
        assert_eq!(
            fresh.load("r").await.unwrap().title,
            Some(SessionTitle::user("Named"))
        );
        assert_eq!(fresh.load("r").await.unwrap().messages.len(), 3);
    }

    #[tokio::test]
    async fn rename_of_a_session_from_before_the_move_works() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        write_flat(&sessions, &make_session("old", "/w", 10));
        let store = SessionStore::new(sessions);
        store.rename("old", "Old chat").await.unwrap();
        let loaded = store.load("old").await.unwrap();
        assert_eq!(loaded.title, Some(SessionTitle::user("Old chat")));
        assert_eq!(loaded.messages.len(), 2);
    }

    #[tokio::test]
    async fn an_automatic_title_never_replaces_the_users() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("t", "/p", 10)).await.unwrap();

        let auto = store
            .set_title("t", SessionTitle::auto("Fix the parser"))
            .await
            .unwrap();
        assert_eq!(auto, SessionTitle::auto("Fix the parser"));
        // The user renames over it.
        store.rename("t", "My name").await.unwrap();
        // A later automatic title is refused and the user's name is kept.
        let kept = store
            .set_title("t", SessionTitle::auto("Something else"))
            .await
            .unwrap();
        assert_eq!(kept, SessionTitle::user("My name"));
        // An automatic title may replace an automatic one.
        let other = store.save(&make_session("u", "/p", 10)).await;
        other.unwrap();
        store
            .set_title("u", SessionTitle::auto("one"))
            .await
            .unwrap();
        store
            .set_title("u", SessionTitle::auto("two"))
            .await
            .unwrap();

        let fresh = fresh(&store).await;
        assert_eq!(
            fresh.load("t").await.unwrap().title,
            Some(SessionTitle::user("My name"))
        );
        assert_eq!(
            fresh.load("u").await.unwrap().title,
            Some(SessionTitle::auto("two"))
        );
    }

    #[tokio::test]
    async fn rename_rejects_an_empty_title_and_a_missing_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("r", "/p", 10)).await.unwrap();
        assert!(store.rename("r", "  \n ").await.is_err());
        assert!(store.rename("ghost", "name").await.is_err());
    }

    #[tokio::test]
    async fn a_long_title_is_cut() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("r", "/p", 10)).await.unwrap();
        let title = store.rename("r", &"word ".repeat(100)).await.unwrap();
        assert_eq!(title.chars().count(), RENAME_MAX);
    }

    // Delete

    #[tokio::test]
    async fn delete_removes_the_whole_session_directory() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("keep", "/p", 10)).await.unwrap();
        store.save(&make_session("gone", "/q", 20)).await.unwrap();
        let home = store.session_dir("gone").unwrap();
        // What else a session keeps in its directory goes with it.
        std::fs::create_dir_all(store.tool_output_dir("gone")).unwrap();
        std::fs::write(store.tool_output_dir("gone").join("c.txt"), "x").unwrap();
        std::fs::create_dir_all(store.plan_path("gone").parent().unwrap()).unwrap();
        std::fs::write(store.plan_path("gone"), "plan").unwrap();
        assert_eq!(store.list().await.unwrap().len(), 2);

        store.delete("gone").await.unwrap();

        assert!(!home.exists());
        assert!(
            !home.parent().unwrap().exists(),
            "the workspace's last session"
        );
        assert!(!store.exists("gone").await);
        let ids: Vec<String> = store
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(ids, vec!["keep"]);
        assert!(store.load("gone").await.is_err());
    }

    #[tokio::test]
    async fn delete_of_a_missing_session_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        assert!(
            store
                .delete("ghost")
                .await
                .unwrap_err()
                .to_string()
                .contains("no such session")
        );
    }

    #[tokio::test]
    async fn a_session_saved_again_after_delete_starts_a_new_log() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let session = make_session("again", "/p", 10);
        store.save(&session).await.unwrap();
        store.delete("again").await.unwrap();
        store.save(&session).await.unwrap();
        assert_eq!(store.load("again").await.unwrap().messages.len(), 2);
        assert_eq!(log_lines(&store, "again").len(), 3);
    }

    // The directory of a session, and its lock

    #[tokio::test]
    async fn a_session_lives_in_the_directory_of_its_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store
            .save(&make_session("w1", "/home/dev/shop", 5))
            .await
            .unwrap();
        let home = store.sessions_dir().join("_home_dev_shop/w1");
        assert_eq!(store.session_dir("w1").unwrap(), home);
        assert_eq!(names_in(&home), vec![layout::LOCK_FILE, LOG_FILE]);
        assert_eq!(store.log_path("w1"), home.join(LOG_FILE));
        assert_eq!(store.plan_path("w1"), home.join("plan/plan.md"));
        assert_eq!(store.tool_output_dir("w1"), home.join("tool_outputs"));

        // A new process finds it by its id alone.
        let other = fresh(&store).await;
        assert_eq!(other.session_dir("w1").unwrap(), home);
        assert!(other.exists("w1").await);
        assert_eq!(other.peek("w1").await.unwrap().messages.len(), 2);
    }

    #[tokio::test]
    async fn sessions_of_two_projects_get_two_workspace_directories() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("a", "/p/one", 1)).await.unwrap();
        store.save(&make_session("b", "/p/two", 2)).await.unwrap();
        let mut none = make_session("c", "/x", 3);
        none.working_dir = None;
        store.save(&none).await.unwrap();
        assert_eq!(
            names_in(store.sessions_dir()),
            vec!["-", "_p_one", "_p_two"]
        );
        assert_eq!(store.list().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_second_writer_gets_a_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let first = store_in(&dir);
        let session = make_session("busy", "/p", 10);
        first.save(&session).await.unwrap();

        // A second daemon on the same data directory.
        let second = SessionStore::new(first.sessions_dir().to_path_buf());
        let err = second.load("busy").await.unwrap_err();
        let locked = err.downcast_ref::<SessionLocked>().expect("a typed error");
        assert_eq!(locked.session_id, "busy");
        assert_eq!(locked.holder, Some(std::process::id()));
        let message = err.to_string();
        assert!(message.contains("busy"), "{message}");
        assert!(message.contains("open in another process"), "{message}");
        assert!(message.contains(layout::LOCK_FILE), "{message}");
        assert!(second.save(&session).await.is_err());
        assert!(second.rename("busy", "x").await.is_err());
        assert!(second.delete("busy").await.is_err());
        assert!(
            second.exists("busy").await,
            "a failed delete removes nothing"
        );
        // The first writer is not disturbed.
        first.save(&session).await.unwrap();

        // Reading takes no lock.
        assert_eq!(second.peek("busy").await.unwrap().messages.len(), 2);
        assert_eq!(second.list().await.unwrap().len(), 1);

        // Once the first lets go, the second may write, and the first may
        // not.
        first.release("busy").await;
        let mut loaded = second.load("busy").await.unwrap();
        loaded.messages.push(TranscriptMessage::user_text("mine"));
        second.save(&loaded).await.unwrap();
        assert!(first.save(&session).await.is_err());
    }

    #[tokio::test]
    async fn a_writer_that_loads_its_own_session_again_is_not_locked_out() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("mine", "/p", 10)).await.unwrap();
        // Two clients resume one session of one daemon.
        store.load("mine").await.unwrap();
        store.load("mine").await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_load_does_not_leave_the_session_locked() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("bad", "/p", 10)).await.unwrap();
        store.release_all().await;
        std::fs::write(store.log_path("bad"), "no header here\n").unwrap();
        let reader = SessionStore::new(store.sessions_dir().to_path_buf());
        assert!(reader.load("bad").await.is_err());
        // Another process can take it.
        assert!(
            lock::acquire(&reader.session_dir("bad").unwrap(), "bad")
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn the_most_recent_session_skips_one_another_process_writes() {
        let dir = tempfile::tempdir().unwrap();
        let first = store_in(&dir);
        first.save(&make_session("old", "/p", 100)).await.unwrap();
        first.release("old").await;
        first.save(&make_session("busy", "/p", 900)).await.unwrap();

        let second = SessionStore::new(first.sessions_dir().to_path_buf());
        let found = second.find_most_recent("/p").await.unwrap().unwrap();
        assert_eq!(found.id, "old");
    }

    #[tokio::test]
    async fn a_released_session_saves_again_by_taking_the_lock_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("r", "/p", 10);
        store.save(&session).await.unwrap();
        store.release("r").await;
        session.messages.push(TranscriptMessage::user_text("more"));
        store.save(&session).await.unwrap();
        assert_eq!(log_lines(&store, "r").len(), 4, "appended, not rewritten");
    }

    #[tokio::test]
    async fn deleting_a_session_this_process_writes_works() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("d", "/p", 10)).await.unwrap();
        store.delete("d").await.unwrap();
        // Its id is free for another process at once.
        let other = SessionStore::new(store.sessions_dir().to_path_buf());
        other.save(&make_session("d", "/p", 11)).await.unwrap();
    }

    // Listing

    #[derive(Default)]
    struct CountOpens(std::sync::atomic::AtomicUsize);

    impl CountOpens {
        fn opens(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }
    }

    impl ReadProbe for CountOpens {
        fn log_opened(&self, _path: &Path) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    use std::sync::atomic::Ordering;

    #[tokio::test]
    async fn listing_500_sessions_reads_the_index_and_opens_no_log() {
        let dir = tempfile::tempdir().unwrap();
        let writer = store_in(&dir);
        for i in 0..500u64 {
            let mut session = make_session(&format!("s{i:03}"), &format!("/w/{}", i % 7), i);
            session.messages[0] =
                TranscriptMessage::user_text(format!("task number {i} marker-{i:03}"));
            writer.save(&session).await.unwrap();
        }
        assert_eq!(writer.list().await.unwrap().len(), 500);
        writer.flush().await;
        writer.release_all().await;

        // A new process lists from the index file.
        let probe = Arc::new(CountOpens::default());
        let reader =
            SessionStore::new(writer.sessions_dir().to_path_buf()).with_probe(probe.clone());
        let listed = reader.list().await.unwrap();
        assert_eq!(listed.len(), 500);
        assert_eq!(listed[0].id, "s499", "newest first");
        assert_eq!(probe.opens(), 0, "no log was opened");
        let found = reader
            .search(&SessionFilter {
                text: Some("marker-042".to_string()),
                ..SessionFilter::default()
            })
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(probe.opens(), 0, "a search reads the index too");

        // One session changed: only its log is read again.
        let mut changed = writer.load("s010").await.unwrap();
        changed.messages.push(TranscriptMessage::user_text("more"));
        writer.save(&changed).await.unwrap();
        writer.flush().await;
        let probe = Arc::new(CountOpens::default());
        let reader =
            SessionStore::new(writer.sessions_dir().to_path_buf()).with_probe(probe.clone());
        assert_eq!(reader.list().await.unwrap().len(), 500);
        assert_eq!(probe.opens(), 0, "the writer kept the index current");
        std::fs::remove_file(writer.sessions_dir().join(index::INDEX_FILE)).unwrap();
        let probe = Arc::new(CountOpens::default());
        let rebuilt =
            SessionStore::new(writer.sessions_dir().to_path_buf()).with_probe(probe.clone());
        assert_eq!(rebuilt.list().await.unwrap().len(), 500);
        assert_eq!(probe.opens(), 500, "without the index every log is read");
    }

    #[tokio::test]
    async fn a_log_that_changed_behind_the_index_is_the_only_one_read() {
        let dir = tempfile::tempdir().unwrap();
        let writer = store_in(&dir);
        for i in 0..20u64 {
            writer
                .save(&make_session(&format!("s{i:02}"), "/w", i))
                .await
                .unwrap();
        }
        writer.list().await.unwrap();
        writer.flush().await;
        writer.release_all().await;

        // Another process appends and exits without writing the index.
        let other = SessionStore::new(writer.sessions_dir().to_path_buf());
        let mut session = other.load("s05").await.unwrap();
        session.messages.push(TranscriptMessage::user_text("later"));
        other.save(&session).await.unwrap();

        let probe = Arc::new(CountOpens::default());
        let reader =
            SessionStore::new(writer.sessions_dir().to_path_buf()).with_probe(probe.clone());
        let listed = reader.list().await.unwrap();
        assert_eq!(probe.opens(), 1);
        assert_eq!(
            listed.iter().find(|e| e.id == "s05").unwrap().message_count,
            3
        );
    }

    #[tokio::test]
    async fn the_saved_mode_of_a_loaded_session_reads_no_log() {
        let dir = tempfile::tempdir().unwrap();
        let writer = store_in(&dir);
        let mut session = make_session("m1", "/w", 1);
        session.permission_mode = Some("plan".into());
        writer.save(&session).await.unwrap();
        writer.release_all().await;

        let probe = Arc::new(CountOpens::default());
        let store =
            SessionStore::new(writer.sessions_dir().to_path_buf()).with_probe(probe.clone());
        store.load("m1").await.unwrap();
        assert_eq!(probe.opens(), 1);
        assert_eq!(
            store.saved_mode("m1").await.unwrap().as_deref(),
            Some("plan")
        );
        store.set_permission_mode("m1", "auto").await.unwrap();
        assert_eq!(
            store.saved_mode("m1").await.unwrap().as_deref(),
            Some("auto")
        );
        assert_eq!(probe.opens(), 1, "the tracked log answers");

        // A session the store does not track is read.
        let reader =
            SessionStore::new(writer.sessions_dir().to_path_buf()).with_probe(probe.clone());
        assert_eq!(
            reader.saved_mode("m1").await.unwrap().as_deref(),
            Some("auto")
        );
        assert_eq!(probe.opens(), 2);
    }
    fn mark(store: &SessionStore, id: &str, n: u32) {
        store
            .append_entry(id, "plugin:a", "mark", serde_json::json!({ "n": n }))
            .unwrap();
    }

    fn marks(record: &SessionRecord) -> Vec<(usize, u64)> {
        record
            .entries
            .iter()
            .filter(|e| e.kind == "mark")
            .map(|e| (e.at_message, e.data["n"].as_u64().unwrap()))
            .collect()
    }

    #[tokio::test]
    async fn plugin_entries_survive_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("keep", "/p", 10)).await.unwrap();
        mark(&store, "keep", 1);
        store
            .edit_entries("keep", |live| {
                live.set_state("plugin:a", "k", serde_json::json!({ "v": [1, 2] }))
            })
            .unwrap();
        store.flush_entries("keep").await.unwrap();

        let loaded = fresh(&store).await.load("keep").await.unwrap();
        assert_eq!(loaded.entries.len(), 2);
        assert_eq!(marks(&loaded)[..1], [(2, 1)]);
        assert_eq!(loaded.entries[1].kind, "__state");
        assert_eq!(loaded.entries[1].data["value"]["v"][1], 2);
    }

    /// A plugin writes while a turn holds the session's record, so a write
    /// reaches the log with no save.
    #[tokio::test]
    async fn an_entry_reaches_the_log_without_a_save() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("flush", "/p", 10)).await.unwrap();
        let before = log_lines(&store, "flush").len();
        mark(&store, "flush", 1);
        assert_eq!(
            log_lines(&store, "flush").len(),
            before,
            "nothing written yet"
        );
        store.flush_entries("flush").await.unwrap();
        let lines = log_lines(&store, "flush");
        assert_eq!(lines.len(), before + 1);
        assert!(
            lines[before].starts_with("{\"t\":\"entry\""),
            "{}",
            lines[before]
        );
        store.flush_entries("flush").await.unwrap();
        assert_eq!(log_lines(&store, "flush").len(), before + 1, "written once");
    }

    #[tokio::test]
    async fn durable_entries_require_a_writable_log_and_survive_record_saves() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        assert!(store.flush_entries_durable("missing").await.is_err());
        let session = make_session("durable-entry", "/p", 10);
        store.save(&session).await.unwrap();
        mark(&store, "durable-entry", 1);
        store.flush_entries_durable("durable-entry").await.unwrap();
        store.save(&session).await.unwrap();
        let loaded = fresh(&store).await.load("durable-entry").await.unwrap();
        assert_eq!(marks(&loaded), vec![(2, 1)]);
    }

    #[tokio::test]
    async fn a_save_carries_the_entries_written_since_the_last() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("carry", "/p", 10);
        store.save(&session).await.unwrap();
        mark(&store, "carry", 1);
        session
            .messages
            .push(rb_schema::transcript::TranscriptMessage::user_text("next"));
        let before = log_lines(&store, "carry").len();
        store.save(&session).await.unwrap();
        assert_eq!(
            log_lines(&store, "carry").len(),
            before + 2,
            "message and entry"
        );
        mark(&store, "carry", 2);

        // Letting the session go writes the second mark, which no save took.
        let loaded = fresh(&store).await.load("carry").await.unwrap();
        assert_eq!(marks(&loaded), [(2, 1), (3, 2)]);
    }

    #[tokio::test]
    async fn an_entry_is_anchored_after_the_messages_saved_so_far() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("anchor", "/p", 10);
        store.save(&session).await.unwrap();
        mark(&store, "anchor", 1);
        session
            .messages
            .push(rb_schema::transcript::TranscriptMessage::user_text("next"));
        store.save(&session).await.unwrap();
        mark(&store, "anchor", 2);
        store.release("anchor").await;

        let loaded = store.load("anchor").await.unwrap();
        assert_eq!(marks(&loaded), [(2, 1), (3, 2)]);
    }

    #[tokio::test]
    async fn a_save_from_a_stale_record_does_not_undo_an_entry() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("stale", "/p", 10);
        store.save(&session).await.unwrap();
        mark(&store, "stale", 1);
        session.last_context_tokens = 77;
        store.save(&session).await.unwrap();
        assert_eq!(store.entries("stale").len(), 1);
        store.release("stale").await;
        assert_eq!(marks(&store.load("stale").await.unwrap()), [(2, 1)]);
    }

    #[tokio::test]
    async fn cutting_the_entries_is_written_and_replays() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("cut", "/p", 10);
        store.save(&session).await.unwrap();
        mark(&store, "cut", 1);
        for text in ["a", "b"] {
            session
                .messages
                .push(rb_schema::transcript::TranscriptMessage::user_text(text));
        }
        store.save(&session).await.unwrap();
        mark(&store, "cut", 2);
        store.flush_entries("cut").await.unwrap();

        store.truncate_entries("cut", 3);
        store.flush_entries("cut").await.unwrap();
        let loaded = fresh(&store).await.load("cut").await.unwrap();
        assert_eq!(marks(&loaded), [(2, 1)]);
    }

    #[tokio::test]
    async fn entries_written_before_the_first_save_are_in_the_new_log() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        mark(&store, "early", 1);
        store.save(&make_session("early", "/p", 10)).await.unwrap();
        let loaded = fresh(&store).await.load("early").await.unwrap();
        assert_eq!(loaded.entries.len(), 1);
    }

    #[tokio::test]
    async fn a_record_that_carries_entries_is_saved_with_them() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut copy = make_session("copy", "/p", 10);
        copy.entries.push(rb_schema::session::PluginEntry {
            plugin: "plugin:a".to_string(),
            kind: "mark".to_string(),
            at_message: 1,
            data: serde_json::json!({ "n": 7 }),
        });
        store.save(&copy).await.unwrap();
        assert_eq!(store.entries("copy").len(), 1);
        let loaded = fresh(&store).await.load("copy").await.unwrap();
        assert_eq!(marks(&loaded), [(1, 7)]);
    }

    #[tokio::test]
    async fn releasing_a_session_writes_what_a_flush_has_not() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("close", "/p", 10)).await.unwrap();
        mark(&store, "close", 1);
        store.release("close").await;
        assert!(store.entries("close").is_empty(), "the live state is gone");
        let loaded = store.load("close").await.unwrap();
        assert_eq!(marks(&loaded), [(2, 1)]);
    }

    /// A failed append makes the store forget what the log holds. Closing the
    /// session reads the log again and still writes the entries it lacks.
    #[tokio::test]
    async fn entries_are_written_after_a_failed_append_made_the_store_forget_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("forget", "/p", 10)).await.unwrap();
        mark(&store, "forget", 1);
        store.flush_entries("forget").await.unwrap();
        mark(&store, "forget", 2);
        let slot = store.slot("forget");
        slot.lock().await.tracked = None;
        store.release("forget").await;
        let loaded = store.load("forget").await.unwrap();
        assert_eq!(marks(&loaded), [(2, 1), (2, 2)]);
    }

    #[tokio::test]
    async fn a_meta_record_does_not_copy_the_entries() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("slim", "/p", 10);
        store.save(&session).await.unwrap();
        for n in 0..20 {
            mark(&store, "slim", n);
        }
        store.flush_entries("slim").await.unwrap();
        session.last_context_tokens = 5;
        store.save(&session).await.unwrap();
        let last = log_lines(&store, "slim").pop().unwrap();
        assert!(last.starts_with("{\"t\":\"meta\""), "{last}");
        assert!(!last.contains("entries"), "{last}");
    }

    #[tokio::test]
    async fn the_root_of_a_tree_follows_the_parents_the_store_has_seen() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let top = make_session("top", "/p", 10);
        let mut child = make_session("child", "/p", 11);
        child.parent_id = Some("top".to_string());
        let mut grandchild = make_session("grandchild", "/p", 12);
        grandchild.parent_id = Some("child".to_string());
        for session in [&top, &child, &grandchild] {
            store.save(session).await.unwrap();
        }
        assert_eq!(store.root_session("grandchild"), "top");
        assert_eq!(store.root_session("child"), "top");
        assert_eq!(store.root_session("top"), "top");
        assert_eq!(store.root_session("unknown"), "unknown");
    }

    fn set(store: &SessionStore, id: &str, value: serde_json::Value) {
        store
            .edit_entries(id, |live| live.set_state("plugin:a", "k", value))
            .unwrap();
    }

    /// A plugin that sets one key again and again across flushes must not
    /// copy the whole list into the log each time.
    #[tokio::test]
    async fn a_value_written_again_after_a_flush_adds_one_small_record() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("again", "/p", 10)).await.unwrap();
        for n in 0..20 {
            mark(&store, "again", n);
        }
        set(&store, "again", serde_json::json!(0));
        store.flush_entries("again").await.unwrap();
        let before = log_lines(&store, "again");
        for n in 1..6 {
            set(&store, "again", serde_json::json!(n));
            store.flush_entries("again").await.unwrap();
        }
        let lines = log_lines(&store, "again");
        assert_eq!(lines.len(), before.len() + 5);
        for line in &lines[before.len()..] {
            assert!(line.starts_with("{\"t\":\"state\""), "{line}");
            assert!(line.len() < 120, "{line}");
        }
        store.release("again").await;
        let loaded = store.load("again").await.unwrap();
        assert_eq!(loaded.entries.len(), 21);
        let state = loaded.entries.iter().find(|e| e.kind == "__state").unwrap();
        assert_eq!(state.data["value"], 5);
    }

    #[tokio::test]
    async fn a_value_written_again_before_a_save_with_no_flush_reaches_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut session = make_session("save", "/p", 10);
        store.save(&session).await.unwrap();
        set(&store, "save", serde_json::json!(1));
        store.flush_entries("save").await.unwrap();
        set(&store, "save", serde_json::json!(2));
        session.last_context_tokens = 9;
        store.save(&session).await.unwrap();
        store.release("save").await;
        let loaded = store.load("save").await.unwrap();
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.entries[0].data["value"], 2);
    }

    #[tokio::test]
    async fn a_released_session_refuses_a_write_and_keeps_no_state() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.save(&make_session("done", "/p", 10)).await.unwrap();
        mark(&store, "done", 1);
        store.release("done").await;
        assert_eq!(
            store.append_entry("done", "plugin:a", "mark", serde_json::json!(2)),
            Err(EntryError::Closed)
        );
        assert!(store.with_entries("done", |_| ()).is_err());
        assert!(store.entries("done").is_empty(), "no orphan was made");
        // The log holds the one entry from before the release.
        let loaded = store.load("done").await.unwrap();
        assert_eq!(marks(&loaded), [(2, 1)]);
        // Opening the session again lets it be written.
        mark(&store, "done", 3);
        assert_eq!(store.entries("done").len(), 2);
    }

    #[tokio::test]
    async fn a_released_child_still_reaches_the_root_until_the_root_is_released() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let top = make_session("top", "/p", 10);
        let mut child = make_session("child", "/p", 11);
        child.parent_id = Some("top".to_string());
        store.save(&top).await.unwrap();
        store.save(&child).await.unwrap();
        store.release("child").await;
        assert_eq!(store.root_session("child"), "top");
        mark(&store, &store.root_session("child"), 1);
        assert_eq!(store.entries("top").len(), 1);
        store.release("top").await;
        assert_eq!(store.root_session("child"), "child");
    }

    #[tokio::test]
    async fn the_spend_ledger_is_one_record_per_row_and_reads_back_whole() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut record = make_session("spend-ledger", "/w", 100);
        let priced = rb_schema::usage::ModelPricing::PerToken {
            input: 3.0,
            output: 15.0,
            cache_read: Some(0.3),
            cache_write: Some(3.75),
        };
        let turn = rb_schema::usage::Usage {
            input_tokens: 1_200,
            output_tokens: 80,
            cache_read_tokens: Some(1_000),
            ..Default::default()
        };
        record.book_response("anthropic", "claude-sonnet-4-6", &priced, &turn);
        record.book_response(
            "zai",
            "glm-5.3",
            &rb_schema::usage::ModelPricing::Unknown,
            &rb_schema::usage::Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Default::default()
            },
        );
        store.save(&record).await.unwrap();
        let rows = log_lines(&store, &record.id)
            .into_iter()
            .filter(|line| line.contains("\"t\":\"spend\""))
            .count();
        assert_eq!(rows, 2, "one spend record per booked response");

        // A restarted daemon reads the ledger back, priced row and unpriced row.
        let mut loaded = fresh(&store).await.load(&record.id).await.unwrap();
        assert_eq!(loaded.spend.len(), 2);
        assert_eq!(loaded.spend[0].model, "claude-sonnet-4-6");
        assert_eq!(loaded.spend[0].usage, turn);
        // 200 uncached input tokens, 1000 read from the cache, 80 output.
        let cost = loaded.spend[0].cost_usd.unwrap();
        assert!((cost - 0.0021).abs() < 1e-9, "{cost}");
        assert!(loaded.spend[0].at_ms > 0);
        assert_eq!(
            loaded.spend[1].cost_usd, None,
            "an unknown price stays unknown"
        );
        assert_eq!(
            loaded.cost_usd, None,
            "one unpriced response leaves the session unpriced"
        );

        // Saving the reloaded record appends no spend records again.
        loaded.updated_at += 1;
        store.save(&loaded).await.unwrap();
        let rows = log_lines(&store, &record.id)
            .into_iter()
            .filter(|line| line.contains("\"t\":\"spend\""))
            .count();
        assert_eq!(rows, 2);

        // A row booked after the reload appends exactly its own record.
        loaded.book_response("anthropic", "claude-sonnet-4-6", &priced, &turn);
        store.save(&loaded).await.unwrap();
        let rows = log_lines(&store, &record.id)
            .into_iter()
            .filter(|line| line.contains("\"t\":\"spend\""))
            .count();
        assert_eq!(rows, 3);
    }
}
