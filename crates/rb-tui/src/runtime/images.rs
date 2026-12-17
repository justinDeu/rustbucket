//! Images the user attaches to a message: pasted from the clipboard, dropped
//! in as a file path, or named with `@path.png`.
//!
//! A paste puts a chip, `[Image #1]`, in the input at the cursor and keeps
//! the bytes here. The chip is the text the user writes around and the name
//! the model sees the picture under. At submit the pictures whose chip is
//! still in the text go to the daemon as `ImageInput`s: deleting the chip
//! drops the picture. The daemon downsizes and stores them.
//!
//! A message the user sent and takes back (a rewind, a fork, a queued message
//! pulled back) returns with its chips, and the pictures return under them as
//! references to what the session stores: the bytes never travel back.

use super::*;
use crate::clipboard::ClipboardImages;
use base64::Engine as _;
use rb_ipc::{ImageInput, ImagePayload};
use rb_schema::transcript::ImageRef;

/// Most pictures one message carries.
pub(crate) const MAX_ATTACHED_IMAGES: usize = 20;
/// Largest image file taken, from the clipboard or from disk.
pub(crate) const MAX_IMAGE_FILE_BYTES: usize = clipboard::MAX_CLIPBOARD_IMAGE_BYTES;
/// Leave room in the 128 MiB IPC frame for base64 expansion, text and file mentions.
const MAX_UPLOAD_BYTES: usize = 64 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct ImageBudget {
    count: usize,
    bytes: usize,
}

impl ImageBudget {
    pub(super) fn for_draft(attachments: &[Attachment]) -> Result<Self> {
        let mut budget = Self::default();
        for attachment in attachments {
            budget.add(match &attachment.image {
                ImageInput::Stored(_) => 0,
                ImageInput::Upload(image) => {
                    let data = image.data.as_str();
                    (data.len() / 4 * 3)
                        .saturating_sub(data.len() - data.trim_end_matches('=').len())
                }
            })?;
        }
        Ok(budget)
    }

    pub(super) fn add(&mut self, bytes: usize) -> Result<()> {
        self.count += 1;
        self.bytes += bytes;
        if self.count > MAX_ATTACHED_IMAGES {
            anyhow::bail!("a message takes {MAX_ATTACHED_IMAGES} images");
        }
        if self.bytes > MAX_UPLOAD_BYTES {
            anyhow::bail!(
                "a message takes at most {} MiB of image uploads",
                MAX_UPLOAD_BYTES / (1024 * 1024)
            );
        }
        Ok(())
    }
}

/// A picture waiting in the input, under the chip with its number.
#[derive(Clone, Debug)]
pub struct Attachment {
    pub number: u32,
    pub image: ImageInput,
}

impl Attachment {
    fn chip(&self) -> String {
        chip(self.number)
    }
}

/// The text a picture is called in the input and to the model.
pub(crate) fn chip(number: u32) -> String {
    format!("[Image #{number}]")
}

/// The media type of an image from its first bytes: PNG, JPEG, GIF and WebP.
pub(crate) fn sniff_image(head: &[u8]) -> Option<&'static str> {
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

/// Read an image file of the working directory (or an absolute path) for
/// attachment. `None` when it is not a file, too large, or not an image.
pub(crate) fn read_image_file(
    path: &str,
    working_dir: &std::path::Path,
) -> Option<(&'static str, Vec<u8>)> {
    let full = working_dir.join(path);
    let meta = std::fs::metadata(&full).ok()?;
    if !meta.is_file() || meta.len() > MAX_IMAGE_FILE_BYTES as u64 {
        return None;
    }
    use std::io::Read as _;
    let mut data = Vec::new();
    std::fs::File::open(full)
        .ok()?
        .take(MAX_IMAGE_FILE_BYTES as u64 + 1)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() > MAX_IMAGE_FILE_BYTES {
        return None;
    }
    let media_type = sniff_image(&data)?;
    Some((media_type, data))
}

/// The image file a pasted text names: one line, maybe quoted or a
/// `file://` URL, with the backslash escapes a terminal adds for spaces.
/// Dragging a file into a terminal pastes its path.
fn pasted_image_path(pasted: &str) -> Option<String> {
    let text = pasted.trim();
    if text.is_empty() || text.contains('\n') {
        return None;
    }
    let text = text
        .strip_prefix('\'')
        .and_then(|t| t.strip_suffix('\''))
        .or_else(|| text.strip_prefix('"').and_then(|t| t.strip_suffix('"')))
        .unwrap_or(text);
    let text = text.strip_prefix("file://").unwrap_or(text);
    let unescaped = text.replace("\\ ", " ");
    let lower = unescaped.to_ascii_lowercase();
    let is_image_name = [".png", ".jpg", ".jpeg", ".gif", ".webp"]
        .iter()
        .any(|ext| lower.ends_with(ext));
    (is_image_name && unescaped.starts_with('/')).then_some(unescaped)
}

