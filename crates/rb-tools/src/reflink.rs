//! Reflink copies for isolated child workspaces.
//!
//! An ignored build directory (`target/`, `node_modules/`) is absent from
//! the snapshot tree an isolated child's copy is checked out from, so the
//! child would build from scratch every time. On a filesystem whose copies
//! share the blocks underneath (btrfs, xfs) the directories named by
//! `rb.opt.spawn.isolation.copy` are cloned into the copy with reflinks:
//! cheap to make, cheap to throw away, never shared writable. A filesystem
//! without reflink support copies nothing — a full copy of a build tree
//! would cost more than the build it saves.
//!
//! The walk and the clones run on the blocking pool, never the async
//! runtime: a `target/` can hold more files than one turn of the executor
//! should wait for. `max_files`, the same cap the snapshot store judges a
//! workspace by, bounds the walk from above; over it the tree is skipped
//! whole, not half-cloned, and the caller names it as skipped.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// The FICLONE ioctl: `ioctl(dest_fd, FICLONE, src_fd)` makes `dest` a
/// reflink of `src` on filesystems that can.
#[cfg(target_os = "linux")]
const FICLONE: libc::c_ulong = 0x4004_9409;

/// How [`clone_tree`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cloned {
    /// The whole tree was cloned.
    Done,
    /// The filesystem cannot reflink: nothing was kept, and the caller
    /// leaves the child to build from scratch.
    Unsupported,
    /// The tree holds more files than `max_files`: nothing was cloned. The
    /// count is what the walk found.
    TooManyFiles(u64),
}

/// Clone `from` into `to`, sharing blocks where the filesystem can, on the
/// blocking pool. `to` must not exist: a tree that is already there is
/// never removed or written into — the caller decides what to do with it.
/// `Ok(Cloned::Unsupported)` and `Err` both leave nothing of the copy
/// behind.
///
/// # Errors
///
/// An error means the copy started and failed; what was made is removed
/// before it returns. Every directory the copy makes is owner-writable, so
/// that removal always can.
pub async fn clone_tree(from: &Path, to: &Path, max_files: u64) -> io::Result<Cloned> {
    let from = from.to_path_buf();
    let to = to.to_path_buf();
    tokio::task::spawn_blocking(move || clone_tree_blocking(&from, &to, max_files))
        .await
        .map_err(io::Error::other)?
}

fn clone_tree_blocking(from: &Path, to: &Path, max_files: u64) -> io::Result<Cloned> {
    fs::symlink_metadata(from)?;
    // A `to` that is already there is not ours to touch: cloning over it
    // would mix the two trees, and cleaning it up would delete one.
    if fs::symlink_metadata(to).is_ok() {
        return Err(io::Error::from_raw_os_error(libc::EEXIST));
    }
    if count_files(from)? > max_files {
        return Ok(Cloned::TooManyFiles(max_files));
    }
    let copied = clone_entry(from, to);
    match copied {
        Ok(()) => Ok(Cloned::Done),
        Err(e) => {
            let _ = fs::remove_dir_all(to);
            if unsupported(&e) {
                Ok(Cloned::Unsupported)
            } else {
                Err(e)
            }
        }
    }
}

/// The files under `root` (every entry but a directory), symlinks included:
/// what a clone would have to make.
fn count_files(root: &Path) -> io::Result<u64> {
    let mut count = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                stack.push(path);
            } else {
                count += 1;
            }
        }
    }
    Ok(count)
}

