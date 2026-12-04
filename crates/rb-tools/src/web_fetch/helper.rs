//! The page converter as a process of its own.
//!
//! The converter library builds a tree and a Markdown string, and some pages
//! make it use gigabytes or minutes whatever the size of the page: nested
//! quotes, wide table cells, tables with tens of thousands of columns, lists
//! numbered from a huge start. Each was found by a review and capped, and the
//! next shape was found after that. A cap per shape does not end it, so the
//! daemon does not run the library. It starts a short-lived process that does,
//! under limits the kernel enforces, and reads at most a mebibyte of what that
//! process says.
//!
//! The process is the host's own binary started with a subcommand the host
//! names. This crate does not know where the binary is: the host puts an
//! [`HtmlHelper`] in the [`crate::ToolState`] of a call, as it does a small
//! model. Without one, or when the process fails, the tool falls back to
//! [`super::plain`].
//!
//! Two halves live here. [`run_helper`] is the daemon's side: start, feed,
//! read within bounds, kill. [`run_converter`] is the helper's side, the body
//! of the subcommand.

use super::convert;
use crate::exec::{Exec, ExecPurpose, ProcessHandle, ProcessSpec, Signal, StdinSpec};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;

/// Most of the helper's output the daemon reads. The converter's own output
/// limit is lower, so a helper that writes more is not the helper.
pub const MAX_HELPER_OUTPUT: usize = 1024 * 1024;

/// How long the daemon waits for a conversion before it kills the helper.
pub const CONVERT_TIMEOUT: Duration = Duration::from_secs(10);

/// Address space the helper allows itself, in bytes. The kernel refuses an
/// allocation past it and the helper aborts.
pub const HELPER_ADDRESS_SPACE: u64 = 512 * 1024 * 1024;

/// CPU seconds the helper allows itself. The kernel ends it after that.
pub const HELPER_CPU_SECONDS: u64 = 5;

/// What the page becomes in the helper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConvertTo {
    Markdown,
    Text,
}

impl ConvertTo {
    /// The last argument of the helper's command line.
    pub fn arg(self) -> &'static str {
        match self {
            Self::Markdown => "markdown",
            Self::Text => "text",
        }
    }

    pub fn from_arg(arg: &str) -> Option<Self> {
        match arg {
            "markdown" => Some(Self::Markdown),
            "text" => Some(Self::Text),
            _ => None,
        }
    }
}

/// How to start the helper: a host value. The tool appends one argument,
/// [`ConvertTo::arg`], writes the page to the helper's stdin and reads the
/// text from its stdout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HtmlHelper {
    program: PathBuf,
    args: Vec<OsString>,
}

impl HtmlHelper {
    /// `program args...` followed by the format, as the host's binary takes
    /// it: the arguments that select its converter subcommand.
    pub fn new<A: Into<OsString>>(
        program: impl Into<PathBuf>,
        args: impl IntoIterator<Item = A>,
    ) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
        }
    }
}