impl TuiRuntime {
    /// Draft uploads never leave memory until submit. Restarting the client
    /// would lose them even if the text survived.
    pub(super) fn has_unsent_images(&self) -> bool {
        !self.surface.attachments.is_empty()
            || self
                .surface
                .pending_submissions
                .iter()
                .any(|s| !s.images.is_empty())
    }

    /// Only the numbers of live chips go to panels, never the uploads.
    pub(super) fn input_images(&self) -> impl Iterator<Item = u32> {
        let visible = self.snapshot.observation.is_none() && self.surface.mode != "search";
        self.surface
            .attachments
            .iter()
            .filter(move |_| visible)
            .map(|a| a.number)
    }

    fn image_error(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.snapshot.daemon.status.clone_from(&message);
        self.failure(message);
    }

    /// Ctrl-V, Alt-V, or an empty bracketed paste. Nonempty pastes always
    /// take the normal text/path route, even when a clipboard image exists.
    pub(crate) async fn paste_image_action(&mut self) -> Result<()> {
        if self.snapshot.observation.is_some() {
            self.image_error("Attach images in the main session.");
            return Ok(());
        }
        match self.read_clipboard_image().await {
            Ok(Some(image)) => self.attach_image(&image.data),
            Ok(None) => self.image_error("no image on the clipboard"),
            Err(e) => self.image_error(e.to_string()),
        }
        Ok(())
    }

    /// A draft can also change in an external editor or a Lua binding.
    /// Drop the upload as soon as the last copy of its chip disappears.
    pub(super) fn prune_images(&mut self) {
        if self.snapshot.observation.is_none() {
            let text = &self.surface.input.text;
            self.surface
                .attachments
                .retain(|a| text.contains(&a.chip()));
        }
    }

    /// The chip under a leftward or rightward edit. Look back only as far
    /// as the longest possible chip, even in a multi-megabyte paste.
    fn image_at(&self, byte: usize) -> Option<std::ops::Range<usize>> {
        if self.surface.attachments.is_empty() || self.snapshot.observation.is_some() {
            return None;
        }
        let input = &self.surface.input;
        let start = byte.saturating_sub("[Image #4294967295]".len());
        let at = start
            + input
                .text
                .as_bytes()
                .get(start..=byte)?
                .iter()
                .rposition(|&ch| ch == b'[')?;
        self.surface.attachments.iter().find_map(|a| {
            let chip = a.chip();
            (byte < at + chip.len() && input.text[at..].starts_with(&chip))
                .then_some(at..at + chip.len())
        })
    }

    /// A vertical move, a click or an editor can land inside a chip.
    /// Keep insertion from splitting the label and losing the upload.
    pub(super) fn snap_after_image(&mut self) {
        let cursor = self.surface.input.cursor;
        if let Some(range) = self.image_at(cursor)
            && range.start < cursor
        {
            self.surface.input.cursor = range.end;
        }
    }

    /// Apply ordinary editing keys to a whole live chip. Detached label
    /// text (for example, a history entry) stays editable by character.
    pub(super) fn edit_image(&mut self, action: &InputAction) -> bool {
        use InputAction::*;
        if self.surface.attachments.is_empty() || self.snapshot.observation.is_some() {
            return false;
        }
        let input = &self.surface.input;
        let cursor = input.cursor;
        let before = || cursor.checked_sub(1).and_then(|i| self.image_at(i));
        let range = match action {
            MoveLeft | DeleteBefore => before(),
            MoveRight | DeleteAt => self.image_at(cursor),
            DeleteWordBefore => before()
                .or_else(|| self.image_at(super::win_input::edit::word_left(&input.text, cursor))),
            _ => return false,
        };
        let Some(range) = range else {
            return false;
        };
        let input = &mut self.surface.input;
        input.cursor = if *action == MoveRight {
            range.end
        } else {
            range.start
        };
        if !matches!(action, MoveLeft | MoveRight) {
            input
                .text
                .replace_range(range.start..range.end.max(cursor), "");
            self.prune_images();
        }
        true
    }

    /// A paste that names an image file attaches the picture. `true` when it
    /// did.
    pub(crate) fn paste_image_path(&mut self, pasted: &str) -> bool {
        let Some(path) = pasted_image_path(pasted) else {
            return false;
        };
        let Some((_, data)) = read_image_file(&path, std::path::Path::new("/")) else {
            return false;
        };
        self.attach_image(&data);
        true
    }

