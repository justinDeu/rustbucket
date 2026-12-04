use crate::file_support::{normalize_path_alias, path_arg};
use crate::limits::{READ_MAX_LINE_CHARS, ToolLimits};
use crate::{
    Concurrency, PermissionParamSpec, ReadRecord, Tool, ToolCategory, ToolContext, ToolDescriptor,
    ToolOutput, ToolPermissionSpec, scope,
};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::io::{BufRead, BufReader, Read as _, Seek as _};

/// Number of leading bytes inspected for binary detection.
const BINARY_PROBE_LEN: usize = 512;

/// Entries a directory listing shows before it says how many it left out.
const MAX_LISTED_ENTRIES: usize = 500;

pub struct ReadFileTool {
    descriptor: ToolDescriptor,
}

impl ReadFileTool {
    pub fn new() -> Self {
        let descriptor = ToolDescriptor {
            name: "read_file".to_string(),
            description: "Read a file, or list a directory. Lines come back as \
                `<number><tab><text>`; the number is not part of the file. Returns up to \
                2000 lines and 50 KB, and cuts lines past 2000 characters. A cut read ends \
                with the offset to continue from. An image file (PNG, JPEG, GIF, WebP) \
                comes back as a picture."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string"
                    },
                    "offset": {
                        "type": "integer",
                        "description": "1-based start line",
                        "minimum": 1
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1
                    }
                },
                "required": ["path"]
            }),
            category: ToolCategory::Read,
            permission: ToolPermissionSpec {
                category: ToolCategory::Read,
                params: vec![PermissionParamSpec::Path {
                    name: "path".to_string(),
                    access: "read".to_string(),
                }],
            },
            concurrency: Concurrency::Exclusive,
        };
        Self { descriptor }
    }
}

impl Default for ReadFileTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for ReadFileTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn run(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        match self.execute(args, ctx).await {
            Ok(output) => output,
            Err(e) => ToolOutput::error(e.to_string()),
        }
    }

    fn normalize_input(&self, input: &mut Value) {
        normalize_path_alias(input);
    }
}

fn number_arg(args: &Value, key: &str) -> Result<Option<usize>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_u64() {
            Some(n) if n >= 1 => Ok(Some(n as usize)),
            _ => Err(anyhow!("{key} must be a whole number of at least 1")),
        },
    }
}

impl ReadFileTool {
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let read_cache = ctx.state.read_cache();
        let path_str = path_arg(&args)
            .ok_or_else(|| anyhow!("read_file tool requires {{\"path\": \"...\"}}"))?;

        // Confined to the workspace, plus whatever the caller listed as
        // readable outside it: workspace roots, the session's spilled tool
        // output, and directories the user approved for this call.
        let canonical = scope::resolve_existing(path_str, &ctx.cwd, ctx.roots.read_roots())?;
        if canonical.is_dir() {
            return list_directory(&canonical, ctx.state.read_deny().as_deref())
                .map(ToolOutput::ok);
        }

        let start = number_arg(&args, "offset")?.unwrap_or(1);
        let limits = ToolLimits::of(&ctx.state);
        let limit = number_arg(&args, "limit")?.unwrap_or(limits.read_max_lines);

        // Open the file once and drive the binary probe and the read off this
        // single fd. Stat'ing the path and then reading it as separate
        // syscalls opens a TOCTOU window: an external write landing between
        // the stat and the read makes us cache a hash that does not match the
        // bytes we return, which a later edit_file would trust.
        let mut file = std::fs::File::open(&canonical)?;
        let meta_before = file.metadata()?;
        let mut probe = vec![0u8; BINARY_PROBE_LEN.min(meta_before.len() as usize)];
        file.read_exact(&mut probe)?;
        // A picture comes back as an image the model can look at, whatever
        // the file is called.
        if let Some(media_type) = sniff_image(&probe) {
            return read_image(
                &mut file,
                &meta_before,
                media_type,
                path_str,
                &canonical,
                &read_cache,
            )
            .await;
        }
        if probe.contains(&0u8) {
            return Err(anyhow!("binary file: {}", canonical.display()));
        }
        file.rewind()?;

        let page = read_page(BufReader::new(&file), start, limit, limits.read_max_bytes)?;

