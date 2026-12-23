//! Clipboard support: OSC 52 terminal escape sequence with system-clipboard fallback.
//!
//! OSC 52 works over SSH and inside tmux, but writing the sequence to stdout
//! only proves the bytes were flushed — it says nothing about whether the
//! terminal actually honored the request. A terminal that silently ignores
//! OSC 52 would leave the clipboard empty while we happily report success, so
//! when a graphical session is available we prefer a platform clipboard tool
//! (`pbcopy` on macOS, `wl-copy` on Wayland, `xclip`/`xsel` on X11) and fall
//! back to OSC 52 only when no platform tool exists or it fails.

use anyhow::Result;
use base64::Engine;
use std::io::Write;
use std::time::{Duration, Instant};

/// Copy text to the terminal clipboard.
///
/// A successful OSC 52 write only means stdout accepted the bytes — many
/// terminals silently ignore the sequence, so we can't treat it as proof the
/// clipboard was set. When a graphical session is present we therefore prefer
/// a platform clipboard tool, which either sets the clipboard or fails loudly,
/// and fall back to OSC 52 only when no platform tool is available or it
/// fails. Without a graphical session (e.g. a raw SSH connection), OSC 52 is
/// the only option that can reach the client's local clipboard.
pub fn copy_to_clipboard(text: &str) -> Result<()> {
    if host_effects_off() {
        return Ok(());
    }
    copy_with_tools(text)
}

