//! Where the prompt of a run comes from: the argument, stdin, files.
//!
//! - `-` as the argument means the whole prompt is on stdin.
//! - A literal argument is the prompt, and stdin is never read: a parent that
//!   holds stdin open and writes nothing (an agent tool, a job runner, a
//!   terminal multiplexer) must not delay the run, and nothing can tell
//!   that parent from a slow producer. Context goes in with
//!   `--file /dev/stdin`, which waits for the pipe to close because the
//!   command line asks for it. Text already waiting on stdin is not
//!   dropped in silence: the run counts it without waiting (`FIONREAD`) and
//!   says on stderr how to pass it. A producer that has not written yet
//!   cannot be counted, so that note is a help and not a promise.
//! - With no argument, `--file` names the prompt. Without files, piped stdin
//!   is the prompt.
//! - With nothing to read and a terminal on stdin, there is no prompt.

use crate::cli::RunArgs;
use std::io::IsTerminal;
use std::time::Duration;
use tokio::io::AsyncReadExt;

/// Stdin is read up to this many bytes. Past it, the run is refused rather
/// than sending half an input.
const MAX_STDIN_BYTES: u64 = 10 * 1024 * 1024;

/// How long stdin may stay silent before the run says what it waits for.
const STDIN_HINT_AFTER: Duration = Duration::from_secs(3);

/// What the command line asks to read.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    /// Read stdin, and fail when it has no text.
    pub stdin_required: bool,
    /// Read stdin when it is a pipe or a file. Terminals are never read.
    pub stdin_if_piped: bool,
}

pub fn plan(prompt: Option<&str>, files: &[std::path::PathBuf], stdin_is_tty: bool) -> Plan {
    match prompt {
        Some("-") => Plan {
            stdin_required: true,
            stdin_if_piped: true,
        },
        Some(_) => Plan {
            stdin_required: false,
            stdin_if_piped: false,
        },
        None if files.is_empty() => Plan {
            stdin_required: !stdin_is_tty,
            stdin_if_piped: !stdin_is_tty,
        },
        None => Plan {
            stdin_required: false,
            stdin_if_piped: false,
        },
    }
}

/// Join the parts in reading order: stdin, files, then the argument. Blank
/// parts drop out. No text at all is an error.
pub fn compose(
    stdin: Option<String>,
    files: Vec<String>,
    prompt: Option<&str>,
) -> Result<String, String> {
    let literal = prompt.filter(|p| *p != "-").map(str::to_string);
    let parts: Vec<String> = stdin
        .into_iter()
        .chain(files)
        .chain(literal)
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        return Err(
            "no prompt: pass it as an argument, with --file, or on stdin (`-`)".to_string(),
        );
    }
    Ok(parts.join("\n\n"))
}

/// Read the prompt of `args`. The error is a usage error.
pub async fn resolve(args: &RunArgs) -> Result<String, String> {
    let stdin_is_tty = std::io::stdin().is_terminal();
    let plan = plan(args.prompt.as_deref(), &args.files, stdin_is_tty);

    let mut files = Vec::new();
    for path in &args.files {
        let text = std::fs::read_to_string(path)
            .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
        files.push(text);
    }

    let stdin = if plan.stdin_if_piped {
        read_stdin().await?
    } else {
        if !stdin_is_tty
            && args.prompt.is_some()
            && let Some(note) = ignored_stdin_note(stdin_bytes_ready())
        {
            stderr_line!("{note}");
        }
        None
    };
    if plan.stdin_required && stdin.as_deref().is_none_or(|s| s.trim().is_empty()) {
        return Err("stdin has no text".to_string());
    }
    compose(stdin, files, args.prompt.as_deref())
}

/// The first message of a run whose stdin carries the host's messages: the
/// argument and the files, if any. With neither, the host's first
/// `user_message` is the prompt. Stdin is never read for it.
pub fn resolve_without_stdin(args: &RunArgs) -> Result<Option<String>, String> {
    if args.prompt.as_deref() == Some("-") {
        return Err(
            "`-` reads the prompt from stdin, which --input-format stream-json uses for \
             messages. Send a user_message line instead"
                .to_string(),
        );
    }
    let mut files = Vec::new();
    for path in &args.files {
        let text = std::fs::read_to_string(path)
            .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
        files.push(text);
    }
    match compose(None, files, args.prompt.as_deref()) {
        Ok(prompt) => Ok(Some(prompt)),
        Err(_) if args.prompt.is_none() && args.files.is_empty() => Ok(None),
        Err(message) => Err(message),
    }
}