        // Re-stat the same fd. If the mtime moved, a write raced our read and
        // the bytes we hold match no single mtime: refuse rather than cache a
        // hash that would let a later edit trust content the model never saw.
        let mtime_before = meta_before.modified().ok();
        let mtime_after = file.metadata()?.modified().ok();
        if mtime_before != mtime_after {
            return Err(anyhow!(
                "file changed while reading; read it again: {}",
                canonical.display()
            ));
        }

        if page.total == 0 {
            record(
                &read_cache,
                &canonical,
                mtime_after,
                page.digest,
                page.bytes,
            )
            .await;
            return Ok(ToolOutput::ok("[file is empty]"));
        }
        if start > page.total {
            return Err(anyhow!(
                "offset {} is past the end of the file, which has {} line{}",
                start,
                page.total,
                if page.total == 1 { "" } else { "s" }
            ));
        }

        // A page of a long file is a read like any other: the edit and write
        // tools judge the file by the hash, not by how much of it was shown.
        // A file that does not fit in one page could never be written
        // otherwise.
        let to_end = page.last_shown == page.total;
        record(
            &read_cache,
            &canonical,
            mtime_after,
            page.digest,
            page.bytes,
        )
        .await;

        // Output of the whole file needs no range note.
        let complete = start == 1 && to_end && !page.cut_lines && page.valid_utf8;

        let mut out = page.text;
        if complete {
            out.pop();
            return Ok(ToolOutput::ok(out));
        }
        out.push_str(&if to_end {
            format!(
                "[showing lines {start}-{} of {}, the end of the file.",
                page.last_shown, page.total
            )
        } else if page.hit_byte_cap {
            format!(
                "[showing lines {start}-{} of {}, stopped at {} KB. Use offset={} to continue.",
                page.last_shown,
                page.total,
                limits.read_max_bytes / 1024,
                page.last_shown + 1
            )
        } else {
            format!(
                "[showing lines {start}-{} of {}. Use offset={} to continue.",
                page.last_shown,
                page.total,
                page.last_shown + 1
            )
        });
        if page.cut_lines {
            out.push_str(&format!(
                " Lines over {READ_MAX_LINE_CHARS} characters were cut."
            ));
        }
        out.push(']');
        Ok(ToolOutput::ok(out))
    }
}

/// Largest image file `read_file` takes. Ingest shrinks what the model is
/// sent, but the file is read whole first.
pub(crate) const MAX_IMAGE_FILE_BYTES: u64 = 25 * 1024 * 1024;

