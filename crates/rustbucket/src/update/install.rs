//! Staging a release and putting it in place.
//!
//! A release is staged in `<data dir>/updates/<sequence>/`: the archive is
//! downloaded and checked against the manifest, the `rustbucket` inside is
//! unpacked and checked against its own sha256, and it must answer
//! `--version` with the manifest's version. Only then does it replace the
//! installed binary: a temp file in the same directory, renamed over the
//! binary, so a running process (ETXTBSY) never fails the install, and the
//! binary it replaced kept beside it as `.prev`.

use super::release::{Fetcher, Manifest};
use super::source::Resolved;
use anyhow::{Context, Result, bail, ensure};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The most bytes the unpacked binary may have.
const BINARY_LIMIT: u64 = 512 << 20;

/// How long a staged binary has to answer `--version`.
const SMOKE_WITHIN: Duration = Duration::from_secs(30);

/// Write `bytes` to `path`, owner-only, making its directory.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("cannot write {}", path.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// A release, downloaded, checked and ready to install.
#[derive(Clone, Debug)]
pub struct Staged {
    pub manifest: Manifest,
    /// The unpacked binary.
    pub binary: PathBuf,
}

/// Where sequence `sequence` is staged.
pub fn stage_dir(data: &Path, sequence: u64) -> PathBuf {
    data.join("updates").join(sequence.to_string())
}

/// Stage `manifest`'s build for this target. A sequence staged already, and
/// still matching the manifest, is reused.
pub async fn stage(
    fetcher: &Fetcher,
    resolved: &Resolved,
    manifest: Manifest,
    data: &Path,
    triple: &str,
) -> Result<Staged> {
    let artifact = manifest.artifact(triple)?.clone();
    let dir = stage_dir(data, manifest.sequence);
    let archive = dir.join(
        Path::new(&artifact.path)
            .file_name()
            .context("the artifact path names no file")?,
    );
    let staged_ok = std::fs::read(&archive)
        .ok()
        .is_some_and(|bytes| super::release::check(&bytes, &artifact).is_ok());
    if !staged_ok {
        fetcher.artifact(resolved, &artifact, &archive).await?;
    }
    let binary = dir.join("rustbucket");
    let version = manifest.version.clone();
    let expected = artifact.binary_sha256.clone();
    let unpacked = binary.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        unpack(&archive, &unpacked)?;
        if let Some(expected) = expected {
            let actual = rb_daemon::handoff::binary_sha256(&unpacked)?;
            ensure!(
                actual == expected,
                "the unpacked binary's sha256 is {actual}, the manifest says {expected}"
            );
        }
        smoke(&unpacked, &version)
    })
    .await??;
    Ok(Staged { manifest, binary })
}

/// Unpack the `rustbucket` of the `.tar.zst` at `archive` to `to`.
pub fn unpack(archive: &Path, to: &Path) -> Result<()> {
    let file = std::fs::File::open(archive)?;
    let decoder = ruzstd::decoding::StreamingDecoder::new(std::io::BufReader::new(file))
        .map_err(|error| anyhow::anyhow!("{} is not zstd: {error}", archive.display()))?;
    let mut tar = tar::Archive::new(decoder);
    for entry in tar.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let name = path.strip_prefix("./").unwrap_or(&path);
        if name != Path::new("rustbucket") {
            continue;
        }
        ensure!(
            entry.header().entry_type().is_file(),
            "the archive's rustbucket is not a regular file"
        );
        ensure!(
            entry.size() <= BINARY_LIMIT,
            "the archive's rustbucket is {} bytes",
            entry.size()
        );
        let mut bytes = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut bytes)?;
        write_private(to, &bytes)?;
        std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o755))?;
        return Ok(());
    }
    bail!("{} holds no rustbucket binary", archive.display())
}

/// Run `binary --version` and check it says `version`.
pub fn smoke(binary: &Path, version: &str) -> Result<()> {
    let mut child = std::process::Command::new(binary)
        .arg("--version")
        .env_remove("RUSTBUCKET_HANDOFF_GENERATION")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot run {}", binary.display()))?;
    let deadline = std::time::Instant::now() + SMOKE_WITHIN;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "{} --version did not answer within {}s",
                binary.display(),
                SMOKE_WITHIN.as_secs()
            );
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "std's Child has no wait with a timeout; this poll is bounded by SMOKE_WITHIN and runs on a blocking thread"
        )]
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut stdout = String::new();
    if let Some(mut out) = child.stdout.take() {
        out.read_to_string(&mut stdout)?;
    }
    ensure!(
        status.success(),
        "{} --version failed: {status}",
        binary.display()
    );
    ensure!(
        stdout.split_whitespace().any(|word| word == version),
        "{} --version says {:?}, the manifest says {version}",
        binary.display(),
        stdout.trim()
    );
    Ok(())
}

