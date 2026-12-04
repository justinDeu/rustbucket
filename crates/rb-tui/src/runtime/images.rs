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
pub(crate) const MAX_IMAGE_FILE_BYTES: usize = 25 * 1024 * 1024;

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
    let data = std::fs::read(&full).ok()?;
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
    /// Attach the image on the clipboard, with its chip at the cursor. The
    /// action behind Ctrl-V, which says what went wrong.
    pub(crate) async fn paste_image_action(&mut self) -> Result<()> {
        match self.read_clipboard_image().await {
            Ok(Some(image)) => self.attach_image(&image.data),
            Ok(None) => {
                self.snapshot.daemon.status = "no image on the clipboard".to_string();
            }
            Err(e) => {
                self.snapshot.daemon.status = format!("{e}");
            }
        }
        Ok(())
    }

    /// A bracketed paste with no text may be a copied image: terminals send
    /// the empty paste when the clipboard holds a picture and no text.
    /// `true` when an image was attached.
    pub(crate) async fn paste_image_if_clipboard_has_one(&mut self) -> bool {
        match self.read_clipboard_image().await {
            Ok(Some(image)) => {
                self.attach_image(&image.data);
                true
            }
            _ => false,
        }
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
            self.snapshot.daemon.status =
                "the clipboard holds something that is not a PNG, JPEG, GIF or WebP".to_string();
            return;
        };
        if data.len() > MAX_IMAGE_FILE_BYTES {
            self.snapshot.daemon.status = format!(
                "image not attached: {} MB is over the {} MB limit",
                data.len() / (1024 * 1024),
                MAX_IMAGE_FILE_BYTES / (1024 * 1024)
            );
            return;
        }
        if self.surface.attachments.len() >= MAX_ATTACHED_IMAGES {
            self.snapshot.daemon.status =
                format!("image not attached: a message takes {MAX_ATTACHED_IMAGES} images");
            return;
        }
        let number = self
            .surface
            .attachments
            .iter()
            .map(|a| a.number)
            .max()
            .unwrap_or(0)
            + 1;
        self.surface.attachments.push(Attachment {
            number,
            image: ImageInput::Upload(ImagePayload {
                name: format!("Image #{number}"),
                media_type: media_type.to_string(),
                data: base64::engine::general_purpose::STANDARD.encode(data),
            }),
        });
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
        self.insert_into_input(&chip);
        self.snapshot.daemon.status = format!("attached Image #{number}");
    }

    /// The pictures whose chip `text` still holds, in the order the chips
    /// stand, with the chips' numbers so a message that never left can put
    /// them back. The rest are dropped, and the numbering starts over.
    pub(crate) fn take_attachments(&mut self, text: &str) -> Vec<Attachment> {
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
            .filter(|number| self.surface.attachments.iter().all(|a| a.number != *number))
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
                let fresh = used.iter().copied().max().unwrap_or(0) + 1;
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
                let fresh = used.iter().copied().max().unwrap_or(0) + 1;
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

/// The numbers of the `[Image #N]` chips `text` holds, in order, once each.
pub(super) fn chips_in(text: &str) -> Vec<u32> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("[Image #") {
        rest = &rest[at + "[Image #".len()..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0
            && rest[digits..].starts_with(']')
            && let Ok(number) = rest[..digits].parse()
            && !found.contains(&number)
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
    fn sniffing_goes_by_the_bytes() {
        assert_eq!(sniff_image(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
        assert_eq!(sniff_image(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(sniff_image(b"GIF89a.."), Some("image/gif"));
        assert_eq!(sniff_image(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff_image(b"<svg"), None);
    }
}