static HOST_EFFECTS_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Make this process never write the real clipboard or launch a real
/// browser: the headless test harness calls it before it builds a UI, so a
/// spec (or a user file a spec loads) cannot reach the owner's desktop.
/// Always on in this crate's own unit tests.
pub fn disable_host_effects() {
    HOST_EFFECTS_OFF.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Whether host side effects (clipboard writes, URL launches) are off.
pub fn host_effects_off() -> bool {
    cfg!(test) || HOST_EFFECTS_OFF.load(std::sync::atomic::Ordering::Relaxed)
}

fn copy_with_tools(text: &str) -> Result<()> {
    if prefer_platform_tool() && platform_copy(text).is_ok() {
        return Ok(());
    }

    // No graphical session, or the platform tool was missing/failed. OSC 52
    // is the remaining option and works over SSH and inside tmux.
    osc52_copy(text)
}

/// Whether a platform clipboard tool should be preferred over OSC 52.
///
/// A platform tool is more reliable than OSC 52 on the user's local machine.
/// macOS always has `pbcopy`; on Linux a set `DISPLAY` (X11) or
/// `WAYLAND_DISPLAY` (Wayland) signals a local graphical session. When
/// neither is set we are likely on a headless/remote box where OSC 52 is the
/// only way to reach the client clipboard.
fn prefer_platform_tool() -> bool {
    cfg!(target_os = "macos")
        || std::env::var("DISPLAY").is_ok()
        || std::env::var("WAYLAND_DISPLAY").is_ok()
}

/// Write an OSC 52 escape sequence to stdout.
///
/// The sequence is: `\x1B]52;c;<base64>\x07`
/// Inside tmux we wrap with `\x1BPtmux;\x1B` / `\x1B\\`.
fn osc52_copy(text: &str) -> Result<()> {
    let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    let sequence = if std::env::var("TMUX").is_ok() {
        // tmux passthrough: wrap the sequence so tmux forwards it to the
        // outer terminal.
        format!("\x1BPtmux;\x1B\x1B]52;c;{encoded}\x07\x1B\\")
    } else {
        format!("\x1B]52;c;{encoded}\x07")
    };

    let mut stdout = std::io::stdout().lock();
    stdout.write_all(sequence.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

/// Shell out to a platform clipboard tool as fallback.
///
/// Each candidate is tried independently: a missing binary or a non-zero
/// exit falls through to the next one, so (for example) a machine with
/// `xsel` but not `xclip` still works. We only fail if none succeed.
fn platform_copy(text: &str) -> Result<()> {
    // macOS
    if cfg!(target_os = "macos") && pipe_to("pbcopy", &[], text).is_ok() {
        return Ok(());
    }

    // Wayland
    if std::env::var("WAYLAND_DISPLAY").is_ok() && pipe_to("wl-copy", &[], text).is_ok() {
        return Ok(());
    }

    // X11 (xclip, then xsel)
    if pipe_to("xclip", &["-selection", "clipboard"], text).is_ok() {
        return Ok(());
    }
    if pipe_to("xsel", &["--clipboard", "--input"], text).is_ok() {
        return Ok(());
    }

    Err(anyhow::anyhow!(
        "no clipboard available: tried OSC 52, pbcopy, wl-copy, xclip, xsel"
    ))
}

/// Spawn `program` with `args`, pipe `text` to its stdin, and return `Ok`
/// only if it exits successfully. A missing binary (spawn failure) or a
/// non-zero exit both become `Err`, so callers can fall through to the next
/// candidate.
fn pipe_to(program: &str, args: &[&str], text: &str) -> Result<()> {
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    // Taking then dropping the handle closes the pipe so the child sees EOF.
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes())?;
    }
    let status = child.wait()?;
    if status.success() {
        Ok(())
    } else {
        Err(anyhow::anyhow!("{program} exited with {status}"))
    }
}

// ---------------------------------------------------------------------------
// Images on the clipboard
// ---------------------------------------------------------------------------

/// The most text one clipboard read returns. `rb.ui.input.set` takes more,
/// but a paste that size is not a paste anyone made by hand.
const MAX_CLIPBOARD_TEXT_BYTES: usize = 1024 * 1024;

/// Read the clipboard's text by the platform tool, like [`copy_to_clipboard`]
/// writes it: `wl-paste` on Wayland, `xclip` or `xsel` on X11, `pbpaste` on
/// macOS. `None` when no tool answered or what it holds is not UTF-8. A tool
/// that hangs is killed after [`CLIPBOARD_TOOL_TIMEOUT`].
pub fn read_clipboard_text() -> Option<String> {
    if host_effects_off() {
        return None;
    }
    let deadline = Instant::now() + CLIPBOARD_TOOL_TIMEOUT;
    let candidates: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbpaste", &[])]
    } else if std::env::var("WAYLAND_DISPLAY").is_ok() {
        &[
            ("wl-paste", &["--no-newline"][..]),
            ("xclip", &["-selection", "clipboard", "-o"]),
            ("xsel", &["--clipboard", "--output"]),
        ]
    } else {
        &[("xclip", &["-selection", "clipboard", "-o"])]
    };
    for (program, args) in candidates {
        if let ToolRun::Out(bytes) =
            run_tool(program, args, &[], MAX_CLIPBOARD_TEXT_BYTES, deadline)
            && let Ok(text) = String::from_utf8(bytes)
        {
            return Some(text);
        }
    }
    None
}

/// An image read from the clipboard, as the tool that holds it handed it
/// over. The media type is the tool's word: the daemon goes by the bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardImage {
    pub media_type: String,
    pub data: Vec<u8>,
}

/// Image transfers are separate from text and OSC 52. A test or headless
/// UI can supply its own clipboard without touching the desktop.
pub trait ClipboardImages: Send + Sync {
    /// The image on the clipboard, or `None` when it holds none. `Err` when
    /// a read failed or the clipboard offers only unsupported image formats.
    fn read_image(&self) -> Result<Option<ClipboardImage>>;

    fn write_png(&self, _png: &[u8]) -> Result<()> {
        anyhow::bail!("Image clipboard unavailable. Use Export to save the PNG.")
    }
}

/// The platform's clipboard: `wl-paste` on Wayland, `xclip` on X11,
/// `pngpaste` on macOS.
pub struct SystemClipboard;

/// Image types worth asking for, in the order a paste prefers them.
const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];
/// One deadline for discovery, fallback and transfer together.
const CLIPBOARD_TOOL_TIMEOUT: Duration = Duration::from_secs(3);
pub(crate) const MAX_CLIPBOARD_IMAGE_BYTES: usize = 25 * 1024 * 1024;