/// What the run says when it leaves `bytes` waiting on stdin unread. Nothing
/// when nothing waits.
fn ignored_stdin_note(bytes: usize) -> Option<String> {
    (bytes > 0).then(|| {
        format!(
            "rustbucket run: ignoring {bytes} bytes waiting on stdin: a prompt argument means stdin \
             is not read. Pass `--file /dev/stdin` to send it as context."
        )
    })
}

/// How many bytes wait on stdin right now. It never waits for more: `0` for a
/// terminal, an idle pipe, `/dev/null`, a closed descriptor and whatever the
/// kernel cannot count.
fn stdin_bytes_ready() -> usize {
    let mut ready: libc::c_int = 0;
    // SAFETY: FIONREAD stores one c_int through the pointer and nothing else.
    let status = unsafe { libc::ioctl(0, libc::FIONREAD as _, &mut ready) };
    if status == 0 {
        usize::try_from(ready).unwrap_or(0)
    } else {
        0
    }
}

/// All of stdin, as text. `None` when it is closed or empty. It waits as
/// long as it takes, and says on stderr after a few seconds what it waits
/// for.
async fn read_stdin() -> Result<Option<String>, String> {
    let mut stdin = tokio::io::stdin().take(MAX_STDIN_BYTES + 1);
    let mut bytes = vec![0u8; 64 * 1024];
    let first = stdin.read(&mut bytes);
    tokio::pin!(first);
    let read = tokio::select! {
        read = &mut first => read,
        () = tokio::time::sleep(STDIN_HINT_AFTER) => {
            stderr_line!("rustbucket run: waiting for stdin to close (redirect from /dev/null to skip it)");
            first.await
        }
    };
    let n = read.map_err(|err| format!("cannot read stdin: {err}"))?;
    bytes.truncate(n);
    stdin
        .read_to_end(&mut bytes)
        .await
        .map_err(|err| format!("cannot read stdin: {err}"))?;
    if bytes.len() as u64 > MAX_STDIN_BYTES {
        return Err(format!(
            "stdin is larger than {} MiB",
            MAX_STDIN_BYTES / (1024 * 1024)
        ));
    }
    let text = String::from_utf8(bytes).map_err(|_| "stdin is not valid UTF-8".to_string())?;
    Ok((!text.is_empty()).then_some(text))
}