/// The media type of an image a file starts as, from its first bytes: PNG,
/// JPEG, GIF and WebP, the formats the vision APIs take.
pub fn sniff_image(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if head.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// The result of reading an image file: a line naming it, and the bytes for
/// the host to ingest. The host stores, downsizes and attaches them, or says
/// why it could not.
async fn read_image(
    file: &mut std::fs::File,
    meta: &std::fs::Metadata,
    media_type: &'static str,
    path: &str,
    canonical: &std::path::Path,
    cache: &crate::ReadCache,
) -> Result<ToolOutput> {
    if meta.len() > MAX_IMAGE_FILE_BYTES {
        return Err(anyhow!(
            "image file is {} MB, over the {} MB limit: {}",
            meta.len() / (1024 * 1024),
            MAX_IMAGE_FILE_BYTES / (1024 * 1024),
            canonical.display()
        ));
    }
    file.rewind()?;
    let mut data = Vec::with_capacity(meta.len() as usize);
    file.read_to_end(&mut data)?;
    let mtime_after = file.metadata()?.modified().ok();
    if meta.modified().ok() != mtime_after {
        return Err(anyhow!(
            "file changed while reading; read it again: {}",
            canonical.display()
        ));
    }
    record(
        cache,
        canonical,
        mtime_after,
        crate::file_support::digest(&data),
        data.len() as u64,
    )
    .await;
    let mut output = ToolOutput::ok(format!(
        "[image file {path}: {} {}. The picture is attached.]",
        media_type.trim_start_matches("image/"),
        human_size(data.len() as u64),
    ));
    output.images.push(crate::ToolImage {
        name: Some(path.to_string()),
        media_type: media_type.to_string(),
        data,
    });
    Ok(output)
}

fn human_size(bytes: u64) -> String {
    rb_schema::transcript::human_bytes(bytes)
}

async fn record(
    cache: &crate::ReadCache,
    path: &std::path::Path,
    mtime: Option<std::time::SystemTime>,
    sha256: [u8; 32],
    bytes: u64,
) {
    if let Some(mtime) = mtime {
        cache.lock().await.insert(
            path.to_path_buf(),
            ReadRecord {
                read_at: std::time::SystemTime::now(),
                mtime,
                bytes,
                sha256,
            },
        );
    }
}

/// The numbered lines of one read and what the pass learned about the file.
struct Page {
    /// Each shown line as `N<tab>text<newline>`.
    text: String,
    /// Lines in the whole file.
    total: usize,
    /// Number of the last line shown, 0 when none is.
    last_shown: usize,
    /// SHA-256 of every byte of the file.
    digest: [u8; 32],
    /// Length of the file.
    bytes: u64,
    /// The output stopped at the byte cap, not at the limit or the end.
    hit_byte_cap: bool,
    /// At least one shown line was cut at the character cap.
    cut_lines: bool,
    /// Every byte of the file is valid UTF-8.
    valid_utf8: bool,
}

/// Read the whole file once: digest it, count its lines and keep the numbered
/// ones from `start` on, up to `limit` lines and the byte cap. A file over
/// any cap is still read to its end, so the total and the hash are exact and
/// a file of any size reads a page at a time.
fn read_page(
    mut reader: impl BufRead,
    start: usize,
    limit: usize,
    max_bytes: usize,
) -> Result<Page> {
    let mut hasher = Sha256::new();
    let mut page = Page {
        text: String::new(),
        total: 0,
        last_shown: 0,
        digest: [0; 32],
        bytes: 0,
        hit_byte_cap: false,
        cut_lines: false,
        valid_utf8: true,
    };
    let mut collecting = true;
    let mut shown = 0usize;
    let mut raw = Vec::new();
    loop {
        raw.clear();
        if reader.read_until(b'\n', &mut raw)? == 0 {
            break;
        }
        hasher.update(&raw);
        page.bytes += raw.len() as u64;
        page.total += 1;
        if !collecting || page.total < start {
            continue;
        }
        let line = match std::str::from_utf8(&raw) {
            Ok(text) => std::borrow::Cow::Borrowed(text),
            Err(_) => {
                page.valid_utf8 = false;
                String::from_utf8_lossy(&raw)
            }
        };
        let line = line.strip_suffix('\n').unwrap_or(&line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let (line, cut) = match line.char_indices().nth(READ_MAX_LINE_CHARS) {
            Some((end, _)) => (&line[..end], true),
            None => (line, false),
        };
        let numbered = format!("{}\t{}\n", page.total, line);
        if shown > 0 && page.text.len() + numbered.len() > max_bytes {
            collecting = false;
            page.hit_byte_cap = true;
            continue;
        }
        page.text.push_str(&numbered);
        page.cut_lines |= cut;
        page.last_shown = page.total;
        shown += 1;
        if shown >= limit {
            collecting = false;
        }
    }
    page.digest = hasher.finalize().into();
    Ok(page)
}

/// The entries of a directory, directories first, each on a line.
fn list_directory(
    path: &std::path::Path,
    deny: Option<&crate::permissions::ReadDeny>,
) -> Result<String> {
    let mut skipped = 0;
    let mut entries: Vec<(bool, String)> = Vec::new();
    for entry in std::fs::read_dir(path)?.filter_map(|entry| entry.ok()) {
        let entry_path = entry.path();
        // A link is judged by where it leads too.
        if deny.is_some_and(|deny| {
            deny.is_denied(&entry_path)
                || std::fs::canonicalize(&entry_path).is_ok_and(|real| deny.is_denied(&real))
        }) {
            skipped += 1;
            continue;
        }
        entries.push((
            !entry_path.is_dir(),
            entry.file_name().to_string_lossy().into_owned(),
        ));
    }
    entries.sort();
    let total = entries.len();
    let note = crate::search::skipped_note(skipped);
    if total == 0 && skipped == 0 {
        return Ok(format!("[{} is an empty directory]", path.display()));
    }
    let mut out = format!("[{} is a directory with {total} entries]\n", path.display());
    for (is_file, name) in entries.iter().take(MAX_LISTED_ENTRIES) {
        out.push_str(name);
        if !is_file {
            out.push('/');
        }
        out.push('\n');
    }
    if total > MAX_LISTED_ENTRIES {
        out.push_str(&format!("[{} more entries]", total - MAX_LISTED_ENTRIES));
    } else {
        out.pop();
    }
    if let Some(note) = note {
        out.push('\n');
        out.push_str(&note);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolState;
    use crate::limits::READ_MAX_OUTPUT_BYTES;
    use crate::test_util::in_session;
    use rb_testing::TestDir;
    use serde_json::json;
    use std::path::{Path, PathBuf};

    // Regression: the agent loop holds tools as `Arc<dyn Tool>` and calls
    // `run` through the trait object. The cwd parameter must be honored
    // (not silently dropped) so a relative path resolves against the
    // session's cwd, not the daemon's process dir.
    #[tokio::test]
    async fn run_via_trait_object_honors_cwd() {
        let session = ToolState::for_session();
        let tool = ReadFileTool::new();
        let dir = TestDir::new();
        std::fs::write(dir.join("hello.txt"), "world").expect("seed");

        // Call through &dyn Tool with a relative path — only resolvable if
        // cwd is honored.
        let dyn_tool: &dyn Tool = &tool;
        let out = dyn_tool
            .run(json!({ "path": "hello.txt" }), &in_session(&dir, &session))
            .await
            .into_result()
            .expect("relative read must resolve against the passed cwd");
        assert_eq!(out, "1\tworld");
    }

    // --- offset / limit pagination tests ---

    fn seed_lines(dir: &Path, name: &str, count: usize) -> PathBuf {
        let content: String = (1..=count)
            .map(|i| format!("line {}", i))
            .collect::<Vec<_>>()
            .join("\n");
        let p = dir.join(name);
        std::fs::write(&p, &content).expect("seed file");
        p
    }

    #[tokio::test]
    async fn a_full_read_is_numbered_with_no_range_note() {
        let session = ToolState::for_session();
        let tool = ReadFileTool::new();
        let dir = TestDir::new();
        seed_lines(&dir, "f.txt", 10);

        let out = tool
            .run(json!({ "path": "f.txt" }), &in_session(&dir, &session))
            .await
            .into_result()
            .expect("read");
        // Numbered, and no range note since nothing was left out.
        assert_eq!(
            out,
            "1\tline 1\n2\tline 2\n3\tline 3\n4\tline 4\n5\tline 5\n6\tline 6\n7\tline 7\n8\tline 8\n9\tline 9\n10\tline 10"
        );
    }

    #[tokio::test]
    async fn offset_only_returns_from_offset_to_end() {
        let session = ToolState::for_session();
        let tool = ReadFileTool::new();
        let dir = TestDir::new();
        seed_lines(&dir, "f.txt", 10);

        let out = tool
            .run(
                json!({ "path": "f.txt", "offset": 8 }),
                &in_session(&dir, &session),
            )
            .await
            .into_result()
            .expect("read");
        assert!(out.contains("8\tline 8"), "should contain line 8");
        assert!(out.contains("9\tline 9"), "should contain line 9");
        assert!(out.contains("10\tline 10"), "should contain line 10");
        assert!(
            out.ends_with("[showing lines 8-10 of 10, the end of the file.]"),
            "range note: {out}"
        );
        assert!(
            !out.contains("line 7"),
            "should not contain lines before offset"
        );
    }

    /// Each page names the lines it showed and where to go on, or says it is
    /// the end of the file, or says nothing when it is the whole file.
    #[tokio::test]
    async fn a_page_names_the_lines_it_showed() {
        let session = ToolState::for_session();
        let tool = ReadFileTool::new();
        let dir = TestDir::new();
        // (lines in the file, arguments, the first and last line shown, what
        // is left out, the note at the end of the page)
        let cases = [
            (
                10,
                json!({ "limit": 3 }),
                (1, 3),
                Some(4),
                Some("[showing lines 1-3 of 10. Use offset=4 to continue.]"),
            ),
            (
                100,
                json!({ "offset": 10, "limit": 5 }),
                (10, 14),
                Some(15),
                Some("[showing lines 10-14 of 100. Use offset=15 to continue.]"),
            ),
            (
                5,
                json!({ "offset": 3, "limit": 100 }),
                (3, 5),
                None,
                Some("[showing lines 3-5 of 5, the end of the file.]"),
            ),
            (4, json!({ "offset": 1, "limit": 4 }), (1, 4), None, None),
        ];
        for (total, args, (first, last), next, note) in cases {
            let name = format!("f{total}.txt");
            seed_lines(&dir, &name, total);
            let mut args = args;
            args["path"] = json!(name);
            let out = tool
                .run(args.clone(), &in_session(&dir, &session))
                .await
                .into_result()
                .expect("read");
            assert!(
                out.starts_with(&format!("{first}\tline {first}\n")),
                "{args}: {out}"
            );
            assert!(
                out.contains(&format!("{last}\tline {last}")),
                "{args}: {out}"
            );
            if first > 1 {
                assert!(
                    !out.contains(&format!("line {}\n", first - 1)),
                    "{args}: {out}"
                );
            }
            if let Some(next) = next {
                assert!(
                    !out.contains(&format!("{next}\tline {next}")),
                    "{args}: {out}"
                );
            }
            match note {
                Some(note) => assert!(out.ends_with(note), "{args}: {out}"),
                None => assert!(!out.contains("showing"), "{args}: {out}"),
            }
        }
    }

    #[tokio::test]
    async fn offset_beyond_end_errors() {
        let session = ToolState::for_session();
        let tool = ReadFileTool::new();
        let dir = TestDir::new();
        seed_lines(&dir, "f.txt", 5);

        let err = tool
            .run(
                json!({ "path": "f.txt", "offset": 99 }),
                &in_session(&dir, &session),
            )
            .await
            .into_result()
            .expect_err("should fail for offset past end");
        assert!(
            err.to_string()
                .contains("past the end of the file, which has 5 lines"),
            "{err}"
        );
    }

    // A file much longer than one read returns.
    fn seed_large_file(dir: &Path, name: &str) -> (PathBuf, usize) {
        let count = 50_000;
        (seed_lines(dir, name, count), count)
    }

    // A page of a file far past the caps reads from the middle, and the total
    // and the note stay exact.
    #[tokio::test]
    async fn large_file_with_offset_limit_succeeds() {
        let session = ToolState::for_session();
        let tool = ReadFileTool::new();
        let dir = TestDir::new();
        let (_p, count) = seed_large_file(&dir, "big.txt");

        let out = tool
            .run(
                json!({ "path": "big.txt", "offset": 10, "limit": 5 }),
                &in_session(&dir, &session),
            )
            .await
            .into_result()
            .expect("paginated read of a large file must succeed");
        assert!(out.contains("10\tline 10"));
        assert!(out.contains("14\tline 14"));
        assert!(out.ends_with(&format!(
            "[showing lines 10-14 of {count}. Use offset=15 to continue.]"
        )));
        assert!(!out.contains("line 9\n"));
        assert!(!out.contains("line 15\n"));
    }

    // A read with no arguments of a file past the line cap stops at 2000
    // lines and says where to continue, where it used to refuse the file.
    #[tokio::test]
    async fn a_long_file_read_stops_at_the_line_cap_and_names_the_next_offset() {
        let session = ToolState::for_session();
        let tool = ReadFileTool::new();
        let dir = TestDir::new();
        let (_p, count) = seed_large_file(&dir, "big.txt");

        let out = tool
            .run(json!({ "path": "big.txt" }), &in_session(&dir, &session))
            .await
            .into_result()
            .expect("read");
        assert!(out.contains("2000\tline 2000\n"));
        assert!(!out.contains("2001\tline 2001"));
        assert!(out.ends_with(&format!(
            "[showing lines 1-2000 of {count}. Use offset=2001 to continue.]"
        )));

        // The note's offset continues exactly where the first read stopped.
        let next = tool
            .run(
                json!({ "path": "big.txt", "offset": 2001, "limit": 2 }),
                &in_session(&dir, &session),
            )
            .await
            .into_result()
            .expect("read");
        assert!(next.starts_with("2001\tline 2001\n2002\tline 2002\n"));
    }

    // `tools.read_file.max_lines` replaces the default line cap, and a
    // `limit` in the call still wins over it.
    #[tokio::test]
    async fn the_line_limit_of_the_session_replaces_the_default() {
        let mut session = ToolState::for_session();
        session.insert(ToolLimits {
            read_max_lines: 50,
            ..ToolLimits::default()
        });
        let tool = ReadFileTool::new();
        let dir = TestDir::new();
        let (_p, count) = seed_large_file(&dir, "big.txt");

        let out = tool
            .run(json!({ "path": "big.txt" }), &in_session(&dir, &session))
            .await
            .into_result()
            .expect("read");
        assert!(out.contains(
            "50	line 50
"
        ));
        assert!(!out.contains("51	line 51"));
        assert!(out.ends_with(&format!(
            "[showing lines 1-50 of {count}. Use offset=51 to continue.]"
        )));

        let asked = tool
            .run(
                json!({ "path": "big.txt", "limit": 60 }),
                &in_session(&dir, &session),
            )
            .await
            .into_result()
            .expect("read");
        assert!(asked.contains(
            "60	line 60
"
        ));
    }

    // `tools.read_file.max_bytes` moves the byte cap, and the note names it.
    #[tokio::test]
    async fn the_byte_limit_of_the_session_moves_the_byte_cap() {
        let tool = ReadFileTool::new();
        let dir = TestDir::new();
        let body: String = (1..=1000).map(|n| format!("{:0>99}\n", n)).collect();
        std::fs::write(dir.join("wide.txt"), &body).unwrap();

        let mut small = ToolState::for_session();
        small.insert(ToolLimits {
            read_max_bytes: 8 * 1024,
            ..ToolLimits::default()
        });
        let out = tool
            .run(json!({ "path": "wide.txt" }), &in_session(&dir, &small))
            .await
            .into_result()
            .expect("read");
        assert!(out.len() <= 8 * 1024 + 200, "{}", out.len());
        assert!(
            out.lines().last().unwrap().contains("stopped at 8 KB"),
            "{out}"
        );

        let mut large = ToolState::for_session();
        large.insert(ToolLimits {
            read_max_bytes: 200 * 1024,
            ..ToolLimits::default()
        });
        let all = tool
            .run(json!({ "path": "wide.txt" }), &in_session(&dir, &large))
            .await
            .into_result()
            .expect("read");
        assert!(all.contains("1000\t"), "the whole 100 KB file fits");
    }

    // A read stops at 50 KB even when the line cap is far off, and the note
    // says so.
    #[tokio::test]
    async fn a_read_stops_at_the_byte_cap() {
        let session = ToolState::for_session();
        let tool = ReadFileTool::new();
        let dir = TestDir::new();
        // 1000 lines of 100 bytes is 100 KB, under the line cap.
        let body: String = (1..=1000).map(|n| format!("{:0>99}\n", n)).collect();
        std::fs::write(dir.join("wide.txt"), &body).unwrap();

        let out = tool
            .run(json!({ "path": "wide.txt" }), &in_session(&dir, &session))
            .await
            .into_result()
            .expect("read");
        assert!(out.len() <= READ_MAX_OUTPUT_BYTES + 200, "{}", out.len());
        let note = out.lines().last().unwrap();
        assert!(note.starts_with("[showing lines 1-"), "{note}");
        assert!(
            note.contains("of 1000, stopped at 50 KB. Use offset="),
            "{note}"
        );
    }

    #[tokio::test]
    async fn a_line_over_the_character_cap_is_cut_and_the_note_says_so() {
        let session = ToolState::for_session();
        let tool = ReadFileTool::new();
        let dir = TestDir::new();
        std::fs::write(
            dir.join("min.js"),
            format!("short\n{}\nafter\n", "x".repeat(5000)),
        )
        .unwrap();

        let out = tool
            .run(json!({ "path": "min.js" }), &in_session(&dir, &session))
            .await
            .into_result()
            .expect("read");
        let long = out.lines().nth(1).unwrap();
        assert_eq!(long.len(), "2\t".len() + READ_MAX_LINE_CHARS);
        assert!(out.contains("3\tafter"));
        assert!(
            out.ends_with("Lines over 2000 characters were cut.]"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn an_empty_file_and_an_offset_past_the_end_get_their_own_notices() {
        let session = ToolState::for_session();
        let tool = ReadFileTool::new();
        let dir = TestDir::new();
        std::fs::write(dir.join("empty.txt"), "").unwrap();
        seed_lines(&dir, "three.txt", 3);

        let empty = tool
            .run(json!({ "path": "empty.txt" }), &in_session(&dir, &session))
            .await;
        assert!(!empty.is_error);
        assert_eq!(empty.text, "[file is empty]");

        let past = tool
            .run(
                json!({ "path": "three.txt", "offset": 4 }),
                &in_session(&dir, &session),
            )
            .await;
        assert!(past.is_error);
        assert_eq!(
            past.text,
            "offset 4 is past the end of the file, which has 3 lines"
        );
    }

    #[tokio::test]
    async fn crlf_files_read_without_the_carriage_return() {
        let session = ToolState::for_session();
        let tool = ReadFileTool::new();
        let dir = TestDir::new();
        std::fs::write(dir.join("win.txt"), "a\r\nb\r\n").unwrap();
        let out = tool
            .run(json!({ "path": "win.txt" }), &in_session(&dir, &session))
            .await
            .into_result()
            .expect("read");
        assert_eq!(out, "1\ta\n2\tb");
    }

    #[tokio::test]
    async fn a_directory_lists_its_entries_with_folders_first() {
        let session = ToolState::for_session();
        let tool = ReadFileTool::new();
        let dir = TestDir::new();
        std::fs::create_dir(dir.join("src")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "x").unwrap();
        let out = tool
            .run(json!({ "path": "." }), &in_session(&dir, &session))
            .await
            .into_result()
            .expect("read a directory");
        assert!(out.ends_with("2 entries]\nsrc/\nCargo.toml"), "{out}");
    }

    #[tokio::test]
    async fn file_path_is_an_alias_of_path() {
        let session = ToolState::for_session();
        let tool = ReadFileTool::new();
        let dir = TestDir::new();
        std::fs::write(dir.join("a.txt"), "hi").unwrap();
        let out = tool
            .run(json!({ "file_path": "a.txt" }), &in_session(&dir, &session))
            .await
            .into_result()
            .expect("read");
        assert_eq!(out, "1\thi");
        let mut args = json!({ "file_path": "a.txt", "offset": 2 });
        tool.normalize_input(&mut args);
        assert_eq!(args, json!({ "path": "a.txt", "offset": 2 }));
    }

    // Any read records the file as it is on disk, a page of it included. The
    // edit and write tools judge staleness by this digest.
    #[tokio::test]
    async fn every_read_records_the_digest_of_the_whole_file() {
        let session = ToolState::for_session();
        let tool = ReadFileTool::new();
        let dir = TestDir::new();
        seed_lines(&dir, "f.txt", 10);
        let canonical = dir.join("f.txt").canonicalize().unwrap();
        let content = std::fs::read(&canonical).unwrap();
        let whole = crate::file_support::digest(&content);

        assert!(session.read_cache().lock().await.get(&canonical).is_none());
        for args in [
            json!({ "path": "f.txt", "offset": 2, "limit": 2 }),
            json!({ "path": "f.txt", "limit": 3 }),
            json!({ "path": "f.txt" }),
        ] {
            session.read_cache().lock().await.remove(&canonical);
            tool.run(args.clone(), &in_session(&dir, &session))
                .await
                .into_result()
                .expect("read");
            let cached = session.read_cache().lock().await[&canonical];
            assert_eq!(cached.sha256, whole, "{args}");
            assert_eq!(cached.bytes, content.len() as u64, "{args}");
            assert!(cached.read_at.elapsed().is_ok(), "{args}");
        }
    }

    // Regression: the truncation note points the model at a spill file under
    // the data dir, but read_file refused every path outside the working
    // directory. With the spill directory passed as an extra read root the
    // file can be paged through; without it, and for any other outside path,
    // the boundary still holds.
    #[tokio::test]
    async fn extra_read_root_is_readable_and_nothing_else_outside_cwd() {
        let session = ToolState::for_session();
        let tool = ReadFileTool::new();
        let dir = TestDir::new();
        let spill_dir = TestDir::new();
        let elsewhere = TestDir::new();
        let spill = seed_lines(&spill_dir, "call-1.txt", 300);
        let other = seed_lines(&elsewhere, "other.txt", 3);

        let roots = [spill_dir.to_path_buf()];
        let ctx = ToolContext {
            roots: crate::scope::ScopeRoots::new(&dir, &[], None).with_extra(&roots, &[]),
            ..ToolContext::new(&dir)
        };

        // Page through the whole spill file, 100 lines at a time.
        let mut seen = 0;
        for page in 0..3 {
            let offset = page * 100 + 1;
            let out = tool
                .run(
                    json!({ "path": spill.to_str().unwrap(), "offset": offset, "limit": 100 }),
                    &ctx,
                )
                .await
                .into_result()
                .expect("a spill file must be readable page by page");
            assert!(out.contains(&format!("{offset}\tline {offset}")));
            let end = offset + 99;
            let note = if end == 300 {
                "of 300, the end of the file.]".to_string()
            } else {
                format!("of 300. Use offset={} to continue.]", end + 1)
            };
            assert!(
                out.ends_with(&format!("[showing lines {offset}-{end} {note}")),
                "{out}"
            );
            seen += 100;
        }
        assert_eq!(seen, 300);

        let err = tool
            .run(json!({ "path": other.to_str().unwrap() }), &ctx)
            .await
            .into_result()
            .expect_err("a path outside cwd and the extra roots stays refused");
        assert!(err.to_string().contains("outside the workspace"));

        let err = tool
            .run(
                json!({ "path": spill.to_str().unwrap() }),
                &in_session(&dir, &session),
            )
            .await
            .into_result()
            .expect_err("without the extra root the spill path is refused");
        assert!(err.to_string().contains("outside the workspace"));
    }

    // --- images ---

    const PNG_HEAD: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR-and-whatever-follows";

    #[tokio::test]
    async fn an_image_file_comes_back_as_an_image_whatever_it_is_called() {
        let session = ToolState::for_session();
        let tool = ReadFileTool::new();
        let dir = TestDir::new();
        std::fs::write(dir.join("logo.png"), PNG_HEAD).unwrap();
        std::fs::write(dir.join("logo.dat"), PNG_HEAD).unwrap();

        for name in ["logo.png", "logo.dat"] {
            let out = tool
                .run(json!({ "path": name }), &in_session(&dir, &session))
                .await;
            assert!(!out.is_error, "{}", out.text);
            assert!(out.text.contains(name), "{}", out.text);
            assert!(out.text.contains("png"), "{}", out.text);
            assert_eq!(out.images.len(), 1);
            assert_eq!(out.images[0].media_type, "image/png");
            assert_eq!(out.images[0].data, PNG_HEAD);
            assert_eq!(out.images[0].name.as_deref(), Some(name));
        }
    }

    #[tokio::test]
    async fn a_text_file_named_like_an_image_reads_as_text() {
        let session = ToolState::for_session();
        let tool = ReadFileTool::new();
        let dir = TestDir::new();
        std::fs::write(dir.join("notes.png"), "not a picture").unwrap();
        let out = tool
            .run(json!({ "path": "notes.png" }), &in_session(&dir, &session))
            .await;
        assert_eq!(out.text, "1\tnot a picture");
        assert!(out.images.is_empty());
    }

    #[tokio::test]
    async fn an_image_file_over_the_limit_is_refused_with_its_size() {
        let session = ToolState::for_session();
        let tool = ReadFileTool::new();
        let dir = TestDir::new();
        let file = std::fs::File::create(dir.join("huge.png")).unwrap();
        use std::io::Write as _;
        (&file).write_all(PNG_HEAD).unwrap();
        file.set_len(MAX_IMAGE_FILE_BYTES + 1).unwrap();
        let out = tool
            .run(json!({ "path": "huge.png" }), &in_session(&dir, &session))
            .await;
        assert!(out.is_error);
        assert!(out.text.contains("over the 25 MB limit"), "{}", out.text);
        assert!(out.images.is_empty());
    }

    #[test]
    fn sniffing_goes_by_the_first_bytes() {
        assert_eq!(sniff_image(PNG_HEAD), Some("image/png"));
        assert_eq!(
            sniff_image(&[0xFF, 0xD8, 0xFF, 0xE1, 0, 0]),
            Some("image/jpeg")
        );
        assert_eq!(sniff_image(b"GIF87a...."), Some("image/gif"));
        assert_eq!(sniff_image(b"RIFF\x10\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff_image(b"RIFF\x10\0\0\0WAVEfmt "), None);
        assert_eq!(sniff_image(b"plain text"), None);
        assert_eq!(sniff_image(b""), None);
    }

    #[tokio::test]
    async fn a_directory_listing_skips_denied_entries_and_counts_them() {
        let dir = TestDir::new();
        let base = std::fs::canonicalize(&*dir).unwrap();
        std::fs::write(base.join(".env"), "K=1").unwrap();
        std::fs::write(base.join("a.txt"), "x").unwrap();
        let mut ctx = ToolContext::new(&base);
        ctx.state
            .insert(std::sync::Arc::new(crate::permissions::ReadDeny::new(&[
                "**/.env".to_string(),
            ])));
        let out = ReadFileTool::new()
            .run(json!({"path": "."}), &ctx)
            .await
            .into_result()
            .unwrap();
        assert!(out.contains("a.txt") && !out.contains(".env"), "{out}");
        assert!(out.contains("[1 path skipped by read_deny."), "{out}");
    }
}