impl ClipboardImages for SystemClipboard {
    fn write_png(&self, png: &[u8]) -> Result<()> {
        anyhow::ensure!(!host_effects_off(), "Image clipboard disabled");
        let deadline = Instant::now() + CLIPBOARD_TOOL_TIMEOUT;
        if cfg!(target_os = "macos") {
            // pbcopy handles text. Send raw bytes to AppKit through stdin.
            let script = r#"ObjC.import("AppKit")
                const png = $.NSFileHandle.fileHandleWithStandardInput.readDataToEndOfFile
                const board = $.NSPasteboard.generalPasteboard
                board.clearContents
                if (!board.setDataForType(png, $.NSPasteboardTypePNG)) throw Error("PNG copy failed")"#;
            return write_image_tool(
                "osascript",
                &["-l", "JavaScript", "-e", script],
                &[],
                png,
                deadline,
            );
        }
        let env = tmux_displays(deadline)?;
        write_desktop_png(
            &env,
            std::env::var_os("WAYLAND_DISPLAY").is_some(),
            |program, args| write_image_tool(program, args, &env, png, deadline),
        )
    }

    fn read_image(&self) -> Result<Option<ClipboardImage>> {
        if host_effects_off() {
            return Ok(None);
        }
        let deadline = Instant::now() + CLIPBOARD_TOOL_TIMEOUT;
        if cfg!(target_os = "macos") {
            return match run_tool("pngpaste", &["-"], &[], MAX_CLIPBOARD_IMAGE_BYTES, deadline) {
                ToolRun::Missing => {
                    Err(anyhow::anyhow!("install pngpaste to paste images on macOS"))
                }
                ToolRun::Failed => Ok(None),
                result => result.image("image/png", "pngpaste"),
            };
        }

        // tmux panes can outlive the desktop they were opened on. Ask only
        // for the display names, and use them only in clipboard subprocesses.
        let env = tmux_displays(deadline)?;
        let inherited_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        read_desktop_image(&env, inherited_wayland, |program, args, limit| {
            run_tool(program, args, &env, limit, deadline)
        })
    }
}

// A tmux pane may be attached to a different desktop from the launching
// shell. Reads and writes must use the same display and fallback order.
fn desktop_order(
    displays: &[(String, String)],
    inherited_wayland: bool,
) -> impl Iterator<Item = bool> {
    let wayland_first = !displays.is_empty() || inherited_wayland;
    [wayland_first, !wayland_first].into_iter().filter(|&wl| {
        let display = if wl { "WAYLAND_DISPLAY" } else { "DISPLAY" };
        displays.is_empty() || displays.iter().any(|(key, _)| key == display)
    })
}

fn write_desktop_png(
    displays: &[(String, String)],
    inherited_wayland: bool,
    mut write: impl FnMut(&str, &[&str]) -> Result<()>,
) -> Result<()> {
    for wl in desktop_order(displays, inherited_wayland) {
        let result = if wl {
            write("wl-copy", &["--type", "image/png"])
        } else {
            write(
                "xclip",
                &["-selection", "clipboard", "-t", "image/png", "-i"],
            )
        };
        if result.is_ok() {
            return Ok(());
        }
    }
    anyhow::bail!("Could not copy PNG. Check wl-copy (Wayland) or xclip (X11), or use Export.")
}

fn write_image_tool(
    program: &str,
    args: &[&str],
    env: &[(String, String)],
    png: &[u8],
    deadline: Instant,
) -> Result<()> {
    use std::process::Stdio;
    anyhow::ensure!(Instant::now() < deadline, "Image clipboard timed out");
    let mut child = std::process::Command::new(program)
        .args(args)
        .envs(env.iter().map(|(key, value)| (key, value)))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped input");
    let data = png.to_vec();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = stdin.write_all(&data);
        drop(stdin);
        let _ = tx.send(result);
    });
    let written = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    if !matches!(written, Ok(Ok(()))) || !tool_succeeded(&mut child, deadline) {
        let _ = child.kill();
        let _ = child.wait();
        anyhow::bail!("{program} failed to copy PNG");
    }
    Ok(())
}

