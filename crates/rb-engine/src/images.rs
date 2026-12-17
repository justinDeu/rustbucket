//! Images a client attaches to a message.
//!
//! The client sends bytes (R10.7: clipboard access is the TUI's concern), or
//! names a picture the session stores when it puts an earlier message back.
//! The engine downsizes each upload to what the session's provider takes,
//! stores it in the session's blob store and hands back the transcript
//! blocks.

use crate::Engine;
use anyhow::{Result, anyhow};
use base64::Engine as _;
use rb_agent::images::ImageIngest;
use rb_agent::session::blobs::BlobStore;
use rb_ipc::ImageInput;
use rb_schema::transcript::ContentBlock;

impl Engine {
    /// The image blocks for `images`, in order. One that cannot be taken in
    /// (not a picture, not base64, not stored) fails the whole message: the
    /// user sees why and sends it again, and the model is never told about a
    /// picture it does not have.
    pub async fn image_blocks(
        &self,
        session_id: &str,
        images: Vec<ImageInput>,
    ) -> Result<Vec<ContentBlock>> {
        if images.is_empty() {
            return Ok(Vec::new());
        }
        let session = self
            .get_session(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        let provider = self.providers.selection(session_id).await.name;
        // The active turn holds the record, sometimes while waiting for
        // input. Read its fixed placement without blocking the input lane.
        let (blob_dir, cwd) = if let Ok(record) = session.try_lock() {
            (
                self.store.blob_dir_of(&record),
                std::path::PathBuf::from(record.working_dir.as_deref().unwrap_or(".")),
            )
        } else {
            let working_dir = match self.store.cached_entry(session_id) {
                Some(entry) => entry.working_dir,
                None => self.store.peek(session_id).await?.working_dir,
            };
            (
                self.store.blob_dir(session_id),
                std::path::PathBuf::from(working_dir.as_deref().unwrap_or(".")),
            )
        };
        let ingest = ImageIngest {
            store: BlobStore::new(blob_dir),
            limits: self.model_catalog().image_limits(&provider),
            converter: self.image_converter.clone(),
            cwd,
        };
        let mut blocks = Vec::with_capacity(images.len());
        for input in images {
            let image = match input {
                ImageInput::Upload(payload) => {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(payload.data.trim())
                        .map_err(|e| anyhow!("{}: not valid base64: {e}", payload.name))?;
                    ingest
                        .ingest(Some(&payload.name), &bytes)
                        .await
                        .map_err(|e| anyhow!("{}: {e}", payload.name))?
                }
                ImageInput::Stored(claimed) => {
                    let ingest = ingest.clone();
                    let label = claimed.label().to_string();
                    tokio::task::spawn_blocking(move || ingest.adopt(&claimed))
                        .await
                        .map_err(|e| anyhow!("image ingest failed: {e}"))?
                        .map_err(|e| anyhow!("{label}: {e}"))?
                }
            };
            blocks.push(ContentBlock::Image(image));
        }
        Ok(blocks)
    }
}