    async fn read_clipboard_image(&self) -> Result<Option<crate::clipboard::ClipboardImage>> {
        let source: std::sync::Arc<dyn ClipboardImages> = self.clipboard_images.clone();
        tokio::task::spawn_blocking(move || source.read_image())
            .await
            .map_err(|e| anyhow!("clipboard read failed: {e}"))?
    }

    /// Keep `data` as the next picture of the message and put its chip in the
    /// input. The bytes' own header decides the media type.
    fn attach_image(&mut self, data: &[u8]) {
        let Some(media_type) = sniff_image(data) else {
            self.image_error("the clipboard holds something that is not a PNG, JPEG, GIF or WebP");
            return;
        };
        if data.len() > MAX_IMAGE_FILE_BYTES {
            self.image_error(format!(
                "image not attached: over the {} MiB limit",
                MAX_IMAGE_FILE_BYTES / (1024 * 1024)
            ));
            return;
        }
        self.prune_images();
        let attachments = &self.surface.attachments;
        if let Err(error) =
            ImageBudget::for_draft(attachments).and_then(|mut budget| budget.add(data.len()))
        {
            self.image_error(format!("image not attached: {error}"));
            return;
        }
        let used: Vec<_> = attachments.iter().map(|a| a.number).collect();
        let number = next_number(&used);
        self.snap_after_image();
        // A chip stands apart from the word before it.
        let input = &self.surface.input;
        let cursor = input.text.floor_char_boundary(input.cursor);
        let needs_space = input.text[..cursor]
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_whitespace());
        let chip = if needs_space {
            format!(" {}", chip(number))
        } else {
            chip(number)
        };
        if input.text.len() + chip.len() > paste::MAX_INPUT_BYTES {
            self.image_error("image not attached: the prompt is full");
            return;
        }
        self.surface.attachments.push(Attachment {
            number,
            image: ImageInput::Upload(ImagePayload {
                name: format!("Image #{number}"),
                media_type: media_type.to_string(),
                data: base64::engine::general_purpose::STANDARD.encode(data),
            }),
        });
        self.insert_into_input(&chip);
        self.surface.autocomplete_selected = 0;
        self.snapshot.daemon.status = format!("attached Image #{number}");
    }

    /// The pictures whose chip `text` still holds, in the order the chips
    /// stand, with the chips' numbers so a message that never left can put
    /// them back. The rest are dropped, and the numbering starts over.
    pub(crate) fn take_attachments(&mut self, text: &str) -> Vec<Attachment> {
        if self.snapshot.observation.is_some() {
            return Vec::new();
        }
        let mut found: Vec<(usize, Attachment)> = Vec::new();
        for attachment in std::mem::take(&mut self.surface.attachments) {
            if let Some(at) = text.find(&attachment.chip()) {
                found.push((at, attachment));
            }
        }
        found.sort_by_key(|(at, _)| *at);
        found
            .into_iter()
            .map(|(_, attachment)| attachment)
            .collect()
    }

    /// The chips of `text` that no waiting picture stands behind. Such a
    /// message would reach the model naming a picture it never gets: a
    /// prompt recalled from the history, or a chip typed by hand.
    pub(crate) fn chips_without_pictures(&self, text: &str) -> Vec<String> {
        chips_in(text)
            .into_iter()
            .filter(|number| {
                self.snapshot.observation.is_some()
                    || self.surface.attachments.iter().all(|a| a.number != *number)
            })
            .map(chip)
            .collect()
    }

    /// Restore a rejected draft without aliasing chips in a newer draft.
    pub(crate) fn restore_attachments(
        &mut self,
        text: &str,
        attachments: Vec<Attachment>,
    ) -> String {
        let mut used: Vec<u32> = self.surface.attachments.iter().map(|a| a.number).collect();
        let mut renames = Vec::new();
        for mut attachment in attachments {
            if used.contains(&attachment.number) {
                let fresh = next_number(&used);
                renames.push((attachment.number, fresh));
                attachment.number = fresh;
                match &mut attachment.image {
                    ImageInput::Upload(image) => image.name = format!("Image #{fresh}"),
                    ImageInput::Stored(image) => image.name = Some(format!("Image #{fresh}")),
                }
            }
            used.push(attachment.number);
            self.surface.attachments.push(attachment);
        }
        renumber_chips(text, &renames)
    }

    /// Take the pictures of a message that comes back and return its text
    /// for the input box. Each picture is kept under the chip the text names
    /// it by. A chip whose number a picture already waiting in the input
    /// holds is renumbered, in the text and the picture, so neither picture
    /// goes out under the other's chip. A picture the text has no chip for
    /// (an `@path.png` mention, which the mention sends again) is left out.
    pub(crate) fn restore_message(&mut self, text: &str, images: &[ImageRef]) -> String {
        let mut used: Vec<u32> = self.surface.attachments.iter().map(|a| a.number).collect();
        let mut renames: Vec<(u32, u32)> = Vec::new();
        let mut restored: Vec<(u32, &ImageRef)> = Vec::new();
        let mut seen: Vec<u32> = Vec::new();
        for image in images {
            let Some(number) = chip_number(image.name.as_deref()) else {
                continue;
            };
            if !text.contains(&chip(number)) || seen.contains(&number) {
                continue;
            }
            seen.push(number);
            let number_now = if used.contains(&number) {
                let fresh = next_number(&used);
                renames.push((number, fresh));
                fresh
            } else {
                number
            };
            used.push(number_now);
            restored.push((number_now, image));
        }
        for (number, image) in restored {
            let mut image = image.clone();
            image.name = Some(format!("Image #{number}"));
            self.surface.attachments.push(Attachment {
                number,
                image: ImageInput::Stored(image),
            });
        }
        renumber_chips(text, &renames)
    }
}