fn tool_succeeded(child: &mut std::process::Child, deadline: Instant) -> bool {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::park_timeout(Duration::from_millis(2))
            }
            _ => return false,
        }
    }
}

fn read_desktop_image(
    displays: &[(String, String)],
    inherited_wayland: bool,
    mut read: impl FnMut(&str, &[&str], usize) -> ToolRun,
) -> Result<Option<ClipboardImage>> {
    let mut failed = false;
    for wl in desktop_order(displays, inherited_wayland) {
        let (program, args): (_, &[&str]) = if wl {
            ("wl-paste", &["--list-types"])
        } else {
            ("xclip", &["-selection", "clipboard", "-t", "TARGETS", "-o"])
        };
        let list = match read(program, args, 64 * 1024) {
            ToolRun::Missing => continue,
            ToolRun::Failed => {
                failed = true;
                continue;
            }
            ToolRun::Out(list) => list,
            other => return other.image("clipboard formats", program),
        };
        let listed = String::from_utf8_lossy(&list);
        let Some(media_type) = IMAGE_TYPES
            .iter()
            .find(|kind| listed.lines().any(|line| line.trim() == **kind))
        else {
            if listed.lines().any(|line| line.trim().starts_with("image/")) {
                anyhow::bail!("unsupported clipboard image. Copy a PNG, JPEG, GIF or WebP.");
            }
            return Ok(None);
        };
        let args: &[&str] = if wl {
            &["--no-newline", "--type", media_type]
        } else {
            &["-selection", "clipboard", "-t", media_type, "-o"]
        };
        return read(program, args, MAX_CLIPBOARD_IMAGE_BYTES).image(media_type, program);
    }
    if failed {
        anyhow::bail!(
            "clipboard empty or unreachable. Check DISPLAY or WAYLAND_DISPLAY in this session, or use @path.png."
        );
    }
    anyhow::bail!(
        "no clipboard tool found: install wl-clipboard (Wayland) or xclip (X11), or use @path.png."
    )
}

fn tmux_displays(deadline: Instant) -> Result<Vec<(String, String)>> {
    let Ok(pane) = std::env::var("TMUX_PANE") else {
        return Ok(vec![]);
    };
    if std::env::var_os("TMUX").is_none()
        || !pane
            .strip_prefix('%')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    {
        return Ok(vec![]);
    }
    match run_tool(
        "tmux",
        &[
            "display-message",
            "-p",
            "-t",
            &pane,
            "#{pane_id}|#{DISPLAY}|#{WAYLAND_DISPLAY}",
        ],
        &[],
        4096,
        deadline.min(Instant::now() + Duration::from_millis(400)),
    ) {
        ToolRun::Out(bytes) => parse_displays(&pane, &String::from_utf8_lossy(&bytes)),
        _ => Ok(vec![]),
    }
}

fn parse_displays(pane: &str, line: &str) -> Result<Vec<(String, String)>> {
    let line = line.trim_end();
    let mut fields = line.split('|');
    if fields.next() != Some(pane)
        || line.chars().any(char::is_control)
        || fields.clone().count() != 2
    {
        return Ok(vec![]);
    }
    let displays: Vec<_> = ["DISPLAY", "WAYLAND_DISPLAY"]
        .into_iter()
        .zip(fields)
        .filter(|(_, value)| !value.is_empty())
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
    // A reattached pane can have no graphical desktop at all. A
    // successful lookup must not fall back to the previous desktop.
    anyhow::ensure!(
        !displays.is_empty(),
        "tmux reports no DISPLAY or WAYLAND_DISPLAY for this pane. Use @path.png."
    );
    Ok(displays)
}

