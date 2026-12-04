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
        if let ToolRun::Out(bytes) = run_tool(program, args) {
            let bytes = &bytes[..bytes.len().min(MAX_CLIPBOARD_TEXT_BYTES)];
            if let Ok(text) = std::str::from_utf8(bytes) {
                return Some(text.to_string());
            }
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

/// Where the TUI looks for an image the user copied. A trait so a test
/// pastes a fake one, without a display server.
pub trait ClipboardImages: Send + Sync {
    /// The image on the clipboard, or `None` when it holds none. `Err` when
    /// no tool could be asked at all.
    fn read_image(&self) -> Result<Option<ClipboardImage>>;
}

/// The platform's clipboard: `wl-paste` on Wayland, `xclip` on X11,
/// `pngpaste` on macOS.
pub struct SystemClipboard;

/// Image types worth asking for, in the order a paste prefers them.
const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];
/// Most bytes read from a clipboard tool. A larger image is not a screenshot.
const MAX_CLIPBOARD_IMAGE_BYTES: usize = 40 * 1024 * 1024;
/// How long a clipboard tool may take. A clipboard owner that stopped
/// answering would otherwise hold the UI.
const CLIPBOARD_TOOL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

impl ClipboardImages for SystemClipboard {
    fn read_image(&self) -> Result<Option<ClipboardImage>> {
        let mut found_tool = false;
        if cfg!(target_os = "macos") {
            match run_tool("pngpaste", &["-"]) {
                ToolRun::Missing => {}
                ToolRun::Failed => found_tool = true,
                ToolRun::Out(data) => {
                    return Ok(Some(ClipboardImage {
                        media_type: "image/png".to_string(),
                        data,
                    }));
                }
            }
        } else {
            let wayland = std::env::var("WAYLAND_DISPLAY").is_ok();
            let order: [bool; 2] = if wayland {
                [true, false]
            } else {
                [false, true]
            };
            for use_wayland in order {
                let list = if use_wayland {
                    run_tool("wl-paste", &["--list-types"])
                } else {
                    run_tool("xclip", &["-selection", "clipboard", "-t", "TARGETS", "-o"])
                };
                let list = match list {
                    ToolRun::Missing => continue,
                    // The tool is there and has nothing to give: the
                    // clipboard is empty or holds no data it can name.
                    ToolRun::Failed => {
                        found_tool = true;
                        continue;
                    }
                    ToolRun::Out(list) => list,
                };
                let listed = String::from_utf8_lossy(&list).into_owned();
                let Some(media_type) = IMAGE_TYPES
                    .iter()
                    .find(|kind| listed.lines().any(|line| line.trim() == **kind))
                else {
                    return Ok(None);
                };
                let data = if use_wayland {
                    run_tool("wl-paste", &["--no-newline", "--type", media_type])
                } else {
                    run_tool(
                        "xclip",
                        &["-selection", "clipboard", "-t", media_type, "-o"],
                    )
                };
                return Ok(match data {
                    ToolRun::Out(data) => Some(ClipboardImage {
                        media_type: (*media_type).to_string(),
                        data,
                    }),
                    _ => None,
                });
            }
        }
        if found_tool {
            Ok(None)
        } else {
            Err(anyhow::anyhow!(
                "no clipboard tool found: install wl-clipboard (Wayland), xclip (X11) or pngpaste (macOS)"
            ))
        }
    }
}

/// What running a clipboard tool came to.
enum ToolRun {
    /// There is no such program.
    Missing,
    /// It ran and failed, timed out, or printed nothing.
    Failed,
    Out(Vec<u8>),
}

fn run_tool(program: &str, args: &[&str]) -> ToolRun {
    use std::io::Read as _;
    let Ok(mut child) = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return ToolRun::Missing;
    };
    let Some(mut stdout) = child.stdout.take() else {
        return ToolRun::Failed;
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = (&mut stdout)
            .take(MAX_CLIPBOARD_IMAGE_BYTES as u64)
            .read_to_end(&mut out);
        let _ = tx.send(out);
    });
    match rx.recv_timeout(CLIPBOARD_TOOL_TIMEOUT) {
        Ok(out) if !out.is_empty() && child.wait().is_ok_and(|status| status.success()) => {
            ToolRun::Out(out)
        }
        Ok(_) => ToolRun::Failed,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            ToolRun::Failed
        }
    }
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
