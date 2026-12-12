//! The control socket: the one file of a harness the host sees. One
//! connection per verb, a [`Request`] as one JSON line, a [`Reply`] as one
//! JSON line back.

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

/// The largest request a harness reads.
const MAX_REQUEST: u64 = 1 << 24;
/// How long a connection may take to send its request.
const READ_LIMIT: Duration = Duration::from_secs(10);

/// The verbs whose content may be an `@file`: the call's input of `ask`,
/// `approve` and `tool`, a workspace file's text, and a long paste.
pub const CONTENT_VERBS: &[&str] = &["ask", "approve", "tool", "file", "paste"];

/// One verb.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// The verb and its words.
    pub args: Vec<String>,
    /// The text of each `@file` word, read where the caller is: the harness
    /// sees a /tmp of its own.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub files: BTreeMap<String, String>,
    /// The checkout the caller's harness name came from, when the caller
    /// named none: a harness started from another checkout refuses it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<String>,
}

impl Request {
    pub fn of(words: &[&str]) -> Self {
        Self {
            args: words.iter().map(|w| w.to_string()).collect(),
            files: BTreeMap::new(),
            checkout: None,
        }
    }

    /// The request for `words`. For a verb that takes content, the text of
    /// each file an `@file` word names, read from `cwd`. Every other verb
    /// sends its `@` words as they are: `type @src/ma` types a mention.
    pub fn read(words: Vec<String>, cwd: &Path) -> Result<Self> {
        let mut files = BTreeMap::new();
        let takes_content = words
            .first()
            .is_some_and(|verb| CONTENT_VERBS.contains(&verb.as_str()));
        for word in words.iter().skip(1).filter(|_| takes_content) {
            if rb_tui::runtime::harness::is_file_word(word) {
                let path = cwd.join(&word[1..]);
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?;
                files.insert(word.clone(), text);
            }
        }
        Ok(Self {
            args: words,
            files,
            checkout: None,
        })
    }
}

/// A file the caller writes for the harness, where it is: a snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Write {
    /// As the verb named it, relative to the caller's directory.
    pub path: String,
    pub base64: String,
}

/// What a verb answers. An action prints nothing; `screen` and `state`
/// print what they read.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    #[serde(default)]
    pub output: String,
    /// Why the verb failed. The harness goes on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The harness ended with this verb.
    #[serde(default)]
    pub stopped: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writes: Vec<Write>,
}

impl Reply {
    pub fn error(error: String) -> Self {
        Self {
            error: Some(error),
            ..Default::default()
        }
    }
}

/// Where the sockets live: `$XDG_RUNTIME_DIR/rb-harness`, else
/// `~/.cache/rb-harness`. Never under `/tmp`, which a harness covers with
/// its own.
pub fn socket_dir() -> Result<PathBuf> {
    let dir = match std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => PathBuf::from(dir).join("rb-harness"),
        None => PathBuf::from(
            std::env::var_os("HOME").context("neither XDG_RUNTIME_DIR nor HOME is set")?,
        )
        .join(".cache/rb-harness"),
    };
    std::fs::create_dir_all(&dir).with_context(|| dir.display().to_string())?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

/// The checkout `cwd` is in: the nearest directory up from it that holds a
/// `.git` (a repository or a worktree), else `cwd` itself.
pub fn checkout_of(cwd: &Path) -> PathBuf {
    cwd.ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(cwd)
        .to_path_buf()
}

/// The name of the harness of `checkout` when the caller names none: the
/// checkout's directory name and a hash of its path, so two checkouts never
/// share a harness by accident.
pub fn name_of(checkout: &Path) -> String {
    // FNV-1a: the same name from every build of the harness.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in checkout.as_os_str().as_encoded_bytes() {
        hash = (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
    }
    let base: String = checkout
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(20)
        .collect();
    let base = if base.is_empty() { "root".into() } else { base };
    format!("{base}-{:08x}", hash as u32)
}

/// The socket of harness `name` in `dir`. A name is letters, digits, `-`
/// and `_`.
pub fn socket_path(dir: &Path, name: &str) -> Result<PathBuf> {
    anyhow::ensure!(
        (1..=32).contains(&name.len())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')),
        "a harness name is 1 to 32 letters, digits, - or _"
    );
    let path = dir.join(format!("{name}.sock"));
    anyhow::ensure!(
        path.as_os_str().len() < 108,
        "the socket path {} is longer than a Unix socket takes (107 bytes)",
        path.display()
    );
    Ok(path)
}