#[derive(Debug)]
enum ToolRun {
    Missing,
    Failed,
    TimedOut,
    TooLarge(usize),
    Out(Vec<u8>),
}

impl ToolRun {
    fn image(self, media_type: &str, program: &str) -> Result<Option<ClipboardImage>> {
        match self {
            Self::Out(data) => Ok(Some(ClipboardImage {
                media_type: media_type.into(),
                data,
            })),
            Self::TimedOut => anyhow::bail!("{program} timed out reading the clipboard"),
            Self::TooLarge(limit) => anyhow::bail!(
                "clipboard {media_type} exceeds the {} KiB limit",
                limit / 1024
            ),
            Self::Missing | Self::Failed => anyhow::bail!(
                "{program} failed to read {media_type}. Copy the image again or use @path.png."
            ),
        }
    }
}

/// Stop on the first byte over the limit. EOF is not success until the
/// helper has exited too, and even a helper with no output must be reaped.
fn run_tool(
    program: &str,
    args: &[&str],
    env: &[(String, String)],
    limit: usize,
    deadline: Instant,
) -> ToolRun {
    use std::io::Read as _;
    if Instant::now() >= deadline {
        return ToolRun::TimedOut;
    }
    let mut child = match std::process::Command::new(program)
        .args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ToolRun::Missing,
        Err(_) => return ToolRun::Failed,
    };
    let stdout = child.stdout.take().expect("piped output");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let result = stdout.take(limit as u64 + 1).read_to_end(&mut out);
        let _ = tx.send(result.map(|_| out));
    });
    let result = match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(Ok(out)) if out.len() > limit => ToolRun::TooLarge(limit),
        Ok(Ok(out)) if tool_succeeded(&mut child, deadline) && !out.is_empty() => {
            return ToolRun::Out(out);
        }
        Ok(Ok(_)) if Instant::now() >= deadline => ToolRun::TimedOut,
        Ok(Ok(_)) => ToolRun::Failed,
        Ok(Err(_)) => ToolRun::Failed,
        Err(_) => ToolRun::TimedOut,
    };
    let _ = child.kill();
    let _ = child.wait();
    result
}

/// Extract code blocks from markdown text.
///
/// Returns a vector of (language, code) pairs. The language may be empty
/// when the fence has no language tag.
pub fn extract_code_blocks(text: &str) -> Vec<(String, String)> {
    let mut blocks = Vec::new();
    let mut in_fence = false;
    let mut language = String::new();
    let mut code_lines: Vec<String> = Vec::new();

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") && !in_fence {
            in_fence = true;
            language = trimmed[3..].trim().to_string();
            code_lines.clear();
        } else if trimmed.starts_with("```") && in_fence {
            in_fence = false;
            let code = code_lines.join("\n");
            blocks.push((language.clone(), code));
            language.clear();
            code_lines.clear();
        } else if in_fence {
            code_lines.push(line.to_string());
        }
    }

    // Handle unclosed fence (treat remaining content as a block).
    if in_fence && !code_lines.is_empty() {
        let code = code_lines.join("\n");
        blocks.push((language.clone(), code));
    }

    blocks
}