/// The installed binary this process runs from: `current_exe`, with the
/// ` (deleted)` the kernel adds once a rename replaced it.
pub fn installed_binary() -> Result<PathBuf> {
    let current = std::env::current_exe()?;
    use std::os::unix::ffi::OsStrExt;
    Ok(
        match current.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
            Some(live) => PathBuf::from(std::ffi::OsStr::from_bytes(live)),
            None => current,
        },
    )
}

/// The binary an install keeps beside `binary`: `<binary>.prev`.
pub fn prev_of(binary: &Path) -> PathBuf {
    let mut name = binary.as_os_str().to_owned();
    name.push(".prev");
    PathBuf::from(name)
}

/// A temp name in `binary`'s directory: the same filesystem, so a rename
/// moves it into place.
fn sibling(binary: &Path, what: &str) -> Result<PathBuf> {
    let dir = binary.parent().context("the binary has no directory")?;
    Ok(dir.join(format!(".rustbucket.{what}.{}", std::process::id())))
}

/// Whether this process can write `binary`'s directory: it tries. An
/// install never escalates.
pub fn check_writable(binary: &Path) -> Result<()> {
    let probe = sibling(binary, "probe")?;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(error) => bail!(
            "cannot write {} ({error}). Update it as the user that owns it, or reinstall into a \
             directory you own (RUSTBUCKET_INSTALL_DIR for install.sh). rustbucket never \
             escalates",
            binary.parent().unwrap_or(binary).display()
        ),
    }
}

/// Copy `from` to a temp file beside `binary`, executable and synced.
fn copy_beside(from: &Path, binary: &Path, what: &str) -> Result<PathBuf> {
    let temporary = sibling(binary, what)?;
    let _ = std::fs::remove_file(&temporary);
    std::fs::copy(from, &temporary)
        .with_context(|| format!("cannot copy {} beside {}", from.display(), binary.display()))?;
    std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755))?;
    std::fs::File::open(&temporary)?.sync_all()?;
    Ok(temporary)
}

/// Keep what is at `binary` as `<binary>.prev`, without a moment where
/// `binary` is missing: a hard link, else a copy, renamed into place.
fn keep_previous(binary: &Path) -> Result<()> {
    if !binary.exists() {
        return Ok(());
    }
    let temporary = sibling(binary, "prev")?;
    let _ = std::fs::remove_file(&temporary);
    if std::fs::hard_link(binary, &temporary).is_err() {
        std::fs::copy(binary, &temporary)?;
    }
    std::fs::rename(&temporary, prev_of(binary))?;
    Ok(())
}