/// A restored name may already use u32::MAX.
fn next_number(used: &[u32]) -> u32 {
    used.iter()
        .copied()
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .unwrap_or_else(|| {
            (1..)
                .find(|n| !used.contains(n))
                .expect("bounded image count")
        })
}

/// The numbers of the `[Image #N]` chips `text` holds, in order, once each.
pub(super) fn chips_in(text: &str) -> Vec<u32> {
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    let mut rest = text;
    while let Some(at) = rest.find("[Image #") {
        rest = &rest[at + "[Image #".len()..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0
            && rest[digits..].starts_with(']')
            && let Ok(number) = rest[..digits].parse()
            && seen.insert(number)
        {
            found.push(number);
        }
    }
    found
}

/// The number in an `Image #N` name.
fn chip_number(name: Option<&str>) -> Option<u32> {
    name?.strip_prefix("Image #")?.parse().ok()
}

/// `text` with each `[Image #from]` chip of `renames` written as `[Image
/// #to]`. All of them are found before any is replaced, so a rename never
/// meets another's result.
pub(super) fn renumber_chips(text: &str, renames: &[(u32, u32)]) -> String {
    let mut out = text.to_string();
    for (index, (from, _)) in renames.iter().enumerate() {
        out = out.replace(&chip(*from), &format!("\u{0}{index}\u{0}"));
    }
    for (index, (_, to)) in renames.iter().enumerate() {
        out = out.replace(&format!("\u{0}{index}\u{0}"), &chip(*to));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dragged_path_names_an_image_once_unquoted_and_unescaped() {
        assert_eq!(
            pasted_image_path("/home/me/My\\ Shots/a.png"),
            Some("/home/me/My Shots/a.png".to_string())
        );
        assert_eq!(
            pasted_image_path("'/tmp/a b.JPG'\n"),
            Some("/tmp/a b.JPG".to_string())
        );
        assert_eq!(
            pasted_image_path("file:///tmp/x.webp"),
            Some("/tmp/x.webp".to_string())
        );
        assert_eq!(pasted_image_path("a.png"), None, "a relative path is text");
        assert_eq!(pasted_image_path("/tmp/notes.txt"), None);
        assert_eq!(pasted_image_path("/tmp/a.png\n/tmp/b.png"), None);
    }

    #[test]
    fn cumulative_upload_budget_includes_base64_padding_and_excludes_stored_images() {
        let attachments = [
            Attachment {
                number: 1,
                image: ImageInput::Upload(ImagePayload {
                    name: "Image #1".into(),
                    media_type: "image/png".into(),
                    data: "YQ==".into(),
                }),
            },
            Attachment {
                number: 2,
                image: ImageInput::Stored(crate::runtime::image_tests::image_ref("Image #2")),
            },
        ];
        let mut budget = ImageBudget::for_draft(&attachments).unwrap();
        budget.add(MAX_UPLOAD_BYTES - 1).unwrap();
        assert!(budget.add(1).is_err());
    }

    #[test]
    fn sniffing_goes_by_the_bytes() {
        assert_eq!(sniff_image(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
        assert_eq!(sniff_image(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(sniff_image(b"GIF89a.."), Some("image/gif"));
        assert_eq!(sniff_image(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff_image(b"<svg"), None);
    }
}