/// `html` converted by the helper, or why it was not: a clause the tool puts
/// after "because" in its note. The helper is gone when this returns, killed
/// if it had not ended. It starts through `exec` like every process a call
/// causes, so a host's sandbox wrapper sees it (`ExecPurpose::Helper`).
pub async fn run_helper(
    exec: &Exec,
    cwd: &Path,
    helper: &HtmlHelper,
    to: ConvertTo,
    html: &str,
    wall: Duration,
) -> Result<String, String> {
    let deadline = Instant::now() + wall;
    let spec = ProcessSpec::new(&helper.program, cwd, ExecPurpose::Helper)
        .args(
            helper
                .args
                .iter()
                .cloned()
                .chain([OsString::from(to.arg())]),
        )
        .stdin(StdinSpec::Piped);
    // The call can be dropped at any await below, by a cancel or a timeout
    // above it. The backend kills the helper when its handle drops.
    let mut child = exec
        .spawn(spec)
        .await
        .map_err(|e| format!("the page converter could not start ({e})"))?;
    let (Some(mut stdin), Some(mut stdout)) = (child.take_stdin(), child.take_stdout()) else {
        stop(child.as_mut()).await;
        return Err("the page converter has no pipes".to_string());
    };
    // What the helper says on stderr is not used. The pipe is read to its end
    // so a helper that writes there never blocks on it.
    if let Some(mut stderr) = child.take_stderr() {
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
        });
    }
    let input = convert::helper_input(html);

    // Feeding and reading run together: a helper that writes before it has
    // read everything must not wait on a daemon that is still writing. The
    // helper may end before it reads the page, so a failed write says
    // nothing. How it ended is read below.
    let feed = async {
        let _ = stdin.write_all(input.as_bytes()).await;
        let _ = stdin.shutdown().await;
        drop(stdin);
    };
    let mut output = Vec::new();
    let read = async {
        // One byte past the limit tells a helper that wrote exactly the
        // limit from one that wrote more.
        (&mut stdout)
            .take(MAX_HELPER_OUTPUT as u64 + 1)
            .read_to_end(&mut output)
            .await
    };
    let io = tokio::time::timeout_at(deadline, async { tokio::join!(feed, read).1 }).await;
    let failure = match io {
        Err(_) => Some(timed_out(wall)),
        Ok(Err(e)) => Some(format!("reading the page converter failed ({e})")),
        Ok(Ok(_)) if output.len() > MAX_HELPER_OUTPUT => Some(format!(
            "the page converter wrote more than {}",
            super::describe_size(MAX_HELPER_OUTPUT)
        )),
        Ok(Ok(_)) => None,
    };
    if let Some(failure) = failure {
        stop(child.as_mut()).await;
        return Err(failure);
    }
    let status = match tokio::time::timeout_at(deadline, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => {
            stop(child.as_mut()).await;
            return Err(format!("waiting for the page converter failed ({e})"));
        }
        Err(_) => {
            stop(child.as_mut()).await;
            return Err(timed_out(wall));
        }
    };
    if !status.success() {
        return Err(crate::process_limits::describe_exit(
            "page converter",
            status,
        ));
    }
    String::from_utf8(output).map_err(|_| "the page converter wrote text that is no UTF-8".into())
}

fn timed_out(wall: Duration) -> String {
    format!(
        "the page converter did not finish within {} s",
        wall.as_secs_f64().ceil()
    )
}

/// Kill the helper's process group and collect the leader, so no zombie is
/// left.
async fn stop(child: &mut dyn ProcessHandle) {
    child.control().signal(Signal::Kill);
    let _ = child.wait().await;
}

