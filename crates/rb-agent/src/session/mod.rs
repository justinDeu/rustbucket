pub mod blobs;
pub mod entries;
pub mod export;
pub mod index;
pub mod layout;
pub mod log;
pub mod rewind;
pub mod store;
pub mod text;
pub mod transcript;

// The session record lives in `rb_schema`: it is the session file format,
// and the wire and the store both name it.
pub use rb_schema::session::{MonitorRecord, SessionRecord};
pub use rb_schema::transcript::now_unix;

/// Where a turn persists its session. The loop, the tool executor and
/// compaction write through this one method and read nothing back, so a
/// host can keep sessions anywhere. [`store::SessionStore`] is the session
/// log on disk.
#[async_trait::async_trait]
pub trait SessionLog: Send + Sync {
    /// Persist `record` as it is now.
    async fn save(&self, record: &SessionRecord) -> anyhow::Result<()>;

    /// Establish crash durability before acknowledging external context delivery.
    /// Hosts whose saves are already durable need no separate implementation.
    async fn save_durable(&self, record: &SessionRecord) -> anyhow::Result<()> {
        self.save(record).await
    }

    /// Persist changes to existing message bodies without changing their IDs.
    /// Append-only hosts must override this; ordinary upsert hosts may reuse save.
    async fn save_replacement(&self, record: &SessionRecord) -> anyhow::Result<()> {
        self.save_durable(record).await
    }

    /// Persist a cut transcript and its restored permission selection together.
    /// Unlike turn saves, this must replace any independently saved mode.
    async fn save_rewind(&self, record: &SessionRecord) -> anyhow::Result<()>;
}

#[async_trait::async_trait]
impl SessionLog for store::SessionStore {
    async fn save(&self, record: &SessionRecord) -> anyhow::Result<()> {
        store::SessionStore::save(self, record).await
    }

    async fn save_durable(&self, record: &SessionRecord) -> anyhow::Result<()> {
        store::SessionStore::save_durable(self, record).await
    }

    async fn save_replacement(&self, record: &SessionRecord) -> anyhow::Result<()> {
        store::SessionStore::save_replacement(self, record).await
    }

    async fn save_rewind(&self, record: &SessionRecord) -> anyhow::Result<()> {
        self.save_with_mode(record).await
    }
}