fn clone_entry(from: &Path, to: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(from)?;
    let kind = meta.file_type();
    if kind.is_dir() {
        fs::create_dir_all(to)?;
        // Owner-writable on purpose: the walk writes into it next, and a
        // read-only source directory must not leave a copy nothing can
        // clean up. Files keep their exact mode.
        let mode = meta.permissions().mode() | 0o300;
        fs::set_permissions(to, fs::Permissions::from_mode(mode))?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            clone_entry(&entry.path(), &to.join(entry.file_name()))?;
        }
        Ok(())
    } else if kind.is_symlink() {
        // Recreate the link, never follow it: a build tree's links point
        // inside it, and following one could walk out of the copy.
        let target = fs::read_link(from)?;
        std::os::unix::fs::symlink(target, to)
    } else if kind.is_file() {
        clone_file(from, to)?;
        fs::set_permissions(to, fs::Permissions::from_mode(meta.permissions().mode()))
    } else {
        // A socket or fifo a build left behind: the child cannot use it.
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn clone_file(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let src = fs::File::open(from)?;
    let dest = fs::File::create(to)?;
    // SAFETY: the ioctl takes the source descriptor by value and touches
    // nothing of ours.
    let rc = unsafe { libc::ioctl(dest.as_raw_fd(), FICLONE, src.as_raw_fd()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn clone_file(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP))
}

/// Whether the errno says the filesystem has no reflink to give. `EINVAL`
/// and `ENOTTY` are what a filesystem or kernel without the ioctl answers;
/// `EXDEV` would be a different filesystem, which the caller's paths rule
/// out but a boundary mount inside the tree could still raise.
fn unsupported(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::EOPNOTSUPP) | Some(libc::ENOTTY) | Some(libc::EINVAL) | Some(libc::EXDEV)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_testing::TestDir;

    #[tokio::test]
    async fn a_tree_is_cloned_or_skipped_and_never_partial() {
        let dir = TestDir::new();
        let from = dir.join("build");
        fs::create_dir_all(from.join("nested")).unwrap();
        fs::write(from.join("bin"), b"bytes").unwrap();
        fs::write(from.join("nested").join("lib"), b"more").unwrap();
        std::os::unix::fs::symlink("bin", from.join("link")).unwrap();

        let to = dir.join("copy");
        match clone_tree(&from, &to, 1000).await {
            Ok(Cloned::Done) => {
                assert_eq!(fs::read(to.join("bin")).unwrap(), b"bytes");
                assert_eq!(fs::read(to.join("nested").join("lib")).unwrap(), b"more");
                assert_eq!(fs::read_link(to.join("link")).unwrap(), Path::new("bin"));
                // The source is untouched.
                assert_eq!(fs::read(from.join("bin")).unwrap(), b"bytes");
            }
            Ok(Cloned::Unsupported) => {
                assert!(!to.exists(), "a refused copy leaves nothing behind");
            }
            other => panic!("a local copy of a small tree is done or unsupported: {other:?}"),
        }
    }

    /// Over the file cap the tree is skipped whole: nothing is cloned, so
    /// nothing half-made has to be cleaned up.
    #[tokio::test]
    async fn a_tree_over_the_file_cap_is_skipped_whole() {
        let dir = TestDir::new();
        let from = dir.join("target");
        fs::create_dir_all(from.join("debug")).unwrap();
        fs::write(from.join("one"), b"1").unwrap();
        fs::write(from.join("two"), b"2").unwrap();
        fs::write(from.join("debug").join("three"), b"3").unwrap();

        let to = dir.join("copy");
        let cloned = clone_tree(&from, &to, 2).await.expect("the walk decides");
        assert_eq!(cloned, Cloned::TooManyFiles(2), "{cloned:?}");
        assert!(!to.exists(), "nothing of an over-cap copy is made");
        // At the cap itself the copy is attempted, on whatever the
        // filesystem says about reflinks.
        let at_cap = dir.join("at-cap");
        match clone_tree(&from, &at_cap, 3).await.expect("at the cap") {
            Cloned::Done => assert!(at_cap.join("one").is_file(), "the copy is whole"),
            Cloned::Unsupported => assert!(!at_cap.exists(), "nothing is kept of a refusal"),
            other => panic!("a tree at the cap is cloned or refused whole: {other:?}"),
        }
    }

    /// A destination that already exists is left exactly as it was: the
    /// clone refuses rather than write into it or clean it up.
    #[tokio::test]
    async fn a_destination_that_already_exists_is_refused_untouched() {
        let dir = TestDir::new();
        let from = dir.join("build");
        fs::create_dir_all(&from).unwrap();
        fs::write(from.join("bin"), b"bytes").unwrap();
        let to = dir.join("copy");
        fs::create_dir_all(&to).unwrap();
        fs::write(to.join("keep"), b"kept").unwrap();

        let err = clone_tree(&from, &to, 1000).await.expect_err("refused");
        assert_eq!(err.raw_os_error(), Some(libc::EEXIST), "{err}");
        assert_eq!(fs::read(to.join("keep")).unwrap(), b"kept", "untouched");
        assert!(!to.join("bin").exists(), "nothing was written into it");
    }

    /// Sets each path's mode on drop, in the order given.
    struct RestoreModes(Vec<(std::path::PathBuf, u32)>);

    impl Drop for RestoreModes {
        fn drop(&mut self) {
            for (path, mode) in &self.0 {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(*mode));
            }
        }
    }

    /// A read-only source directory once left a copy that could not be
    /// removed: its directories were cloned read-only too. They are
    /// owner-writable now, so a failure anywhere cleans up after itself.
    ///
    /// The subject is the mode of the directory the copy makes, so the test
    /// reads it from the metadata, which root does not bypass, and does not
    /// count on a failed removal, which root never has. `clone_entry` runs
    /// on its own, so the copy is still there to look at when the
    /// filesystem cannot reflink and `clone_tree` would have cleaned it up.
    #[test]
    fn a_read_only_source_directory_is_cloned_owner_writable() {
        let dir = TestDir::new();
        let from = dir.join("build");
        fs::create_dir_all(from.join("locked")).unwrap();
        fs::write(from.join("locked").join("in"), b"bytes").unwrap();
        fs::set_permissions(
            from.join("locked").join("in"),
            fs::Permissions::from_mode(0o440),
        )
        .unwrap();
        // Gives the permissions back when the test ends, a failure included,
        // so the directory can be removed.
        let _restore = RestoreModes(vec![(from.join("locked"), 0o755)]);
        fs::set_permissions(from.join("locked"), fs::Permissions::from_mode(0o555)).unwrap();

        let to = dir.join("copy");
        // The directory is made and its mode set before anything in it is
        // cloned, so a filesystem without reflink fails after that point
        // and leaves the same directory behind.
        match clone_entry(&from, &to) {
            Ok(()) => {
                let file = fs::metadata(to.join("locked").join("in")).unwrap();
                assert_eq!(
                    file.permissions().mode() & 0o777,
                    0o440,
                    "a file keeps its exact mode"
                );
            }
            Err(e) => assert!(
                unsupported(&e),
                "only a missing reflink fails the clone: {e}"
            ),
        }
        let mode = fs::metadata(to.join("locked"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o700,
            0o700,
            "the directory cloned from a read-only one is owner-writable: {mode:o}"
        );
        // Whoever runs the test, the copy goes without its modes put back.
        fs::remove_dir_all(&to).expect("the copy can be removed");
    }

    /// An error mid-copy leaves nothing behind, the directories cloned from
    /// a read-only one included. The failure is `ENAMETOOLONG`, which root
    /// cannot bypass: the source tree ends just under `PATH_MAX`, and the
    /// destination's 255-byte name makes every path in the copy 254 bytes
    /// longer, so the copy runs out of path after it made `locked` and a
    /// chain of directories below it. The tree holds directories only, so
    /// no reflink is tried and the error is the same on every filesystem.
    #[tokio::test]
    async fn an_error_mid_copy_leaves_nothing_behind() {
        const PATH_MAX: usize = 4096;
        let dir = TestDir::new();
        let from = dir.join("b");
        let locked = from.join("locked");
        // Gives the permissions back when the test ends, a failure included,
        // so the tree can be removed.
        let _restore = RestoreModes(vec![(locked.clone(), 0o755)]);
        // The deepest source path stays under PATH_MAX; its copy cannot.
        let step = 200 + 1;
        let links = (PATH_MAX - 1 - locked.as_os_str().len()) / step;
        let mut deepest = locked.clone();
        for n in 0..links {
            deepest.push(format!("{n:0>200}"));
        }
        fs::create_dir_all(&deepest).unwrap();
        assert!(deepest.as_os_str().len() < PATH_MAX);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();

        let to = dir.join("c".repeat(255));
        let err = clone_tree(&from, &to, 1000)
            .await
            .expect_err("a path past PATH_MAX fails the copy");
        assert_eq!(err.raw_os_error(), Some(libc::ENAMETOOLONG), "{err}");
        assert!(!to.exists(), "the failed copy is gone");
    }
}
