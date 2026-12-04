//! The session's blob store: binary content a transcript refers to by hash.
//!
//! Images are the one user of it today. A blob is a file named by the
//! lowercase hex SHA-256 of its bytes in the session's `blobs/` directory, so
//! the same picture pasted twice, or read by two tool calls, is stored once.
//! A blob is written whole to a temporary name and renamed into place, so a
//! reader never meets half a file and a crash leaves at most a stray
//! temporary. Nothing is ever rewritten: the name is the content.

use sha2::{Digest, Sha256};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A session's blob directory. Cheap to clone. The directory is made by the
/// first [`BlobStore::put`], so a session that never stores a blob has none.
#[derive(Clone, Debug)]
pub struct BlobStore {
    dir: PathBuf,
}

impl BlobStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The hash [`BlobStore::put`] names `bytes` by.
    pub fn hash_of(bytes: &[u8]) -> String {
        let digest = Sha256::digest(bytes);
        let mut hex = String::with_capacity(64);
        for byte in digest {
            hex.push_str(&format!("{byte:02x}"));
        }
        hex
    }

    /// Store `bytes` and return their hash. Bytes already stored are not
    /// written again.
    pub fn put(&self, bytes: &[u8]) -> std::io::Result<String> {
        let hash = Self::hash_of(bytes);
        let path = self.dir.join(&hash);
        if path.is_file() {
            return Ok(hash);
        }
        std::fs::create_dir_all(&self.dir)?;
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let temp = self.dir.join(format!(
            ".{hash}.{}.{}.tmp",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let written = (|| {
            let mut file = std::fs::File::create(&temp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            std::fs::rename(&temp, &path)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        written.map(|()| hash)
    }

    /// The bytes stored under `hash`. A name that is not a hash reads
    /// nothing: a transcript is data, and its hash must not leave the
    /// directory.
    pub fn get(&self, hash: &str) -> std::io::Result<Vec<u8>> {
        if !is_hash(hash) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not a blob hash",
            ));
        }
        std::fs::read(self.dir.join(hash))
    }

    pub fn contains(&self, hash: &str) -> bool {
        is_hash(hash) && self.dir.join(hash).is_file()
    }

    /// Bring the blobs `hashes` name from `from` into this store, linking
    /// the files where the file system allows and copying where it does not.
    /// A blob already here, or missing there, is left alone. A fork reads
    /// its parent's pictures this way. Returns how many blobs came over.
    pub fn import(&self, from: &BlobStore, hashes: &[String]) -> std::io::Result<usize> {
        let mut imported = 0;
        for hash in hashes {
            if !is_hash(hash) || self.contains(hash) || !from.contains(hash) {
                continue;
            }
            std::fs::create_dir_all(&self.dir)?;
            let source = from.dir.join(hash);
            let target = self.dir.join(hash);
            if std::fs::hard_link(&source, &target).is_err() {
                self.put(&std::fs::read(&source)?)?;
            }
            imported += 1;
        }
        Ok(imported)
    }
}

/// Whether `text` is spelled like a hash this store writes.
pub fn is_hash(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_round_trip_under_their_hash() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path().join("blobs"));
        let hash = store.put(b"hello").unwrap();
        assert_eq!(
            hash,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert_eq!(store.get(&hash).unwrap(), b"hello");
        assert!(store.contains(&hash));
    }

    #[test]
    fn the_same_bytes_are_stored_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path().join("blobs"));
        let first = store.put(b"same").unwrap();
        let again = store.put(b"same").unwrap();
        store.put(b"other").unwrap();
        assert_eq!(first, again);
        let files = std::fs::read_dir(store.dir()).unwrap().count();
        assert_eq!(files, 2, "one file per distinct content, no temporaries");
    }

    #[test]
    fn import_brings_named_blobs_over_and_skips_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let parent = BlobStore::new(dir.path().join("parent"));
        let child = BlobStore::new(dir.path().join("child"));
        let kept = parent.put(b"kept").unwrap();
        let left = parent.put(b"left behind").unwrap();
        let ghost = "0".repeat(64);
        let brought = child
            .import(&parent, &[kept.clone(), ghost, "../parent/x".to_string()])
            .unwrap();
        assert_eq!(brought, 1);
        assert_eq!(child.get(&kept).unwrap(), b"kept");
        assert!(!child.contains(&left));
        // Again: nothing to do.
        assert_eq!(child.import(&parent, &[kept]).unwrap(), 0);
    }

    #[test]
    fn a_name_that_is_not_a_hash_reads_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path().join("blobs"));
        std::fs::write(dir.path().join("secret"), "x").unwrap();
        store.put(b"x").unwrap();
        assert!(store.get("../secret").is_err());
        assert!(store.get("").is_err());
        assert!(!store.contains("../secret"));
    }

    #[test]
    fn an_unknown_hash_is_a_not_found_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path().join("blobs"));
        let err = store.get(&"0".repeat(64)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }
}