/// The image files of `--image`, as the payloads a message carries. One
/// that is missing, too large or not a picture stops the run before it
/// starts: the user asked for it to be seen.
pub fn read_images(paths: &[std::path::PathBuf]) -> Result<Vec<rb_ipc::ImageInput>, String> {
    use base64::Engine as _;
    /// Larger than any screenshot or photo worth sending. The daemon
    /// downsizes what it takes, but it should not be asked to read a movie.
    const MAX_IMAGE_BYTES: u64 = 25 * 1024 * 1024;
    let mut images = Vec::new();
    for path in paths {
        let shown = path.display();
        let meta =
            std::fs::metadata(path).map_err(|e| format!("cannot read image {shown}: {e}"))?;
        if !meta.is_file() {
            return Err(format!("{shown} is not a file"));
        }
        if meta.len() > MAX_IMAGE_BYTES {
            return Err(format!(
                "image {shown} is {} MB, over the {} MB limit",
                meta.len() / (1024 * 1024),
                MAX_IMAGE_BYTES / (1024 * 1024)
            ));
        }
        let data = std::fs::read(path).map_err(|e| format!("cannot read image {shown}: {e}"))?;
        let media_type = rb_tools::read_file::sniff_image(&data)
            .ok_or_else(|| format!("{shown} is not a PNG, JPEG, GIF or WebP image"))?;
        images.push(rb_ipc::ImageInput::Upload(rb_ipc::ImagePayload {
            name: shown.to_string(),
            media_type: media_type.to_string(),
            data: base64::engine::general_purpose::STANDARD.encode(data),
        }));
    }
    Ok(images)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_ipc::ImageInput;
    use std::path::PathBuf;

    fn files(n: usize) -> Vec<PathBuf> {
        (0..n).map(|i| PathBuf::from(format!("f{i}"))).collect()
    }

    #[test]
    fn stdin_is_read_only_where_the_arguments_ask_for_it() {
        let wants = |wanted| Plan {
            stdin_required: wanted,
            stdin_if_piped: wanted,
        };
        for (prompt, files, stdin_is_tty, expected) in [
            // A dash asks for stdin, whatever the terminal.
            (Some("-"), files(0), true, wants(true)),
            // A literal prompt never reads it.
            (Some("review"), files(0), false, wants(false)),
            (Some("review"), files(0), true, wants(false)),
            (Some("review"), files(1), false, wants(false)),
            // No argument reads a pipe, unless files name the prompt.
            (None, files(0), false, wants(true)),
            (None, files(0), true, wants(false)),
            (None, files(1), false, wants(false)),
        ] {
            assert_eq!(
                plan(prompt, &files, stdin_is_tty),
                expected,
                "{prompt:?} with {} files, tty {stdin_is_tty}",
                files.len()
            );
        }
    }

    #[test]
    fn text_left_on_stdin_is_named_not_dropped_in_silence() {
        assert_eq!(ignored_stdin_note(0), None);
        let note = ignored_stdin_note(7).unwrap();
        assert!(note.contains("7 bytes"), "{note}");
        assert!(note.contains("--file /dev/stdin"), "{note}");
    }

    fn run_args(more: &[&str]) -> RunArgs {
        use crate::cli::{Cli, Command};
        use clap::Parser;
        let mut argv = vec!["rustbucket", "run", "--input-format", "stream-json"];
        argv.extend_from_slice(more);
        match Cli::try_parse_from(argv).expect("parses").command {
            Some(Command::Run(run)) => *run,
            other => panic!("expected the run command, got {other:?}"),
        }
    }

    #[test]
    fn with_input_on_stdin_the_first_message_is_optional_and_never_from_stdin() {
        assert_eq!(resolve_without_stdin(&run_args(&[])), Ok(None));
        assert_eq!(
            resolve_without_stdin(&run_args(&["go"])),
            Ok(Some("go".to_string()))
        );
        let err = resolve_without_stdin(&run_args(&["-"])).unwrap_err();
        assert!(err.contains("user_message"), "{err}");
        let err = resolve_without_stdin(&run_args(&["--file", "/no/such/file.md"])).unwrap_err();
        assert!(err.contains("cannot read"), "{err}");
    }

    #[test]
    fn parts_join_in_reading_order_and_blank_ones_drop_out() {
        let text = compose(
            Some("diff\n".into()),
            vec!["notes".into()],
            Some("review this"),
        )
        .unwrap();
        assert_eq!(text, "diff\n\nnotes\n\nreview this");
        // A dash is not part of the prompt.
        assert_eq!(
            compose(Some("hello".into()), vec![], Some("-")).unwrap(),
            "hello"
        );
        assert_eq!(
            compose(Some("  \n".into()), vec![], Some("go")).unwrap(),
            "go"
        );
        // No text at all is an error.
        assert!(compose(None, vec![], None).is_err());
        assert!(compose(Some("\n".into()), vec![" ".into()], Some("-")).is_err());
    }

    #[test]
    fn image_flags_become_payloads_and_refuse_what_is_not_a_picture() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("a.png");
        std::fs::write(&png, b"\x89PNG\r\n\x1a\nrest").unwrap();
        let text = dir.path().join("notes.txt");
        std::fs::write(&text, "words").unwrap();

        let images = read_images(std::slice::from_ref(&png)).unwrap();
        assert_eq!(images.len(), 1);
        let ImageInput::Upload(payload) = &images[0] else {
            panic!("{images:?}");
        };
        assert_eq!(payload.media_type, "image/png");
        assert_eq!(payload.name, png.display().to_string());
        assert_eq!(payload.data, "iVBORw0KGgpyZXN0");

        let err = read_images(&[text]).unwrap_err();
        assert!(err.contains("not a PNG, JPEG, GIF or WebP"), "{err}");
        let err = read_images(&[dir.path().join("gone.png")]).unwrap_err();
        assert!(err.contains("gone.png"), "{err}");
        let err = read_images(&[dir.path().to_path_buf()]).unwrap_err();
        assert!(err.contains("is not a file"), "{err}");
        assert!(read_images(&[]).unwrap().is_empty());
    }
}