fn sync_dir(binary: &Path) -> Result<()> {
    if let Some(dir) = binary.parent() {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Put `staged` at `binary`, keeping the binary it replaces as `.prev`.
/// Installing the build `binary` is already leaves both alone: a second
/// install of it (a later check, a retry) must not make `.prev` the same
/// build and lose the one a rollback goes back to.
pub fn install(staged: &Path, binary: &Path) -> Result<()> {
    check_writable(binary)?;
    let want = rb_daemon::handoff::binary_sha256(staged)?;
    if binary.is_file() && rb_daemon::handoff::binary_sha256(binary)? == want {
        return Ok(());
    }
    let new = copy_beside(staged, binary, "new")?;
    // The copy is what the rename puts in place: it must be the build that
    // was verified, byte for byte.
    if rb_daemon::handoff::binary_sha256(&new)? != want {
        let _ = std::fs::remove_file(&new);
        bail!(
            "the copy of the staged binary beside {} differs from it",
            binary.display()
        );
    }
    let result = keep_previous(binary).and_then(|()| {
        std::fs::rename(&new, binary)
            .with_context(|| format!("cannot replace {}", binary.display()))?;
        sync_dir(binary)
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    result
}

/// Put `<binary>.prev` back at `binary`, keeping the binary it replaces as
/// the new `.prev`: a second rollback undoes the first.
pub fn restore_previous(binary: &Path) -> Result<()> {
    let prev = prev_of(binary);
    ensure!(
        prev.is_file(),
        "there is no previous binary to go back to: {} does not exist",
        prev.display()
    );
    check_writable(binary)?;
    let current = sibling(binary, "current")?;
    let _ = std::fs::remove_file(&current);
    if std::fs::hard_link(binary, &current).is_err() {
        std::fs::copy(binary, &current)?;
    }
    std::fs::rename(&prev, binary)
        .with_context(|| format!("cannot restore {}", binary.display()))?;
    std::fs::rename(&current, &prev)?;
    sync_dir(binary)
}

/// The sequences a swap failed to start: never applied automatically again.
pub fn bad_path(data: &Path) -> PathBuf {
    data.join("update/bad.json")
}

pub fn bad_sequences(data: &Path) -> Vec<u64> {
    rb_daemon::control::read_json::<Vec<u64>>(&bad_path(data))
        .ok()
        .flatten()
        .unwrap_or_default()
}

pub fn mark_bad(data: &Path, sequence: u64) -> Result<()> {
    let mut bad = bad_sequences(data);
    if !bad.contains(&sequence) {
        bad.push(sequence);
        bad.sort_unstable();
        rb_daemon::control::write_json(&bad_path(data), &bad)?;
    }
    Ok(())
}

/// The owner chose a build by hand (`--rollback`, `--to`): an automatic
/// install (`rb.opt.update.apply = "auto"`) waits until a plain `rustbucket
/// update` clears the hold, so it does not undo the choice at the next check.
pub fn hold_path(data: &Path) -> PathBuf {
    data.join("update/hold.json")
}

pub fn hold(data: &Path, why: &str) -> Result<()> {
    rb_daemon::control::write_json(
        &hold_path(data),
        &serde_json::json!({ "why": why, "since": rb_schema::transcript::now_unix() }),
    )
}

pub fn held(data: &Path) -> bool {
    hold_path(data).is_file()
}

pub fn release_hold(data: &Path) {
    let _ = std::fs::remove_file(hold_path(data));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_archive() -> PathBuf {
        super::super::release::testdata::root()
            .join("main/2/rustbucket-x86_64-unknown-linux-gnu.tar.zst")
    }

    #[test]
    fn the_binary_is_unpacked_and_answers_its_version() {
        let dir = rb_testing::TestDir::new();
        let binary = dir.join("rustbucket");
        unpack(&fixture_archive(), &binary).unwrap();
        assert_eq!(
            std::fs::metadata(&binary).unwrap().permissions().mode() & 0o777,
            0o755
        );
        smoke(&binary, "0.1.0-main.2+abcdef12").unwrap();
        let wrong = smoke(&binary, "0.1.0-main.3+00000000").unwrap_err();
        assert!(wrong.to_string().contains("the manifest says"), "{wrong}");
    }

    #[test]
    fn an_archive_without_the_binary_is_refused() {
        let dir = rb_testing::TestDir::new();
        let archive = dir.join("not.tar.zst");
        std::fs::write(&archive, b"plain bytes").unwrap();
        assert!(unpack(&archive, &dir.join("out")).is_err());
    }

    #[test]
    fn an_install_keeps_the_previous_binary_and_a_rollback_swaps_them_back() {
        let dir = rb_testing::TestDir::new();
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let binary = bin.join("rustbucket");
        std::fs::write(&binary, b"old").unwrap();
        let staged = dir.join("staged");
        std::fs::write(&staged, b"new").unwrap();
        install(&staged, &binary).unwrap();
        assert_eq!(std::fs::read(&binary).unwrap(), b"new");
        assert_eq!(std::fs::read(prev_of(&binary)).unwrap(), b"old");
        assert_eq!(
            std::fs::metadata(&binary).unwrap().permissions().mode() & 0o777,
            0o755
        );
        restore_previous(&binary).unwrap();
        assert_eq!(std::fs::read(&binary).unwrap(), b"old");
        assert_eq!(std::fs::read(prev_of(&binary)).unwrap(), b"new");
        // No temp file is left in the directory.
        let mut left: Vec<String> = std::fs::read_dir(&bin)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["rustbucket", "rustbucket.prev"]);
    }

    // A directory that cannot take a file: its path is a regular file.
    #[test]
    fn an_install_dir_that_cannot_be_written_is_said_and_left_alone() {
        let dir = rb_testing::TestDir::new();
        let file = dir.join("not-a-dir");
        std::fs::write(&file, b"").unwrap();
        let binary = file.join("rustbucket");
        let error = install(&dir.join("staged"), &binary)
            .unwrap_err()
            .to_string();
        assert!(error.contains("never escalates"), "{error}");
        assert!(restore_previous(&binary).is_err());
    }
}