/// The helper's side: the body of the subcommand the host starts.
///
/// Sets hard limits on the process, reads the page from stdin, converts it
/// and writes the result to stdout. Refuses to convert when a limit cannot be
/// set. Call it before anything else in the process starts: threads and a
/// runtime count against the address space it is about to limit.
pub fn run_converter(to: ConvertTo) -> anyhow::Result<()> {
    crate::process_limits::lower(HELPER_CPU_SECONDS, HELPER_ADDRESS_SPACE)?;
    let mut page = Vec::new();
    std::io::stdin()
        .lock()
        // The daemon sends no more than the converter reads. A caller that
        // sends more is cut here, before it can fill the address space.
        .take(convert::MAX_HTML_BYTES as u64 + 8)
        .read_to_end(&mut page)?;
    let html = String::from_utf8_lossy(&page);
    let text = match to {
        ConvertTo::Markdown => convert::html_to_markdown(&html),
        ConvertTo::Text => convert::html_to_text(&html),
    };
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(text.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// A helper that is a shell script. The tool appends the format, which
    /// the script reads as `$1`.
    fn script(body: &str) -> HtmlHelper {
        HtmlHelper::new("sh", ["-c", body, "sh"])
    }

    /// A script that writes its pid to `pidfile` and then runs `rest`.
    fn pid_then(pidfile: &Path, rest: &str) -> HtmlHelper {
        script(&format!("echo $$ > '{}'; {rest}", pidfile.display()))
    }

    const WALL: Duration = Duration::from_secs(5);

    async fn run(helper: &HtmlHelper, html: &str, wall: Duration) -> Result<String, String> {
        run_with(&Exec::local(), helper, ConvertTo::Markdown, html, wall).await
    }

    async fn run_with(
        exec: &Exec,
        helper: &HtmlHelper,
        to: ConvertTo,
        html: &str,
        wall: Duration,
    ) -> Result<String, String> {
        run_helper(
            exec,
            Path::new(env!("CARGO_MANIFEST_DIR")),
            helper,
            to,
            html,
            wall,
        )
        .await
    }

    fn alive(pid: i32) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    /// The pid a script wrote, waiting for the shell to get that far.
    async fn pid_of(pidfile: &Path) -> i32 {
        for _ in 0..200 {
            if let Ok(text) = std::fs::read_to_string(pidfile)
                && let Ok(pid) = text.trim().parse()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the script never wrote its pid");
    }

    async fn gone(pid: i32) -> bool {
        for _ in 0..200 {
            if !alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        false
    }

    #[test]
    fn the_format_is_one_word_each_way() {
        for to in [ConvertTo::Markdown, ConvertTo::Text] {
            assert_eq!(ConvertTo::from_arg(to.arg()), Some(to));
        }
        assert_eq!(ConvertTo::from_arg("html"), None);
    }

    #[tokio::test]
    async fn the_page_goes_in_on_stdin_and_the_format_is_the_last_argument() {
        // Larger than a pipe holds, so the helper writes while the daemon is
        // still writing.
        let page = "<p>word</p>\n".repeat(40_000);
        let helper = script("printf 'format=%s\\n' \"$1\"; cat");
        let out = run(&helper, &page, WALL).await.unwrap();
        assert_eq!(out, format!("format=markdown\n{page}"));
        let out = run_with(&Exec::local(), &helper, ConvertTo::Text, "x", WALL)
            .await
            .unwrap();
        assert_eq!(out, "format=text\nx");
    }

    #[tokio::test]
    async fn a_page_longer_than_the_converter_reads_is_sent_cut() {
        let page = "a".repeat(convert::MAX_HTML_BYTES + 100_000);
        let out = run(&script("wc -c"), &page, WALL).await.unwrap();
        assert_eq!(out.trim(), (convert::MAX_HTML_BYTES + 4).to_string());
    }

    #[tokio::test]
    async fn how_a_helper_that_died_ended_is_the_reason() {
        for (body, reason) in [
            ("kill -s KILL $$", "was killed"),
            ("kill -s XCPU $$", "ran out of CPU time"),
            ("kill -s ABRT $$", "ran out of memory"),
            ("kill -s SEGV $$", "died from signal 11"),
            ("cat >/dev/null; echo partial; exit 3", "exit status 3"),
        ] {
            let why = run(&script(body), "<p>x</p>", WALL).await.unwrap_err();
            assert!(why.starts_with("the page converter"), "{body}: {why}");
            assert!(why.contains(reason), "{body}: {why}");
        }
    }

    #[tokio::test]
    async fn text_that_is_not_utf8_is_refused() {
        let why = run(&script("cat >/dev/null; printf '\\377\\376'"), "x", WALL)
            .await
            .unwrap_err();
        assert!(why.contains("no UTF-8"), "{why}");
    }

    #[tokio::test]
    async fn a_helper_that_hangs_is_killed_at_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let helper = pid_then(&pidfile, "exec sleep 60");
        let why = run(&helper, "<p>x</p>", Duration::from_millis(1500))
            .await
            .unwrap_err();
        assert!(why.contains("did not finish within 2 s"), "{why}");
        assert!(gone(pid_of(&pidfile).await).await, "the helper still runs");
    }

    #[tokio::test]
    async fn a_helper_that_never_reads_its_input_is_killed_too() {
        // A page bigger than the pipe, and a helper that does not look at
        // it: the write cannot finish, and the deadline ends the call.
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let helper = pid_then(&pidfile, "exec sleep 60");
        let page = "a".repeat(convert::MAX_HTML_BYTES);
        let why = run(&helper, &page, Duration::from_millis(1500))
            .await
            .unwrap_err();
        assert!(why.contains("did not finish"), "{why}");
        assert!(gone(pid_of(&pidfile).await).await, "the helper still runs");
    }

    #[tokio::test]
    async fn a_helper_that_writes_without_end_is_cut_at_a_mebibyte_and_killed() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let helper = pid_then(&pidfile, "exec yes");
        let why = run(&helper, "<p>x</p>", WALL).await.unwrap_err();
        assert!(why.contains("wrote more than 1 MiB"), "{why}");
        assert!(gone(pid_of(&pidfile).await).await, "the helper still runs");
    }

    #[tokio::test]
    async fn a_helper_may_write_exactly_the_limit() {
        let body = format!("cat >/dev/null; head -c {MAX_HELPER_OUTPUT} /dev/zero | tr '\\0' a");
        let out = run(&script(&body), "x", WALL).await.unwrap();
        assert_eq!(out.len(), MAX_HELPER_OUTPUT);
    }

    #[tokio::test]
    async fn dropping_the_call_kills_the_helper() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let helper = pid_then(&pidfile, "exec sleep 60");
        let call =
            tokio::spawn(async move { run(&helper, "<p>x</p>", Duration::from_secs(60)).await });
        let pid = pid_of(&pidfile).await;
        assert!(alive(pid));
        call.abort();
        assert!(gone(pid).await, "the helper outlived the call");
    }
}