/// Extract the full text content of a message (all Text blocks joined).
pub fn extract_message_text(msg: &rb_ipc::TranscriptMessage) -> String {
    use rb_ipc::ContentBlock;
    msg.content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tmux_display_names_must_match_the_pane_and_only_set_the_clipboard_display() {
        assert_eq!(
            parse_displays("%7", "%7|:42|wayland-2\n").unwrap(),
            [
                ("DISPLAY".into(), ":42".into()),
                ("WAYLAND_DISPLAY".into(), "wayland-2".into())
            ]
        );
        assert_eq!(
            parse_displays("%8", "%8|:3|").unwrap(),
            [("DISPLAY".into(), ":3".into())]
        );
        assert!(parse_displays("%7", "%7||\n").is_err());
        for invalid in ["%9|:42|wayland-2", "%7|:3|\nOTHER=value", "%7|:1||"] {
            assert!(parse_displays("%7", invalid).unwrap().is_empty());
        }
    }

    #[test]
    fn tmux_displays_override_the_inherited_desktop_even_on_tool_failure() {
        for (line, inherited_wayland, expected) in [
            ("%7|:42|", true, "xclip"),
            ("%7||wayland-2", false, "wl-paste"),
        ] {
            let mut tools = Vec::new();
            let result = read_desktop_image(
                &parse_displays("%7", line).unwrap(),
                inherited_wayland,
                |program, _, _| {
                    tools.push(program.to_string());
                    ToolRun::Failed
                },
            );
            assert!(result.is_err());
            assert_eq!(tools, [expected]);
        }
    }

    #[test]
    fn image_copy_uses_png_and_respects_the_attached_desktop() {
        for (pane, expected) in [("%7|:42|", "xclip"), ("%7||wayland-2", "wl-copy")] {
            let displays = parse_displays("%7", pane).unwrap();
            let mut calls = 0;
            let result = write_desktop_png(&displays, expected == "xclip", |tool, args| {
                calls += 1;
                assert_eq!(tool, expected);
                assert!(args.contains(&"image/png"));
                anyhow::bail!("unavailable")
            });
            assert!(result.is_err());
            assert_eq!(calls, 1);
        }
        let mut tools = vec![];
        write_desktop_png(&[], true, |tool, args| {
            tools.push(tool.to_owned());
            if tool == "wl-copy" {
                anyhow::bail!("unavailable")
            }
            assert_eq!(args, ["-selection", "clipboard", "-t", "image/png", "-i"]);
            Ok(())
        })
        .unwrap();
        assert_eq!(tools, ["wl-copy", "xclip"]);
    }

    #[test]
    fn clipboard_tools_prefer_png_and_preserve_binary_bytes_on_both_desktops() {
        let bytes = b"\x89PNG\r\n\x1a\n\0\xff";
        for wayland in [false, true] {
            let actual = read_desktop_image(&[], wayland, |tool, args, _limit| {
                assert_eq!(tool, if wayland { "wl-paste" } else { "xclip" });
                match args {
                    ["--list-types"] | ["-selection", "clipboard", "-t", "TARGETS", "-o"] => {
                        ToolRun::Out(b"image/jpeg\ntext/plain\nimage/png\n".to_vec())
                    }
                    ["--no-newline", "--type", "image/png"]
                    | ["-selection", "clipboard", "-t", "image/png", "-o"] => {
                        ToolRun::Out(bytes.to_vec())
                    }
                    other => panic!("unexpected arguments: {other:?}"),
                }
            })
            .unwrap()
            .unwrap();
            assert_eq!(actual.data, bytes);
            assert_eq!(actual.media_type, "image/png");
        }
    }

    #[test]
    fn a_failed_transfer_is_not_mistaken_for_a_text_clipboard() {
        for (result, reason) in [
            (ToolRun::Failed, "failed to read"),
            (ToolRun::TimedOut, "timed out"),
            (ToolRun::TooLarge(MAX_CLIPBOARD_IMAGE_BYTES), "limit"),
        ] {
            let mut outputs = [
                ToolRun::Missing,
                ToolRun::Out(b"image/jpeg".to_vec()),
                result,
            ]
            .into_iter();
            let error =
                read_desktop_image(&[], true, |_, _, _| outputs.next().unwrap()).unwrap_err();
            assert!(error.to_string().contains(reason), "{error}");
        }
        assert!(
            read_desktop_image(&[], false, |_, _, _| ToolRun::Out(b"text/plain".to_vec()))
                .unwrap()
                .is_none()
        );
        assert!(
            read_desktop_image(&[], false, |_, _, _| ToolRun::Out(
                b"image/svg+xml".to_vec()
            ))
            .is_err()
        );
        assert!(read_desktop_image(&[], false, |_, _, _| ToolRun::Missing).is_err());
    }

    #[test]
    fn extract_code_blocks_reads_fenced_blocks() {
        let block = |lang: &str, code: &str| (lang.to_string(), code.to_string());
        for (text, want) in [
            (
                "Here is some code:\n```rust\nfn main() {}\n```\nDone.",
                vec![block("rust", "fn main() {}")],
            ),
            (
                "```python\nprint('hi')\n```\nSome text\n```js\nalert(1)\n```",
                vec![block("python", "print('hi')"), block("js", "alert(1)")],
            ),
            ("```\nnaked code\n```", vec![block("", "naked code")]),
            ("Just plain text, no fences.", vec![]),
            // An unclosed fence runs to the end of the text.
            ("```bash\necho hello", vec![block("bash", "echo hello")]),
            (
                "```rust\nfn a() {}\n\nfn b() {}\n```",
                vec![block("rust", "fn a() {}\n\nfn b() {}")],
            ),
        ] {
            assert_eq!(extract_code_blocks(text), want, "{text}");
        }
    }

    /// Regression for the OSC 52 false-success bug: `copy_to_clipboard` must
    /// not report success just because the OSC 52 sequence was flushed to
    /// stdout. On a terminal that silently ignores OSC 52 the clipboard is
    /// only set by a platform tool, so when a graphical session is present the
    /// platform tool must actually be invoked. Before the fix OSC 52 "succeeded"
    /// (stdout write) and short-circuited, so the fake tool below was never run.
    #[cfg(unix)]
    #[test]
    fn uses_platform_tool_when_graphical_session_present() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;

        // A fake `wl-copy` that captures stdin into a marker file. With
        // WAYLAND_DISPLAY set, copy_to_clipboard must spawn it rather than
        // trust OSC 52.
        let guard = tempfile::tempdir().expect("tempdir");
        let dir = guard.path().to_path_buf();
        let out = dir.join("captured.txt");
        let script = dir.join("wl-copy");
        {
            let mut f = std::fs::File::create(&script).expect("create script");
            writeln!(f, "#!/bin/sh\ncat > \"{}\"", out.display()).expect("write script");
        }
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        let prev_path = std::env::var_os("PATH");
        let prev_wayland = std::env::var_os("WAYLAND_DISPLAY");

        // SAFETY: the only env vars touched are PATH and WAYLAND_DISPLAY, and
        // this is the only test that mutates them. PATH keeps its original
        // entries (we only prepend), so concurrent subprocess-spawning tests
        // still resolve their binaries. Both vars are restored before
        // returning.
        let mut new_path = dir.as_os_str().to_owned();
        new_path.push(":");
        if let Some(p) = &prev_path {
            new_path.push(p);
        }
        unsafe {
            #[expect(
                clippy::disallowed_methods,
                reason = "ratchet: a test changes the process environment"
            )]
            std::env::set_var("PATH", &new_path);
            #[expect(
                clippy::disallowed_methods,
                reason = "ratchet: a test changes the process environment"
            )]
            std::env::set_var("WAYLAND_DISPLAY", "wayland-0");
        }

        let result = copy_with_tools("hello clipboard");

        unsafe {
            match prev_path {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "ratchet: a test changes the process environment"
                )]
                Some(p) => std::env::set_var("PATH", p),
                #[expect(
                    clippy::disallowed_methods,
                    reason = "ratchet: a test changes the process environment"
                )]
                None => std::env::remove_var("PATH"),
            }
            match prev_wayland {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "ratchet: a test changes the process environment"
                )]
                Some(p) => std::env::set_var("WAYLAND_DISPLAY", p),
                #[expect(
                    clippy::disallowed_methods,
                    reason = "ratchet: a test changes the process environment"
                )]
                None => std::env::remove_var("WAYLAND_DISPLAY"),
            }
        }

        result.expect("copy_to_clipboard should succeed");
        let captured = std::fs::read_to_string(&out)
            .expect("platform tool must be invoked; OSC 52 alone is not trusted as success");
        assert_eq!(captured, "hello clipboard");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
