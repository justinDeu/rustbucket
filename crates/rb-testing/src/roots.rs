//! Temp directories for one isolated installation.

use crate::dirs::{TestDir, assert_socket_path};
use std::path::Path;
use std::path::PathBuf;

/// A temp config dir, data dir, cache dir and working dir under one short temp root,
/// removed on drop. It sets nothing global: the caller hands the paths to
/// whatever it starts.
pub struct TestRoots {
    tmp: TestDir,
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    /// What the program can fetch again: pass it as `RUSTBUCKET_CACHE_DIR`.
    pub cache_dir: PathBuf,
    /// The directory runs work in. Put files here for tools to read.
    pub work_dir: PathBuf,
}

impl TestRoots {
    pub fn new() -> Self {
        let tmp = TestDir::with_prefix("rbe2e-");
        assert_socket_path(&tmp.path().join("data").join("rustbucket.sock"));
        let config_dir = tmp.path().join("config");
        let data_dir = tmp.path().join("data");
        let cache_dir = tmp.path().join("cache");
        let work_dir = tmp.path().join("work");
        for dir in [&config_dir, &data_dir, &cache_dir, &work_dir] {
            std::fs::create_dir_all(dir).expect("create dir");
        }
        Self {
            tmp,
            config_dir,
            data_dir,
            cache_dir,
            work_dir,
        }
    }

    /// The temp root that holds the four directories.
    pub fn root(&self) -> &Path {
        self.tmp.path()
    }
}

impl Default for TestRoots {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_four_directories_exist_under_the_root_and_go_with_it() {
        let roots = TestRoots::new();
        let root = roots.root().to_path_buf();
        for dir in [
            &roots.config_dir,
            &roots.data_dir,
            &roots.cache_dir,
            &roots.work_dir,
        ] {
            assert!(dir.is_dir(), "{} is missing", dir.display());
            assert_eq!(dir.parent(), Some(root.as_path()));
        }
        drop(roots);
        assert!(!root.exists(), "the temp root outlived its roots");
    }
}