/// What is at a harness's socket.
#[derive(Debug, PartialEq, Eq)]
pub enum Probe {
    /// A harness answers on it.
    Live,
    /// A socket left by a harness that died without cleaning up.
    Stale,
    /// A busy listener, an unexpected file, or an error we cannot classify.
    Unanswered,
    Missing,
}

// A verb can keep a live harness busy past the ping deadline. Only
// connection refusal at an actual socket lets a new start unlink it.
fn unanswered(path: &Path, error: &anyhow::Error) -> Probe {
    use std::io::ErrorKind;
    use std::os::unix::fs::FileTypeExt;
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Probe::Missing,
        Ok(meta)
            if meta.file_type().is_socket()
                && error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == ErrorKind::ConnectionRefused) =>
        {
            Probe::Stale
        }
        _ => Probe::Unanswered,
    }
}

/// Probe with no runtime: `start` asks before it makes threads.
pub fn probe_blocking(path: &Path) -> Probe {
    if std::fs::symlink_metadata(path).is_err() {
        return Probe::Missing;
    }
    let ask = || -> Result<bool> {
        let mut stream = std::os::unix::net::UnixStream::connect(path)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut line = serde_json::to_string(&Request::of(&["ping"]))?;
        line.push('\n');
        stream.write_all(line.as_bytes())?;
        stream.shutdown(std::net::Shutdown::Write)?;
        let mut answer = String::new();
        std::io::BufReader::new(stream).read_line(&mut answer)?;
        Ok(serde_json::from_str::<Reply>(&answer).is_ok_and(|r| r.ok))
    };
    match ask() {
        Ok(true) => Probe::Live,
        Err(error) => unanswered(path, &error),
        Ok(false) => Probe::Unanswered,
    }
}

pub async fn probe(path: &Path) -> Probe {
    if std::fs::symlink_metadata(path).is_err() {
        return Probe::Missing;
    }
    match tokio::time::timeout(Duration::from_secs(5), call(path, &Request::of(&["ping"]))).await {
        Ok(Ok(reply)) if reply.ok => Probe::Live,
        Ok(Err(error)) => unanswered(path, &error),
        _ => Probe::Unanswered,
    }
}

/// Listen on `path`, taking the place of a stale socket. A live harness's
/// socket is refused.
pub async fn bind(path: &Path) -> Result<UnixListener> {
    match probe(path).await {
        Probe::Live => return Err(anyhow!("a harness already answers on {}", path.display())),
        Probe::Unanswered => {
            return Err(anyhow!(
                "no answer on {}, leaving it in place",
                path.display()
            ));
        }
        Probe::Stale => match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error)
                    .with_context(|| format!("removing the stale socket {}", path.display()));
            }
            _ => {}
        },
        Probe::Missing => {}
    }
    UnixListener::bind(path).with_context(|| path.display().to_string())
}

/// Removes the socket when the harness ends, however it ends.
pub struct Remove(pub PathBuf);

impl Drop for Remove {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A socket bound before the harness enters its namespaces, with its
/// directory held open: a socket under the host's `/tmp` is out of sight
/// once a private `/tmp` covers it, and the directory's handle still
/// reaches it to remove it. Dropped unused (the namespaces failed), it
/// removes the socket.
pub struct Bound {
    listener: std::os::unix::net::UnixListener,
    remove: RemoveAt,
}

impl Bound {
    /// Bind `path`, which no live harness answers on.
    pub fn new(path: &Path) -> Result<Self> {
        let dir = path.parent().context("a socket path has a directory")?;
        let name = path.file_name().context("a socket path has a name")?;
        let listener = std::os::unix::net::UnixListener::bind(path)
            .with_context(|| path.display().to_string())?;
        listener.set_nonblocking(true)?;
        let remove = RemoveAt {
            dir: std::fs::File::open(dir).with_context(|| dir.display().to_string())?,
            name: std::ffi::CString::new(name.as_encoded_bytes())?,
        };
        Ok(Self { listener, remove })
    }

    /// The listener for the runtime, and the guard that removes the socket.
    pub fn into_parts(self) -> Result<(UnixListener, RemoveAt)> {
        let Self { listener, remove } = self;
        Ok((UnixListener::from_std(listener)?, remove))
    }
}

/// Removes a [`Bound`] socket through its directory's handle.
pub struct RemoveAt {
    dir: std::fs::File,
    name: std::ffi::CString,
}

impl Drop for RemoveAt {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: a live directory descriptor and a NUL-terminated name.
        unsafe { libc::unlinkat(self.dir.as_raw_fd(), self.name.as_ptr(), 0) };
    }
}

