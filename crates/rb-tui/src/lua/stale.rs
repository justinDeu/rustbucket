//! Whether the files a UI VM was built from have changed since.
//!
//! A [`ConfigStamp`] is taken as the VM loads. [`ConfigStamp::is_stale`] is
//! cheap enough for a timer: it stats the files, and reads a file only when
//! its stat changed, so a `touch` that leaves the bytes alone is not a
//! change.
//!
//! A stat is the mtime, the size, the inode change time (ctime) and the
//! device and inode. The mtime alone misses a same-size edit by a tool that
//! puts the old mtime back (`cp -p`, `rsync -t`, a tar extract), and a Nix
//! or home-manager switch, whose store files all carry the same mtime. No
//! tool can set the ctime: a write or a chmod moves it to the time of day.
//! The inode tells a file a link now leads to, or one renamed onto the path,
//! from the one stamped.
//!
//! A stat cannot prove a file unchanged when the file was written close to
//! the moment the stat was taken. File times are coarse: a kernel timer tick,
//! and a whole second or two on some filesystems. A same-size edit in the
//! same tick as the stamp carries the same `(mtime, size)`, so a stat-only
//! check would never see it. This is git's "racily clean" problem, and the
//! rule is git's too. A file whose mtime or ctime is not older than the time
//! of the last verification minus [`RACY_MARGIN`] is racily clean: every
//! check reads and hashes it until both fall safely behind. Old files stay on
//! the stat-only path.
//!
//! Directory trees (the user's `lua/` modules, a plugin's files) follow the
//! same rule, file by file: the stamp holds every entry's hash, so a changed
//! stat is read and compared like any file. A link count, a chmod or a
//! relinked inode moves the stat and leaves the bytes, and that is no
//! change. A file that appears in a tree or leaves it is. A tree's stamp
//! reads at most [`TREE_READ_LIMIT`] bytes. An entry past it is judged by its
//! stat alone, and any change to that stat is a change. Such an entry has
//! no racy rule: a same-size edit in the same ctime tick as the stamp goes
//! unseen. Reading it, or calling it changed while racy, would read or flag
//! a fresh build's output on every UI start, and Lua sources do not reach
//! the limit.
//!
//! The functions that need the time of day take it as a parameter (`take_at`,
//! `is_stale_at`), so a test fixes it. `take` and `is_stale` pass the system
//! clock.

use rb_lua::PluginRoot;
use rb_schema::plugin::ProjectConfig;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The most entries a tree walk visits. A directory past it counts as
/// changed only by what the walk saw.
const WALK_LIMIT: usize = 2_000;

/// The most bytes the stamp of one tree reads, the cap
/// `rb_script::plugins::tree_hash` puts on the same walk. A plugin root that
/// is a dev checkout can hold build output, and the stamp is taken on every
/// UI start.
const TREE_READ_LIMIT: u64 = 16 << 20;

/// How far behind the time of a verification a file's mtime must be before
/// its stat alone proves it unchanged. 2 s is the mtime resolution of FAT and
/// exFAT, the coarsest filesystem in common use; the finer ones (one second
/// on ext3 and HFS+, a timer tick on ext4, tmpfs and btrfs) fall inside it. A
/// larger margin is safe and only reads recent files for longer. A smaller
/// one would miss edits on a coarse filesystem.
const RACY_MARGIN: Duration = Duration::from_secs(2);

/// What a stat says about a file. Two equal stats taken apart prove the
/// file unchanged, unless it is racily clean.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stat {
    modified: SystemTime,
    len: u64,
    /// The inode change time. `None` off unix.
    changed: Option<SystemTime>,
    /// The device and inode. `None` off unix.
    id: Option<(u64, u64)>,
}

impl Stat {
    fn of(meta: &std::fs::Metadata) -> Option<Self> {
        let (changed, id) = changed_and_id(meta);
        Some(Self {
            modified: meta.modified().ok()?,
            len: meta.len(),
            changed,
            id,
        })
    }

    /// The last time the file was written or changed, by its own clocks.
    /// The racy rule measures from it.
    fn latest(&self) -> SystemTime {
        self.changed
            .map_or(self.modified, |changed| changed.max(self.modified))
    }
}

#[cfg(unix)]
fn changed_and_id(meta: &std::fs::Metadata) -> (Option<SystemTime>, Option<(u64, u64)>) {
    use std::os::unix::fs::MetadataExt;
    let changed = u64::try_from(meta.ctime()).ok().map(|secs| {
        let nanos = u32::try_from(meta.ctime_nsec()).unwrap_or(0);
        SystemTime::UNIX_EPOCH + Duration::new(secs, nanos)
    });
    (changed, Some((meta.dev(), meta.ino())))
}

#[cfg(not(unix))]
fn changed_and_id(_meta: &std::fs::Metadata) -> (Option<SystemTime>, Option<(u64, u64)>) {
    (None, None)
}

/// Whether a file whose stat is `stat` can still change without its stat
/// showing it, given a verification taken at `verified`.
fn racy(stat: &Stat, verified: SystemTime) -> bool {
    match verified.checked_sub(RACY_MARGIN) {
        Some(cutoff) => stat.latest() >= cutoff,
        None => true,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    path: PathBuf,
    stat: Option<Stat>,
    /// SHA-256 of the bytes the VM ran, or `absent`. `None` for a tree
    /// entry past [`TREE_READ_LIMIT`]: its stat alone speaks.
    hash: Option<String>,
    /// When `stat` and `hash` were last known to agree. A stat that is not
    /// older than this minus [`RACY_MARGIN`] proves nothing.
    verified: SystemTime,
}

impl FileStamp {
    /// Whether the file now differs from the bytes stamped, given `current`,
    /// its stat now (taken before this reads it). It is read only when the
    /// stat changed or is racy. A read that finds the same bytes records the
    /// stat and `now`, so once the file is safely old the next check is a
    /// stat and nothing more.
    fn changed(&mut self, current: Option<Stat>, now: SystemTime) -> bool {
        let Some(hash) = &self.hash else {
            return current != self.stat;
        };
        let trusted =
            current == self.stat && !current.is_some_and(|stat| racy(&stat, self.verified));
        if trusted {
            return false;
        }
        if hash_file(&self.path) != *hash {
            return true;
        }
        self.stat = current;
        self.verified = now;
        false
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TreeStamp {
    root: PathBuf,
    /// Sorted by path. Each `stat` is `Some`.
    entries: Vec<FileStamp>,
}

/// What a UI VM was built from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigStamp {
    files: Vec<FileStamp>,
    // An attached client receives these bytes from the session. The
    // session must reload them before a new client can use the edits.
    project_files: Vec<FileStamp>,
    trees: Vec<TreeStamp>,
}

impl ConfigStamp {
    /// The stamp of the files a VM built now from `config_dir`, `project` and
    /// `plugins` reads. The project's files are stamped by the text the
    /// session ran, which the daemon sent, and the user's by their bytes.
    pub fn take(
        config_dir: &Path,
        project: Option<&ProjectConfig>,
        plugins: &[super::UiPlugin],
    ) -> Self {
        Self::take_at(config_dir, project, plugins, SystemTime::now())
    }

    /// [`take`](Self::take) at a given time of day.
    pub fn take_at(
        config_dir: &Path,
        project: Option<&ProjectConfig>,
        plugins: &[super::UiPlugin],
        now: SystemTime,
    ) -> Self {
        let mut stamp = Self::default();
        for rel in ["init.lua", "after/init.lua"] {
            stamp.files.push(read_file(&config_dir.join(rel), now));
        }
        stamp.trees.push(walk(&config_dir.join("lua"), now));
        if let Some(project) = project {
            let rb_dir = Path::new(&project.root).join(".rustbucket");
            for rel in ["init.lua", "init.local.lua"] {
                let path = rb_dir.join(rel);
                if !project.files.contains_key(&path.display().to_string()) {
                    stamp.project_files.push(read_file(&path, now));
                }
            }
            for (path, text) in &project.files {
                let path = PathBuf::from(path);
                // The daemon sent the text, not a stat of the file. `None`
                // makes the first check read the file once and compare.
                stamp.project_files.push(FileStamp {
                    stat: None,
                    hash: Some(hex(&Sha256::digest(text.as_bytes()))),
                    path,
                    verified: now,
                });
            }
        }
        for plugin in plugins {
            if let PluginRoot::Dir(dir) = &plugin.root {
                stamp.trees.push(walk(dir, now));
            }
        }
        stamp
    }

    /// Whether any of the files now differs from what the VM ran. Stat calls
    /// only, but for a file whose stat changed or that is racily clean: that
    /// one is read and hashed.
    pub fn is_stale(&mut self) -> bool {
        self.is_stale_at(SystemTime::now())
    }

    /// [`is_stale`](Self::is_stale) at a given time of day.
    pub fn is_stale_at(&mut self, now: SystemTime) -> bool {
        self.project_changed(now) | self.local_changed(now)
    }

    pub(crate) fn local_changed(&mut self, now: SystemTime) -> bool {
        let mut stale = false;
        // Every file and tree is checked, not only up to the first change,
        // so each one that held records its verification.
        for file in &mut self.files {
            stale |= file.changed(stat(&file.path), now);
        }
        for tree in &mut self.trees {
            stale |= tree.changed(now);
        }
        stale
    }

    pub(crate) fn project_changed(&mut self, now: SystemTime) -> bool {
        self.project_files
            .iter_mut()
            .any(|file| file.changed(stat(&file.path), now))
    }

    // Only track *further* project edits after the session reports a
    // reload. The VM still needs a restart and never runs these bytes.
    pub(crate) fn project_reloaded(&mut self) {
        let now = SystemTime::now();
        for file in &mut self.project_files {
            *file = read_file(&file.path, now);
        }
    }
}

fn stat(path: &Path) -> Option<Stat> {
    Stat::of(&std::fs::metadata(path).ok()?)
}

fn hash_file(path: &Path) -> String {
    match std::fs::read(path) {
        Ok(bytes) => hex(&Sha256::digest(&bytes)),
        Err(_) => "absent".to_string(),
    }
}

fn read_file(path: &Path, now: SystemTime) -> FileStamp {
    // The stat comes before the read, so an edit between them shows as a
    // changed stat at the next check.
    let stat = stat(path);
    FileStamp {
        path: path.to_path_buf(),
        stat,
        hash: Some(hash_file(path)),
        verified: now,
    }
}

impl TreeStamp {
    /// Whether the tree now differs from the stamp: a file appeared or left,
    /// or one's bytes changed. Each entry is checked as a file.
    fn changed(&mut self, now: SystemTime) -> bool {
        let current = walk_stats(&self.root);
        if current.len() != self.entries.len()
            || current
                .iter()
                .zip(&self.entries)
                .any(|((path, _), entry)| *path != entry.path)
        {
            return true;
        }
        let mut stale = false;
        for ((_, stat), entry) in current.into_iter().zip(&mut self.entries) {
            stale |= entry.changed(Some(stat), now);
        }
        stale
    }
}

/// The path and stat of every file under `root`, sorted by path.
fn walk_stats(root: &Path) -> Vec<(PathBuf, Stat)> {
    let mut entries = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    // Each directory is walked once, by its device and inode, so a link back
    // up ends at once. How far the kernel follows a loop of links before it
    // gives up varies, so a walk that only counted would list a different
    // tree each time. The count still bounds a platform with no inodes.
    let mut seen = std::collections::HashSet::new();
    let mut visited = 0;
    while let Some(dir) = pending.pop() {
        let id = std::fs::metadata(&dir)
            .ok()
            .as_ref()
            .and_then(Stat::of)
            .and_then(|stat| stat.id);
        if id.is_some_and(|id| !seen.insert(id)) {
            continue;
        }
        visited += 1;
        if visited > WALK_LIMIT {
            break;
        }
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        // Sorted, so the path a directory is reached by does not depend on
        // the order the filesystem lists it in.
        let mut read: Vec<_> = read.flatten().collect();
        read.sort_by_key(|entry| entry.file_name());
        for entry in read {
            if entries.len() >= WALK_LIMIT {
                break;
            }
            let path = entry.path();
            // The rule of `rb_script::plugins::tree_hash`: git's entries are
            // not part of a tree.
            if entry.file_name() == ".git" {
                continue;
            }
            // `metadata` follows a link, so a stow-style tree counts by what
            // its links lead to.
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                pending.push(path);
            } else if let Some(stat) = Stat::of(&meta) {
                entries.push((path, stat));
            }
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

/// The stamp of the tree under `root` at `now`. Each entry is read once
/// here, after its stat, while the tree's reads stay within
/// [`TREE_READ_LIMIT`].
fn walk(root: &Path, now: SystemTime) -> TreeStamp {
    walk_within(root, now, TREE_READ_LIMIT)
}

fn walk_within(root: &Path, now: SystemTime, limit: u64) -> TreeStamp {
    let mut left = limit;
    let entries = walk_stats(root)
        .into_iter()
        .map(|(path, stat)| {
            let hash = (stat.len <= left).then(|| {
                left -= stat.len;
                hash_file(&path)
            });
            FileStamp {
                hash,
                path,
                stat: Some(stat),
                verified: now,
            }
        })
        .collect();
    TreeStamp {
        root: root.to_path_buf(),
        entries,
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_edit_is_stale_and_a_touch_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("init.lua");
        std::fs::write(&init, "-- one\n").unwrap();
        let mut stamp = ConfigStamp::take(dir.path(), None, &[]);
        assert!(!stamp.is_stale());
        std::fs::write(&init, "-- one\n").unwrap();
        let file = std::fs::File::options().write(true).open(&init).unwrap();
        file.set_modified(SystemTime::now() + std::time::Duration::from_secs(60))
            .unwrap();
        assert!(!stamp.is_stale(), "same bytes, new mtime");
        std::fs::write(&init, "-- two\n").unwrap();
        assert!(stamp.is_stale());
    }

    #[test]
    fn a_file_that_appears_or_a_module_that_changes_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let mut stamp = ConfigStamp::take(dir.path(), None, &[]);
        assert!(!stamp.is_stale());
        std::fs::write(dir.path().join("init.lua"), "x = 1").unwrap();
        assert!(stamp.is_stale(), "an init.lua that was not there");

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("lua")).unwrap();
        std::fs::write(dir.path().join("lua/m.lua"), "return 1").unwrap();
        let mut stamp = ConfigStamp::take(dir.path(), None, &[]);
        std::fs::write(dir.path().join("lua/m.lua"), "return 22").unwrap();
        assert!(stamp.is_stale());
    }

    #[test]
    fn a_project_file_is_compared_with_the_text_the_session_ran() {
        let dir = tempfile::tempdir().unwrap();
        let rb = dir.path().join("proj/.rustbucket");
        std::fs::create_dir_all(&rb).unwrap();
        let init = rb.join("init.lua");
        std::fs::write(&init, "-- ran").unwrap();
        let project = ProjectConfig {
            root: dir.path().join("proj").display().to_string(),
            trusted: true,
            files: [(init.display().to_string(), "-- ran".to_string())].into(),
        };
        let mut stamp = ConfigStamp::take(dir.path(), Some(&project), &[]);
        // The first check reads the file the daemon sent and finds the same
        // text.
        assert!(!stamp.is_stale());
        assert!(!stamp.is_stale(), "and the second is a stat");
        std::fs::write(&init, "-- edited").unwrap();
        assert!(stamp.is_stale());
        std::fs::write(&init, "-- ran").unwrap();
        assert!(!stamp.is_stale(), "back to what ran");
    }

    #[test]
    fn git_entries_are_not_part_of_a_tree() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join("a.lua"), "1").unwrap();
        let now = SystemTime::now();
        let before = walk(dir.path(), now);
        std::fs::write(dir.path().join(".git/HEAD"), "ref").unwrap();
        assert_eq!(walk(dir.path(), now), before);
    }

    #[test]
    fn a_link_is_followed_and_a_cycle_ends() {
        let dir = tempfile::tempdir().unwrap();
        let stow = dir.path().join("stow");
        std::fs::create_dir(&stow).unwrap();
        std::fs::write(stow.join("m.lua"), "1").unwrap();
        let config = dir.path().join("config");
        std::fs::create_dir_all(config.join("lua")).unwrap();
        std::os::unix::fs::symlink(stow.join("m.lua"), config.join("lua/m.lua")).unwrap();
        std::os::unix::fs::symlink(config.join("lua"), config.join("lua/again")).unwrap();
        let mut stamp = ConfigStamp::take(&config, None, &[]);
        let paths: Vec<_> = stamp.trees[0].entries.iter().map(|e| &e.path).collect();
        assert_eq!(
            paths,
            [&config.join("lua/m.lua")],
            "the loop is walked once"
        );
        assert!(!stamp.is_stale());
        std::fs::write(stow.join("m.lua"), "22").unwrap();
        assert!(stamp.is_stale(), "the target of a link changed");
    }

    /// A time long before any test runs: an mtime a tool put back.
    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    /// Writes `text` and sets the mtime, so two writes of one size carry
    /// equal mtimes and sizes.
    fn write_at(path: &Path, text: &str, mtime: SystemTime) {
        std::fs::write(path, text).unwrap();
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(mtime).unwrap();
    }

    /// When the file at `path` was last written or changed, by its stat.
    fn written(path: &Path) -> SystemTime {
        stat(path).unwrap().latest()
    }

    /// Makes `stamp`'s files ones stamped an hour after their last change.
    /// A test cannot set a ctime, so the ctimes the stamp holds move back.
    fn age(stamp: &mut ConfigStamp) {
        let trees = stamp.trees.iter_mut().flat_map(|tree| &mut tree.entries);
        for file in stamp.files.iter_mut().chain(trees) {
            if let Some(Stat {
                changed: Some(changed),
                ..
            }) = &mut file.stat
            {
                *changed -= Duration::from_secs(3_600);
            }
        }
    }

    #[test]
    fn a_same_size_edit_that_keeps_the_mtime_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("init.lua");
        write_at(&init, "-- one\n", at(1_000_000));
        let now = written(&init);
        let mut stamp = ConfigStamp::take_at(dir.path(), None, &[], now);
        write_at(&init, "-- two\n", at(1_000_000));
        assert!(stamp.is_stale_at(now));
    }

    #[test]
    fn an_old_file_whose_mtime_and_size_come_back_is_stale() {
        // `cp -p` or `rsync -t` over a file stamped long after it was
        // written: the ctime moves, the mtime and size do not.
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("init.lua");
        write_at(&init, "-- one\n", at(1_000_000));
        let now = written(&init);
        let mut unedited = ConfigStamp::take_at(dir.path(), None, &[], now);
        age(&mut unedited);
        let mut edited = unedited.clone();
        assert!(
            !unedited.is_stale_at(now),
            "a moved ctime alone is read, and holds"
        );
        write_at(&init, "-- two\n", at(1_000_000));
        assert!(edited.is_stale_at(now));
    }

    #[test]
    fn a_file_a_link_now_leads_to_is_stale() {
        // A home-manager switch: the link moves to another store file, with
        // the same mtime and size.
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        std::fs::create_dir(&store).unwrap();
        write_at(&store.join("a"), "-- one\n", at(1));
        write_at(&store.join("b"), "-- two\n", at(1));
        let config = dir.path().join("config");
        std::fs::create_dir(&config).unwrap();
        std::os::unix::fs::symlink(store.join("a"), config.join("init.lua")).unwrap();
        let now =
            written(&store.join("a")).max(written(&store.join("b"))) + Duration::from_secs(3_600);
        let mut stamp = ConfigStamp::take_at(&config, None, &[], now);
        assert!(!stamp.is_stale_at(now + Duration::from_secs(1)));
        std::fs::remove_file(config.join("init.lua")).unwrap();
        std::os::unix::fs::symlink(store.join("b"), config.join("init.lua")).unwrap();
        assert!(stamp.is_stale_at(now + Duration::from_secs(2)));
    }

    #[test]
    fn a_racy_file_is_read_at_each_check_until_it_is_safely_old() {
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("init.lua");
        write_at(&init, "-- one\n", at(1_000_000));
        let t = written(&init);
        let mut stamp = ConfigStamp::take_at(dir.path(), None, &[], t);
        // A check that reads the file and finds it unchanged records when.
        let check = t + Duration::from_secs(1);
        assert!(!stamp.is_stale_at(check));
        assert_eq!(stamp.files[0].verified, check, "racy, so read");
        let safe = t + RACY_MARGIN + Duration::from_secs(1);
        assert!(!stamp.is_stale_at(safe));
        assert_eq!(stamp.files[0].verified, safe, "racy by the last check");
        assert!(!stamp.is_stale_at(safe + Duration::from_secs(1)));
        assert_eq!(stamp.files[0].verified, safe, "safely old: a stat, no read");
    }

    #[test]
    fn an_old_file_is_not_read_when_its_stat_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("init.lua");
        write_at(&init, "-- one\n", at(1_000_000));
        let now = written(&init) + Duration::from_secs(3_600);
        let mut stamp = ConfigStamp::take_at(dir.path(), None, &[], now);
        assert!(!stamp.is_stale_at(now + Duration::from_secs(1)));
        assert_eq!(stamp.files[0].verified, now, "not read");
        // A moved mtime is seen.
        write_at(&init, "-- two\n", at(1_000_001));
        assert!(stamp.is_stale_at(now + Duration::from_secs(2)));
    }

    #[test]
    fn a_same_size_module_edit_that_keeps_the_mtime_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("lua")).unwrap();
        let module = dir.path().join("lua/m.lua");
        write_at(&module, "return 1", at(1_000_000));
        let now = written(&module);
        let mut stamp = ConfigStamp::take_at(dir.path(), None, &[], now);
        write_at(&module, "return 2", at(1_000_000));
        assert!(stamp.is_stale_at(now));
    }

    #[test]
    fn a_module_a_link_now_leads_to_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        std::fs::create_dir(&store).unwrap();
        write_at(&store.join("a"), "return 1", at(1));
        write_at(&store.join("b"), "return 2", at(1));
        let config = dir.path().join("config");
        std::fs::create_dir_all(config.join("lua")).unwrap();
        let module = config.join("lua/m.lua");
        std::os::unix::fs::symlink(store.join("a"), &module).unwrap();
        let now =
            written(&store.join("a")).max(written(&store.join("b"))) + Duration::from_secs(3_600);
        let mut stamp = ConfigStamp::take_at(&config, None, &[], now);
        assert!(!stamp.is_stale_at(now + Duration::from_secs(1)));
        std::fs::remove_file(&module).unwrap();
        std::os::unix::fs::symlink(store.join("b"), &module).unwrap();
        assert!(stamp.is_stale_at(now + Duration::from_secs(2)));
    }

    #[test]
    fn a_racy_module_is_read_at_each_check_until_it_is_safely_old() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("lua")).unwrap();
        let module = dir.path().join("lua/m.lua");
        write_at(&module, "return 1", at(1_000_000));
        let t = written(&module);
        let mut stamp = ConfigStamp::take_at(dir.path(), None, &[], t);
        let check = t + Duration::from_secs(1);
        assert!(!stamp.is_stale_at(check));
        assert_eq!(stamp.trees[0].entries[0].verified, check, "racy, so read");
        let safe = t + RACY_MARGIN + Duration::from_secs(1);
        assert!(!stamp.is_stale_at(safe));
        assert_eq!(stamp.trees[0].entries[0].verified, safe);
        assert!(!stamp.is_stale_at(safe + Duration::from_secs(1)));
        assert_eq!(
            stamp.trees[0].entries[0].verified, safe,
            "safely old: a stat, no read"
        );
    }

    #[test]
    fn an_old_module_is_not_read_when_its_stat_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("lua")).unwrap();
        let module = dir.path().join("lua/m.lua");
        write_at(&module, "return 1", at(1_000_000));
        let now = written(&module) + Duration::from_secs(3_600);
        let mut stamp = ConfigStamp::take_at(dir.path(), None, &[], now);
        assert!(!stamp.is_stale_at(now + Duration::from_secs(1)));
        assert_eq!(stamp.trees[0].entries[0].verified, now, "not read");
    }

    #[test]
    fn a_link_count_or_mode_change_is_not_stale() {
        // A Nix garbage collection drops a hard link to a store file, which
        // moves its ctime and leaves its bytes.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("lua")).unwrap();
        let init = dir.path().join("init.lua");
        let module = dir.path().join("lua/m.lua");
        write_at(&init, "-- one\n", at(1_000_000));
        write_at(&module, "return 1", at(1_000_000));
        std::fs::hard_link(&init, dir.path().join("init.link")).unwrap();
        std::fs::hard_link(&module, dir.path().join("m.link")).unwrap();
        let now = written(&init).max(written(&module)) + Duration::from_secs(3_600);
        let mut stamp = ConfigStamp::take_at(dir.path(), None, &[], now);
        // The unlink and the chmod move the ctimes, unless they fall in the
        // tick of the stamp. Aging the stamp keeps them apart either way.
        age(&mut stamp);
        std::fs::remove_file(dir.path().join("init.link")).unwrap();
        std::fs::remove_file(dir.path().join("m.link")).unwrap();
        std::fs::set_permissions(&module, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!stamp.is_stale_at(now + Duration::from_secs(1)));
        assert_eq!(
            stamp.files[0].verified,
            now + Duration::from_secs(1),
            "read"
        );
        assert_eq!(
            stamp.trees[0].entries[0].verified,
            now + Duration::from_secs(1),
            "read"
        );
    }

    #[test]
    fn a_tree_entry_past_the_read_limit_is_judged_by_its_stat() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("a.lua");
        write_at(&big, "return 1", at(1_000_000));
        write_at(&dir.path().join("b.lua"), "1", at(1_000_000));
        let now =
            written(&big).max(written(&dir.path().join("b.lua"))) + Duration::from_secs(3_600);
        let mut tree = walk_within(dir.path(), now, 4);
        assert!(tree.entries[0].hash.is_none(), "a.lua is past the limit");
        assert!(tree.entries[1].hash.is_some(), "b.lua fits");
        assert!(!tree.changed(now + Duration::from_secs(1)));
        // A touch: the same bytes under a new mtime. Unread, so a change.
        write_at(&big, "return 1", at(1_000_001));
        assert!(tree.changed(now + Duration::from_secs(2)));
    }
}