/// Read one request from `stream`. `None` when the caller sent none in
/// time.
pub async fn read_request(
    stream: UnixStream,
) -> Result<Option<(Request, tokio::net::unix::OwnedWriteHalf)>> {
    let (read, write) = stream.into_split();
    let mut line = String::new();
    let mut reader = BufReader::new(read.take(MAX_REQUEST));
    match tokio::time::timeout(READ_LIMIT, reader.read_line(&mut line)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => return Err(e.into()),
        Err(_) => return Ok(None),
    }
    let request = serde_json::from_str(&line).with_context(|| format!("not a request: {line}"))?;
    Ok(Some((request, write)))
}

/// Write `reply` to the caller. A caller that went away misses it.
pub async fn write_reply(mut write: tokio::net::unix::OwnedWriteHalf, reply: &Reply) -> Result<()> {
    let mut json = serde_json::to_string(reply)?;
    json.push('\n');
    let _ = write.write_all(json.as_bytes()).await;
    Ok(())
}

/// Send `request` to the harness on `path` and read its reply.
pub async fn call(path: &Path, request: &Request) -> Result<Reply> {
    let stream = UnixStream::connect(path)
        .await
        .with_context(|| path.display().to_string())?;
    let (read, mut write) = stream.into_split();
    let mut json = serde_json::to_string(request)?;
    json.push('\n');
    write.write_all(json.as_bytes()).await?;
    write.shutdown().await?;
    let mut line = String::new();
    BufReader::new(read).read_line(&mut line).await?;
    anyhow::ensure!(!line.is_empty(), "the harness closed without answering");
    Ok(serde_json::from_str(&line)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_a_refused_socket_can_be_replaced() {
        let dir = rb_testing::TestDir::new();
        let path = dir.join("probe.sock");
        std::fs::write(&path, "keep").unwrap();
        assert_eq!(probe_blocking(&path), Probe::Unanswered);
        assert!(bind(&path).await.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep");

        let path = dir.join("busy.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let timed_out = std::io::Error::from(std::io::ErrorKind::TimedOut);
        assert_eq!(unanswered(&path, &timed_out.into()), Probe::Unanswered);
        let (result, ()) = tokio::join!(probe(&path), async {
            let (stream, _) = listener.accept().await.unwrap();
            drop(stream);
        });
        assert_eq!(result, Probe::Unanswered);
        // A parallel test can fork between bind and drop. Its child can
        // hold a duplicate until exec, so closing just this fd can leave a
        // listener that accepts but never answers. Stop the socket itself.
        use std::os::fd::AsRawFd;
        // SAFETY: listener owns its open socket throughout shutdown.
        let rc = unsafe { libc::shutdown(listener.as_raw_fd(), libc::SHUT_RDWR) };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        drop(listener);
        assert_eq!(probe_blocking(&path), Probe::Stale);
        assert_eq!(probe(&path).await, Probe::Stale);
    }

    #[test]
    fn only_verbs_that_take_content_read_their_files() {
        let dir = rb_testing::TestDir::new();
        std::fs::write(dir.join("q.json"), "{}").unwrap();
        let words = |list: &[&str]| list.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        let ask = Request::read(words(&["ask", "@q.json"]), &dir).unwrap();
        assert_eq!(ask.files.get("@q.json").map(String::as_str), Some("{}"));
        for verb in ["type", "cmd", "prompt", "say", "think", "key"] {
            let request = Request::read(words(&[verb, "look", "at", "@src/ma"]), &dir).unwrap();
            assert!(request.files.is_empty(), "{verb}");
            assert_eq!(request.args[3], "@src/ma");
        }
        let missing = Request::read(words(&["approve", "shell", "@nope.json"]), &dir);
        assert!(missing.unwrap_err().to_string().contains("nope.json"));
    }

    #[test]
    fn a_checkout_names_its_own_harness() {
        let dir = rb_testing::TestDir::new();
        let (one, two) = (dir.join("work/rb-one"), dir.join("other/rb-one"));
        std::fs::create_dir_all(one.join(".git")).unwrap();
        std::fs::create_dir_all(one.join("crates/a")).unwrap();
        std::fs::create_dir_all(&two).unwrap();
        std::fs::write(two.join(".git"), "gitdir: elsewhere").unwrap();
        // A subdirectory finds its checkout; a worktree's `.git` file counts.
        assert_eq!(checkout_of(&one.join("crates/a")), one);
        assert_eq!(checkout_of(&two), two);
        // Same directory name, different paths: different harnesses, each
        // a valid socket name.
        let (a, b) = (name_of(&one), name_of(&two));
        assert_ne!(a, b);
        assert!(
            a.starts_with("rb-one-") && socket_path(&dir, &a).is_ok(),
            "{a}"
        );
        assert_eq!(name_of(&one), a, "the same every time");
    }
}
